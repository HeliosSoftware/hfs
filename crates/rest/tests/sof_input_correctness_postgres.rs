//! #1862 input correctness on the PostgreSQL in-DB runner.
//! Requires Docker; one PostgreSQL container serves the test binary and each
//! fixture uses a distinct tenant, matching the SOF conformance suites.

#![cfg(feature = "postgres")]

#[path = "common/container_cleanup.rs"]
mod container_cleanup;

#[allow(dead_code)]
#[path = "common/sof_ordering.rs"]
mod sof_ordering;

mod sof_input_correctness_postgres_tests {
    use super::sof_ordering;
    use axum::http::{HeaderName, HeaderValue, StatusCode};
    use axum_test::TestServer;
    use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
    use futures::TryStreamExt;
    use helios_fhir::FhirVersion;
    use helios_persistence::backends::postgres::{PostgresBackend, PostgresConfig};
    use helios_persistence::core::ResourceStorage;
    use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
    use helios_rest::ServerConfig;
    use serde_json::{Value, json};
    use std::{path::PathBuf, sync::Arc};
    use testcontainers::{ImageExt, runners::AsyncRunner};
    use testcontainers_modules::postgres::Postgres;
    use tokio::sync::OnceCell;

    const X_TENANT_ID: HeaderName = HeaderName::from_static("x-tenant-id");
    const CONTENT_TYPE: HeaderName = HeaderName::from_static("content-type");

    struct SharedPg {
        host: String,
        port: u16,
        _container: testcontainers::ContainerAsync<Postgres>,
    }

    static SHARED_PG: OnceCell<SharedPg> = OnceCell::const_new();

    fn config(host: &str, port: u16) -> PostgresConfig {
        PostgresConfig {
            host: host.to_string(),
            port,
            dbname: "postgres".to_string(),
            user: "postgres".to_string(),
            password: Some("postgres".to_string()),
            max_connections: 5,
            data_dir: Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data")),
            ..Default::default()
        }
    }

    async fn shared_pg() -> &'static SharedPg {
        SHARED_PG
            .get_or_init(|| async {
                let run_id = std::env::var("GITHUB_RUN_ID").unwrap_or_default();
                let container = super::container_cleanup::with_cleanup_label(
                    Postgres::default()
                        .with_tag("16-alpine")
                        .with_label("github.run_id", &run_id),
                )
                .start()
                .await
                .expect("start PostgreSQL");
                let host = container.get_host().await.expect("host").to_string();
                let port = container.get_host_port_ipv4(5432).await.expect("port");
                let backend = PostgresBackend::new(config(&host, port))
                    .await
                    .expect("backend");
                backend.init_schema().await.expect("schema");
                SharedPg {
                    host,
                    port,
                    _container: container,
                }
            })
            .await
    }

    async fn server_with(resources: &[Value]) -> (TestServer, Arc<PostgresBackend>, String) {
        let pg = shared_pg().await;
        let backend = Arc::new(
            PostgresBackend::new(config(&pg.host, pg.port))
                .await
                .expect("backend"),
        );
        let tenant_id = format!("sof_pg_input_{}", uuid::Uuid::new_v4().simple());
        let tenant =
            TenantContext::new(TenantId::new(&tenant_id), TenantPermissions::full_access());
        for resource in resources {
            backend
                .create(
                    &tenant,
                    resource["resourceType"].as_str().unwrap(),
                    resource.clone(),
                    FhirVersion::R4,
                )
                .await
                .expect("seed resource");
        }
        let runner = backend.sof_runner().expect("in-DB runner");
        let state = helios_rest::AppState::new(Arc::clone(&backend), ServerConfig::for_testing())
            .with_sof_runner(runner);
        let server = TestServer::new(helios_rest::routing::fhir_routes::create_routes(state))
            .expect("server");
        (server, backend, tenant_id)
    }

    /// On PostgreSQL a mixed-case label is also defined folded, so `Enc` and
    /// `enc` are both the table `enc`: fine for one artifact, refused for two.
    #[tokio::test]
    async fn labels_differing_only_in_case_run_for_one_artifact_and_are_refused_for_two() {
        let patient = json!({"resourceType": "Patient", "id": "p1"});
        let (server, _backend, tenant_id) = server_with(&[patient]).await;
        let view = |url: &str| {
            json!({
                "resourceType": "ViewDefinition", "url": url, "status": "active",
                "resource": "Patient",
                "select": [{"column": [{"path": "id", "name": "id", "type": "id"}]}]
            })
        };
        let library = |code: &str, url: &str, sql: &str, deps: &[(&str, &str)]| {
            json!({
                "resourceType": "Library", "url": url, "status": "active",
                "type": {"coding": [{
                    "system": "https://sql-on-fhir.org/ig/CodeSystem/LibraryTypesCodes",
                    "code": code
                }]},
                "content": [{"contentType": "application/sql", "data": B64.encode(sql)}],
                "relatedArtifact": deps.iter().map(|(label, target)| json!({
                    "type": "depends-on", "label": label, "resource": target
                })).collect::<Vec<_>>()
            })
        };
        let (a, b) = ("http://example.org/case-a", "http://example.org/case-b");
        let mid_url = "http://example.org/case-mid";
        let mid = library("sql-view", mid_url, "SELECT * FROM enc", &[("enc", a)]);
        let upper_url = "http://example.org/case-upper";
        let upper = library(
            "sql-view",
            upper_url,
            "SELECT * FROM \"ENC\"",
            &[("ENC", a)],
        );
        for (deps, sql, status) in [
            (
                [("Enc", a), ("mid", mid_url)],
                "SELECT e.id FROM \"Enc\" e JOIN enc f ON f.id = e.id JOIN mid ON mid.id = e.id",
                StatusCode::OK,
            ),
            // Two spellings with upper case: each is found as written, quoted.
            (
                [("Enc", a), ("up", upper_url)],
                "SELECT e.id FROM \"Enc\" e JOIN \"ENC\" f ON f.id = e.id JOIN enc g ON g.id = e.id JOIN up ON up.id = e.id",
                StatusCode::OK,
            ),
            (
                [("Enc", a), ("enc", b)],
                "SELECT id FROM enc",
                StatusCode::BAD_REQUEST,
            ),
        ] {
            let subject = library("sql-query", "http://example.org/case-q", sql, &deps);
            let response = server
                .post("/$sql-run")
                .add_header(X_TENANT_ID, HeaderValue::from_str(&tenant_id).unwrap())
                .add_header(
                    CONTENT_TYPE,
                    HeaderValue::from_static("application/fhir+json"),
                )
                .json(&json!({"resourceType": "Parameters", "parameter": [
                    {"name": "_format", "valueCode": "json"},
                    {"name": "subjectResource", "resource": subject},
                    {"name": "context", "resource": view(a)},
                    {"name": "context", "resource": view(b)},
                    {"name": "context", "resource": mid.clone()},
                    {"name": "context", "resource": upper.clone()}
                ]}))
                .await;
            let text = response.text();
            assert_eq!(response.status_code(), status, "{deps:?}: {text}");
            if status == StatusCode::OK {
                assert_eq!(response.json::<Value>(), json!([{"id": "p1"}]));
            } else {
                assert!(text.contains("compared without case"), "{text}");
            }
        }
    }

    #[tokio::test]
    async fn union_dependencies_return_the_full_view_contents() {
        let resources = [
            json!({"resourceType": "Patient", "id": "p1", "name": [{"family": "One"}]}),
            json!({"resourceType": "Patient", "id": "p2", "name": [{"family": "Two"}]}),
        ];
        let (server, backend, tenant_id) = server_with(&resources).await;
        let tenant =
            TenantContext::new(TenantId::new(&tenant_id), TenantPermissions::full_access());
        let columns = json!([
            {"name": "patient_id", "path": "id", "type": "string"},
            {"name": "family", "path": "name.family", "type": "string"},
        ]);
        let union = json!({"resourceType": "ViewDefinition", "id": "union-leaf",
            "url": "http://example.org/union-leaf", "status": "active", "resource": "Patient",
            "select": [{"unionAll": [{"column": columns.clone()}, {"column": columns}]}]});
        backend
            .create(&tenant, "ViewDefinition", union.clone(), FhirVersion::R4)
            .await
            .unwrap();
        let direct: Vec<Value> = backend
            .sof_runner()
            .unwrap()
            .run_view(&tenant, union.clone(), Default::default())
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        let bundle = helios_sof::SofBundle::R4(serde_json::from_value(json!({
            "resourceType": "Bundle", "type": "collection",
            "entry": resources.iter().map(|resource| json!({"resource": resource})).collect::<Vec<_>>()
        })).unwrap());
        let oracle = helios_sof::run_view_definition(
            helios_sof::parse_view_definition_for_version(union.clone(), FhirVersion::R4).unwrap(),
            bundle,
            helios_sof::ContentType::Json,
        )
        .unwrap();
        let oracle: Vec<Value> = serde_json::from_slice(&oracle).unwrap();
        let bag = |rows: &[Value]| {
            let mut result = rows
                .iter()
                .map(|row| {
                    (
                        row["patient_id"].as_str().unwrap().to_string(),
                        row["family"].as_str().unwrap().to_string(),
                    )
                })
                .collect::<Vec<_>>();
            result.sort();
            result
        };
        let expected = vec![
            ("p1".to_string(), "One".to_string()),
            ("p1".to_string(), "One".to_string()),
            ("p2".to_string(), "Two".to_string()),
            ("p2".to_string(), "Two".to_string()),
        ];
        assert_eq!(bag(&oracle), expected);
        assert_eq!(bag(&direct), expected);
        for kind in ["sql-query", "sql-view"] {
            let subject = json!({"resourceType": "Library", "status": "active",
                "type": {"coding": [{"system": "https://sql-on-fhir.org/ig/CodeSystem/LibraryTypesCodes", "code": kind}]},
                "content": [{"contentType": "application/sql", "data": B64.encode("SELECT patient_id, family FROM u")}],
                "relatedArtifact": [{"type": "depends-on", "label": "u", "resource": "http://example.org/union-leaf"}]});
            let body = json!({"resourceType": "Parameters", "parameter": [
                {"name": "_format", "valueCode": "json"}, {"name": "subjectResource", "resource": subject}
            ]});
            let response = server
                .post("/$sql-run")
                .add_header(X_TENANT_ID, HeaderValue::from_str(&tenant_id).unwrap())
                .add_header(
                    CONTENT_TYPE,
                    HeaderValue::from_static("application/fhir+json"),
                )
                .json(&body)
                .await;
            response.assert_status(StatusCode::OK);
            let rows: Vec<Value> = response.json();
            assert_eq!(rows.len(), 4, "{kind}: retain the union multiset");
            assert_eq!(
                bag(&rows),
                expected,
                "{kind}: materialization must retain every row and its keys"
            );
        }
        let mut reversed = union;
        reversed["select"][0]["unionAll"][1]["column"]
            .as_array_mut()
            .unwrap()
            .reverse();
        let response = server
            .post("/$sql-run?_format=json")
            .add_header(X_TENANT_ID, HeaderValue::from_str(&tenant_id).unwrap())
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&reversed)
            .await;
        response.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        assert!(response.text().contains("different column schemas"));
    }

    #[tokio::test]
    async fn computed_unnest_nul_returns_422() {
        // JSONB cannot store a NUL string. The invalid request must still be
        // refused before executing SQL, independently of matching data.
        let resources = [json!({"resourceType": "Patient", "id": "computed-focus",
            "name": [{"family": "Smith"}], "extension": [{"url": "ab", "valueString": "yes"}]})];
        let (server, _, tenant_id) = server_with(&resources).await;
        for iteration in ["forEach", "forEachOrNull"] {
            for (path, status) in [
                ("extension('ab').where(true).exists()", StatusCode::OK),
                (
                    "extension('a\\u0000b').where(true).exists()",
                    StatusCode::UNPROCESSABLE_ENTITY,
                ),
                (
                    "extension('a\0b').where(true).exists()",
                    StatusCode::UNPROCESSABLE_ENTITY,
                ),
            ] {
                let view = json!({"resourceType": "ViewDefinition", "resource": "Patient", "status": "active",
                    "where": [{"path": path}],
                    "select": [{iteration: "name", "column": [{"path": "family", "name": "family"}]}]});
                let response = server
                    .post("/$sql-run?_format=json")
                    .add_header(X_TENANT_ID, HeaderValue::from_str(&tenant_id).unwrap())
                    .add_header(
                        CONTENT_TYPE,
                        HeaderValue::from_static("application/fhir+json"),
                    )
                    .json(&view)
                    .await;
                assert_eq!(
                    response.status_code(),
                    status,
                    "{iteration} {path:?}: {}",
                    response.text()
                );
                let body: Value = response.json();
                if status == StatusCode::OK {
                    assert_eq!(body, json!([{"family": "Smith"}]));
                } else {
                    assert_eq!(body["resourceType"], "OperationOutcome");
                    assert!(
                        body["issue"][0]["details"]["text"]
                            .as_str()
                            .unwrap()
                            .contains("NUL"),
                        "{body}"
                    );
                }
            }
        }
        let view = json!({"resourceType": "ViewDefinition", "resource": "Patient", "status": "active",
            "select": [{"forEach": "name.where(use = 'a\\u0000b').family", "column": [{"path": "$this", "name": "family"}]}]});
        let response = server
            .post("/$sql-run?_format=json")
            .add_header(X_TENANT_ID, HeaderValue::from_str(&tenant_id).unwrap())
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&view)
            .await;
        response.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        assert!(response.text().contains("must be a simple JSON path"));
    }

    #[tokio::test]
    async fn total_order_expanded_dependencies_materialize_without_limit() {
        use helios_rest::export::{InMemoryController, InMemorySink};
        let (_, backend, tenant_id) = server_with(&[]).await;
        let tenant =
            TenantContext::new(TenantId::new(&tenant_id), TenantPermissions::full_access());
        let recorder = sof_ordering::RecordingRunner::new(backend.sof_runner().unwrap());
        let runner: Arc<dyn helios_persistence::core::sof_runner::SofRunner> = recorder.clone();
        let controller = InMemoryController::with_shard_rows(
            runner.clone(),
            InMemorySink::new("http://localhost"),
            None,
            Some(7),
        );
        let config = ServerConfig {
            base_url: "http://localhost".into(),
            ..ServerConfig::for_testing()
        };
        let state = helios_rest::AppState::new(backend.clone(), config)
            .with_sof_runner(runner)
            .with_export_controller(Arc::new(controller));
        let server =
            TestServer::new(helios_rest::routing::fhir_routes::create_routes(state)).unwrap();
        sof_ordering::dependency_acceptance(
            &server,
            backend.as_ref(),
            &tenant,
            &tenant_id,
            recorder.as_ref(),
        )
        .await;
    }

    /// Library `$sql-run` `_limit` pushdown on PostgreSQL: below cap, 0 (preserving
    /// columns), above cap (capped at `sof_sqlquery_max_rows`), and body-over-URL.
    #[tokio::test]
    async fn sqlquery_limit_below_zero_and_above_server_cap() {
        let resources: Vec<Value> = (1..=5)
            .map(|i| {
                json!({
                    "resourceType": "Patient",
                    "id": format!("p{i}"),
                    "name": [{"family": format!("Family{i}")}]
                })
            })
            .collect();
        let (_, backend, tenant_id) = server_with(&resources).await;
        let tenant =
            TenantContext::new(TenantId::new(&tenant_id), TenantPermissions::full_access());
        let vd = json!({
            "resourceType": "ViewDefinition",
            "id": "patient-limit-vd",
            "url": "http://example.org/patient-limit-vd",
            "status": "active",
            "resource": "Patient",
            "select": [{"column": [
                {"name": "patient_id", "path": "id", "type": "string"},
                {"name": "family", "path": "name.family", "type": "string"}
            ]}]
        });
        backend
            .create(&tenant, "ViewDefinition", vd, FhirVersion::R4)
            .await
            .expect("seed view definition");

        let mut config = ServerConfig::for_testing();
        config.sof_sqlquery_max_rows = 3;
        let runner = backend.sof_runner().expect("in-DB runner");
        let state =
            helios_rest::AppState::new(Arc::clone(&backend), config).with_sof_runner(runner);
        let server =
            TestServer::new(helios_rest::routing::fhir_routes::create_routes(state)).unwrap();

        let subject = json!({
            "resourceType": "Library",
            "status": "active",
            "type": {"coding": [{"system": "https://sql-on-fhir.org/ig/CodeSystem/LibraryTypesCodes", "code": "sql-query"}]},
            "content": [{"contentType": "application/sql", "data": B64.encode("SELECT patient_id, family FROM p ORDER BY patient_id")}],
            "relatedArtifact": [{"type": "depends-on", "label": "p", "resource": "http://example.org/patient-limit-vd"}]
        });

        let post = |url: &str, format: &str, body_limit: Option<u64>| {
            let mut parameter = vec![
                json!({"name": "_format", "valueCode": format}),
                json!({"name": "subjectResource", "resource": subject.clone()}),
            ];
            if let Some(n) = body_limit {
                parameter.push(json!({"name": "_limit", "valueInteger": n}));
            }
            server
                .post(url)
                .add_header(X_TENANT_ID, HeaderValue::from_str(&tenant_id).unwrap())
                .add_header(
                    CONTENT_TYPE,
                    HeaderValue::from_static("application/fhir+json"),
                )
                .json(&json!({"resourceType": "Parameters", "parameter": parameter}))
        };

        // Below server cap (cap=3, _limit=2) -> 2 rows.
        let resp = post("/$sql-run", "json", Some(2)).await;
        resp.assert_status(StatusCode::OK);
        let rows: Vec<Value> = resp.json();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["patient_id"], "p1");
        assert_eq!(rows[1]["patient_id"], "p2");

        // _limit=0 -> 200, 0 rows, CSV header preserves column names.
        let resp = post("/$sql-run", "json", Some(0)).await;
        resp.assert_status(StatusCode::OK);
        assert!(resp.json::<Vec<Value>>().is_empty());

        let csv_resp = post("/$sql-run", "csv", Some(0)).await;
        csv_resp.assert_status(StatusCode::OK);
        let csv_text = csv_resp.text();
        assert_eq!(
            csv_text.lines().collect::<Vec<_>>(),
            vec!["patient_id,family"]
        );

        // Above server cap (_limit=100001, cap=3) -> 200, capped at 3 rows.
        let resp = post("/$sql-run", "json", Some(100_001)).await;
        resp.assert_status(StatusCode::OK);
        assert_eq!(resp.json::<Vec<Value>>().len(), 3);

        // Body _limit wins over URL _limit.
        let resp = post("/$sql-run?_limit=1", "json", Some(2)).await;
        resp.assert_status(StatusCode::OK);
        assert_eq!(resp.json::<Vec<Value>>().len(), 2);
    }

    fn obs_view_def(id: &str, url: &str, where_clause: Option<&str>) -> Value {
        let mut vd = json!({
            "resourceType": "ViewDefinition",
            "id": id,
            "url": url,
            "name": id.replace('-', "_"),
            "status": "active",
            "resource": "Observation",
            "select": [{
                "column": [
                    {"name": "id", "path": "id", "type": "id"},
                    {"name": "code", "path": "code.coding.first().code", "type": "code"},
                    {"name": "subject", "path": "subject.reference", "type": "string"}
                ]
            }]
        });
        if let Some(path) = where_clause {
            vd["where"] = json!([{"path": path}]);
        }
        vd
    }

    fn pat_view_def(id: &str, url: &str) -> Value {
        json!({
            "resourceType": "ViewDefinition",
            "id": id,
            "url": url,
            "name": id.replace('-', "_"),
            "status": "active",
            "resource": "Patient",
            "select": [{
                "column": [
                    {"name": "id", "path": "id", "type": "id"}
                ]
            }]
        })
    }

    async fn run_pg_sql_rows(
        server: &TestServer,
        tenant_id: &str,
        sql: &str,
        deps: &[(&str, &str)],
    ) -> Vec<Value> {
        let related: Vec<Value> = deps
            .iter()
            .map(|(label, url)| {
                json!({
                    "type": "depends-on",
                    "label": label,
                    "resource": url,
                })
            })
            .collect();
        let subject = json!({
            "resourceType": "Library",
            "status": "active",
            "type": {"coding": [{"system": "https://sql-on-fhir.org/ig/CodeSystem/LibraryTypesCodes", "code": "sql-query"}]},
            "content": [{"contentType": "application/sql", "data": B64.encode(sql)}],
            "relatedArtifact": related,
        });
        let resp = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_str(tenant_id).unwrap())
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&json!({
                "resourceType": "Parameters",
                "parameter": [
                    {"name": "_format", "valueCode": "json"},
                    {"name": "subjectResource", "resource": subject},
                ]
            }))
            .await;
        resp.assert_status(StatusCode::OK);
        resp.json::<Vec<Value>>()
    }

    async fn run_pg_sql_ids(
        server: &TestServer,
        tenant_id: &str,
        sql: &str,
        deps: &[(&str, &str)],
    ) -> Vec<String> {
        run_pg_sql_rows(server, tenant_id, sql, deps)
            .await
            .into_iter()
            .map(|row| row["id"].as_str().expect("id string").to_string())
            .collect()
    }

    fn reindex_param<'a>(body: &'a Value, name: &str) -> Option<&'a Value> {
        body.get("parameter")?
            .as_array()?
            .iter()
            .find(|p| p.get("name").and_then(Value::as_str) == Some(name))
    }

    async fn run_pg_observation_reindex(server: &TestServer, tenant_id: &str) -> Value {
        let kickoff = server
            .post("/Observation/$reindex")
            .add_header(X_TENANT_ID, HeaderValue::from_str(tenant_id).unwrap())
            .await;
        kickoff.assert_status(StatusCode::ACCEPTED);
        let kickoff_body: Value = kickoff.json();
        let job_id = reindex_param(&kickoff_body, "jobId")
            .and_then(|p| p.get("valueString"))
            .and_then(Value::as_str)
            .expect("jobId")
            .to_string();
        for _ in 0..200 {
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            let status = server
                .get(&format!("/$reindex-status/{job_id}"))
                .add_header(X_TENANT_ID, HeaderValue::from_str(tenant_id).unwrap())
                .await;
            if status.status_code() != StatusCode::OK {
                continue;
            }
            let body: Value = status.json();
            let state = reindex_param(&body, "status")
                .and_then(|p| p.get("valueCode"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if matches!(state, "completed" | "failed" | "cancelled") {
                return body;
            }
        }
        panic!("reindex job {job_id} did not finish in time");
    }

    /// Single-table `$sql-run` code prefiltering on PostgreSQL must parse the
    /// SQL in PostgreSQL's own dialect: nested block comments and `$$` strings
    /// must not produce phantom `code = '...'` predicates that drop rows.
    #[tokio::test]
    async fn postgres_sql_run_single_table_prefilter_honors_postgres_dialect() {
        let obs_url = "http://example.org/sof/vd/obs-dialect";
        let (server, _backend, tenant_id) = server_with(&[
            obs_view_def("obs-dialect", obs_url, None),
            json!({"resourceType": "Observation", "id": "o-a1", "status": "final", "code": {"coding": [{"system": "http://loinc.org", "code": "A"}]}}),
            json!({"resourceType": "Observation", "id": "o-a2", "status": "final", "code": {"coding": [{"system": "http://loinc.org", "code": "A"}]}}),
            json!({"resourceType": "Observation", "id": "o-b1", "status": "final", "code": {"coding": [{"system": "http://loinc.org", "code": "B"}]}}),
            json!({"resourceType": "Observation", "id": "o-c1", "status": "final", "code": {"coding": [{"system": "http://loinc.org", "code": "C"}]}}),
        ])
        .await;

        let expected = vec![
            "o-a1".to_string(),
            "o-a2".to_string(),
            "o-b1".to_string(),
            "o-c1".to_string(),
        ];

        let nested_comment_sql =
            "SELECT id FROM obs WHERE /* /* */ code = 'A' AND -- */\n true ORDER BY id";
        assert_eq!(
            run_pg_sql_ids(&server, &tenant_id, nested_comment_sql, &[("obs", obs_url)]).await,
            expected,
            "nested PostgreSQL block comment must not trigger a phantom code prefilter"
        );

        let dollar_quote_sql =
            "SELECT id FROM obs WHERE id <> $$ AND code = 'A' AND id <> $$ ORDER BY id";
        assert_eq!(
            run_pg_sql_ids(&server, &tenant_id, dollar_quote_sql, &[("obs", obs_url)]).await,
            expected,
            "PostgreSQL $$ string literal must not trigger a phantom code prefilter"
        );
    }

    async fn server_with_reindex(
        resources: &[Value],
    ) -> (TestServer, Arc<PostgresBackend>, String) {
        let pg = shared_pg().await;
        let backend = Arc::new(
            PostgresBackend::new(config(&pg.host, pg.port))
                .await
                .expect("backend"),
        );
        let tenant_id = format!("sof_pg_prefilter_{}", uuid::Uuid::new_v4().simple());
        let tenant =
            TenantContext::new(TenantId::new(&tenant_id), TenantPermissions::full_access());
        for r in resources {
            let rt = r["resourceType"].as_str().expect("resourceType");
            backend
                .create(&tenant, rt, r.clone(), FhirVersion::R4)
                .await
                .expect("seed resource");
        }
        let runner = backend.sof_runner().expect("in-DB runner");
        let reindex = Arc::new(helios_persistence::search::ReindexOperation::new(
            Arc::clone(&backend),
            backend.tenant_registries().clone(),
        ));
        let state = helios_rest::AppState::new(Arc::clone(&backend), ServerConfig::for_testing())
            .with_sof_runner(runner)
            .with_reindex(reindex);
        let server =
            TestServer::new(helios_rest::routing::fhir_routes::create_routes(state)).unwrap();
        (server, backend, tenant_id)
    }

    /// Storing a non-string JSON value at `Coding.code` (`123`, `1.00`, `1e2`,
    /// `true`, `[1]`, `{}`) must keep single-table and joined `$sql-run`
    /// results identical to an unprefiltered PostgreSQL scan, without altering
    /// the write response or causing `$reindex` failures.
    #[tokio::test]
    async fn postgres_sql_run_single_table_and_join_non_string_codes() {
        // Note: REST write paths strip empty JSON objects `{}` (#2554), so
        // `obj_empty` is written via the storage API while `obj_nonempty` and
        // the other shapes go through HTTP PUT. PostgreSQL JSONB preserves
        // numeric scale for `1.00` ("1.00") and normalizes `1e2` to "100".
        let cases: &[(&str, &str, &str, bool)] = &[
            ("int_123", "123", "123", false),
            ("dec_1_00", "1.00", "1.00", false),
            ("exp_1e2", "1e2", "100", false),
            ("bool_true", "true", "true", false),
            ("arr_1", "[1]", "[1]", false),
            ("obj_nonempty", r#"{"k":1}"#, r#"{"k": 1}"#, false),
            ("obj_empty", "{}", "{}", true),
        ];

        let mut failures = Vec::new();
        for &(case_name, raw_json_code, expected_text, via_storage) in cases {
            let obs_url = format!("http://example.org/sof/vd/obs-{case_name}");
            let obs_where_url = format!("http://example.org/sof/vd/obs-where-{case_name}");
            let pat_url = format!("http://example.org/sof/vd/pat-{case_name}");
            let where_expr = format!("(code.coding.first().code) = '{expected_text}'");

            let (server, backend, tenant_id) = server_with_reindex(&[
                obs_view_def(&format!("obs-{case_name}"), &obs_url, None),
                obs_view_def(
                    &format!("obs-where-{case_name}"),
                    &obs_where_url,
                    Some(&where_expr),
                ),
                pat_view_def(&format!("pat-{case_name}"), &pat_url),
                json!({"resourceType": "Patient", "id": "p1"}),
            ])
            .await;

            let raw_body = format!(
                r#"{{"resourceType":"Observation","id":"o-bad","status":"final","code":{{"coding":[{{"system":"http://loinc.org","code":{raw_json_code}}}]}},"subject":{{"reference":"Patient/p1"}}}}"#
            );
            if via_storage {
                let tenant =
                    TenantContext::new(TenantId::new(&tenant_id), TenantPermissions::full_access());
                let parsed: Value = serde_json::from_str(&raw_body).expect("parse raw obs");
                backend
                    .create(&tenant, "Observation", parsed, FhirVersion::R4)
                    .await
                    .expect("create malformed obs via storage");
            } else {
                // Write the malformed resource through HTTP PUT to verify the HTTP
                // response status is unchanged (201 Created).
                let put_bad = server
                    .put("/Observation/o-bad")
                    .add_header(X_TENANT_ID, HeaderValue::from_str(&tenant_id).unwrap())
                    .content_type("application/fhir+json")
                    .bytes(raw_body.into_bytes().into())
                    .await;
                put_bad.assert_status(StatusCode::CREATED);
            }

            let put_str = server
                .put("/Observation/o-str")
                .add_header(X_TENANT_ID, HeaderValue::from_str(&tenant_id).unwrap())
                .add_header(
                    CONTENT_TYPE,
                    HeaderValue::from_static("application/fhir+json"),
                )
                .json(&json!({
                    "resourceType": "Observation",
                    "id": "o-str",
                    "status": "final",
                    "code": {"coding": [{"system": "http://loinc.org", "code": expected_text}]},
                    "subject": {"reference": "Patient/p1"}
                }))
                .await;
            put_str.assert_status(StatusCode::CREATED);

            let expected_ids = vec!["o-bad".to_string(), "o-str".to_string()];

            // 0. Sanity-check against an unfiltered scan: PG itself projects
            //    `o-bad`'s `code` column as `expected_text`.
            let unfiltered = run_pg_sql_rows(
                &server,
                &tenant_id,
                "SELECT id, code FROM obs WHERE id = 'o-bad'",
                &[("obs", &obs_url)],
            )
            .await;
            assert_eq!(
                unfiltered.len(),
                1,
                "unfiltered PG scan for {case_name} must find o-bad"
            );
            assert_eq!(
                unfiltered[0]["code"].as_str(),
                Some(expected_text),
                "unfiltered PG code text for {case_name} (raw {raw_json_code}) must equal expected_text"
            );

            // 1. Single-table SQL equality (predicated via single-table code prefilter).
            let single_sql =
                format!("SELECT id FROM obs WHERE code = '{expected_text}' ORDER BY id");
            let single_got =
                run_pg_sql_ids(&server, &tenant_id, &single_sql, &[("obs", &obs_url)]).await;
            if single_got != expected_ids {
                failures.push(format!(
                    "PG single-table {case_name} (raw {raw_json_code}): got {single_got:?}, expected {expected_ids:?}"
                ));
            }

            // 2. Join on PG where the Observation view carries the code equality `where`.
            let join_sql =
                "SELECT o.id FROM obs o JOIN pat p ON o.subject = 'Patient/' || p.id ORDER BY o.id";
            let join_got = run_pg_sql_ids(
                &server,
                &tenant_id,
                join_sql,
                &[("obs", &obs_where_url), ("pat", &pat_url)],
            )
            .await;
            if join_got != expected_ids {
                failures.push(format!(
                    "PG join {case_name} (raw {raw_json_code}): got {join_got:?}, expected {expected_ids:?}"
                ));
            }

            // 3. Reindex while malformed row persists: completes cleanly with
            //    errorCount = 0 and keeps returning o-bad.
            if case_name == "int_123" {
                let reindex_body = run_pg_observation_reindex(&server, &tenant_id).await;
                assert_eq!(
                    reindex_param(&reindex_body, "status")
                        .and_then(|p| p.get("valueCode"))
                        .and_then(Value::as_str),
                    Some("completed"),
                    "reindex must complete cleanly: {reindex_body}"
                );
                let error_count = reindex_param(&reindex_body, "errorCount")
                    .and_then(|p| p.get("valueInteger"))
                    .and_then(Value::as_i64);
                assert_eq!(
                    error_count,
                    Some(0),
                    "reindex must report zero failures: {reindex_body}"
                );
                let post_reindex =
                    run_pg_sql_ids(&server, &tenant_id, &single_sql, &[("obs", &obs_url)]).await;
                if post_reindex != expected_ids {
                    failures.push(format!(
                        "PG post-reindex {case_name}: got {post_reindex:?}, expected {expected_ids:?}"
                    ));
                }

                // Fix o-bad to a valid string code and reindex again: still returns both.
                let fix_bad = server
                    .put("/Observation/o-bad")
                    .add_header(X_TENANT_ID, HeaderValue::from_str(&tenant_id).unwrap())
                    .add_header(
                        CONTENT_TYPE,
                        HeaderValue::from_static("application/fhir+json"),
                    )
                    .json(&json!({
                        "resourceType": "Observation",
                        "id": "o-bad",
                        "status": "final",
                        "code": {"coding": [{"system": "http://loinc.org", "code": "123"}]},
                        "subject": {"reference": "Patient/p1"}
                    }))
                    .await;
                fix_bad.assert_status(StatusCode::OK);
                let reindex_after = run_pg_observation_reindex(&server, &tenant_id).await;
                assert_eq!(
                    reindex_param(&reindex_after, "status")
                        .and_then(|p| p.get("valueCode"))
                        .and_then(Value::as_str),
                    Some("completed"),
                );
                assert_eq!(
                    run_pg_sql_ids(&server, &tenant_id, &single_sql, &[("obs", &obs_url)]).await,
                    expected_ids,
                );
            }
        }
        assert!(
            failures.is_empty(),
            "PG non-string code failures:\n{}",
            failures.join("\n")
        );
    }
}
