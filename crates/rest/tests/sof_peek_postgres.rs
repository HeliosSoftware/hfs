//! PostgreSQL REST integration tests for `$sql-run` `Prefer: peek` (F8, plan §7.2).
//!
//! Mirrors `sof_conformance_postgres.rs`: brings up a single shared PostgreSQL 16
//! testcontainer and exercises the full HTTP router over `PostgresBackend`:
//! - receipts for `stop=end`, `stop=rows`, `stop=scan`, and `stop=time`;
//! - a slow cartesian view answering `200 OK` with `stop=time` within
//!   `wait + 0.5 s`;
//! - `pg_stat_activity` confirming no active peek statement remains within ~1 s
//!   after the timed-out peek.
//!
//! Run with:
//!   `cargo test -p helios-rest --features postgres --test sof_peek_postgres`

#![cfg(all(feature = "postgres", feature = "R4"))]

#[path = "common/container_cleanup.rs"]
mod container_cleanup;

#[path = "common/sof_peek_library.rs"]
mod sof_peek_library;

mod sof_peek_postgres_tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use axum::http::{HeaderName, HeaderValue, StatusCode, header};
    use axum_test::TestServer;
    use helios_fhir::FhirVersion;
    use helios_persistence::backends::postgres::{PostgresBackend, PostgresConfig};
    use helios_persistence::core::ResourceStorage;
    use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
    use helios_rest::ServerConfig;
    use serde_json::{Value, json};
    use testcontainers::ImageExt;
    use testcontainers::runners::AsyncRunner;
    use testcontainers_modules::postgres::Postgres;
    use tokio::sync::OnceCell;
    use uuid::Uuid;

    const X_TENANT_ID: HeaderName = HeaderName::from_static("x-tenant-id");
    const PREFER: HeaderName = HeaderName::from_static("prefer");
    const X_HFS_PEEK: HeaderName = HeaderName::from_static("x-hfs-peek");
    const PREFERENCE_APPLIED: HeaderName = HeaderName::from_static("preference-applied");

    struct SharedPg {
        host: String,
        port: u16,
        _container: testcontainers::ContainerAsync<Postgres>,
    }

    static SHARED_PG: OnceCell<SharedPg> = OnceCell::const_new();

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
                .expect("failed to start PostgreSQL container");

                let port = container
                    .get_host_port_ipv4(5432)
                    .await
                    .expect("failed to get host port");
                let host = container
                    .get_host()
                    .await
                    .expect("failed to get host")
                    .to_string();

                let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .and_then(|p| p.parent())
                    .map(|p| p.join("data"))
                    .unwrap_or_else(|| PathBuf::from("data"));

                let config = PostgresConfig {
                    host: host.clone(),
                    port,
                    dbname: "postgres".to_string(),
                    user: "postgres".to_string(),
                    password: Some("postgres".to_string()),
                    max_connections: 5,
                    data_dir: Some(data_dir),
                    ..Default::default()
                };

                let backend = PostgresBackend::new(config)
                    .await
                    .expect("failed to create PostgresBackend");
                backend
                    .init_schema()
                    .await
                    .expect("failed to initialize schema");

                SharedPg {
                    host,
                    port,
                    _container: container,
                }
            })
            .await
    }

    async fn create_backend(max_connections: usize) -> Arc<PostgresBackend> {
        create_backend_with_fusion(max_connections, false).await
    }

    async fn create_backend_with_fusion(
        max_connections: usize,
        sof_scalar_foreach_fusion: bool,
    ) -> Arc<PostgresBackend> {
        let pg = shared_pg().await;
        let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .map(|p| p.join("data"))
            .unwrap_or_else(|| PathBuf::from("data"));
        let config = PostgresConfig {
            host: pg.host.clone(),
            port: pg.port,
            dbname: "postgres".to_string(),
            user: "postgres".to_string(),
            password: Some("postgres".to_string()),
            max_connections,
            data_dir: Some(data_dir),
            sof_scalar_foreach_fusion,
            ..Default::default()
        };
        Arc::new(
            PostgresBackend::new(config)
                .await
                .expect("failed to create PostgresBackend"),
        )
    }

    fn create_test_server(backend: Arc<PostgresBackend>, config: ServerConfig) -> TestServer {
        let runner = backend
            .sof_runner()
            .expect("PostgresBackend must provide an in-DB SOF runner");
        let state =
            helios_rest::AppState::new(Arc::clone(&backend), config).with_sof_runner(runner);
        let app = helios_rest::routing::fhir_routes::create_routes(state);
        TestServer::new(app).expect("failed to create test server")
    }

    fn tenant(id: &str) -> TenantContext {
        TenantContext::new(TenantId::new(id), TenantPermissions::full_access())
    }

    fn flat_patient_view() -> Value {
        json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{
                "column": [
                    {"name": "id", "path": "id", "type": "id"},
                    {"name": "gender", "path": "gender", "type": "code"}
                ]
            }]
        })
    }

    fn parse_receipt_field<'a>(header: &'a str, key: &str) -> Option<&'a str> {
        header.split(',').find_map(|part| {
            let (k, v) = part.trim().split_once('=')?;
            (k.trim() == key).then_some(v.trim())
        })
    }

    #[tokio::test]
    async fn postgres_rest_peek_receipts_end_rows_and_scan() {
        let backend = create_backend(5).await;
        let tid = format!("pg-peek-receipts-{}", Uuid::new_v4().simple());
        let ctx = tenant(&tid);

        for i in 0..15 {
            backend
                .create(
                    &ctx,
                    "Patient",
                    json!({
                        "resourceType": "Patient",
                        "id": format!("p-{i:04}"),
                        "gender": if i % 2 == 0 { "female" } else { "male" }
                    }),
                    FhirVersion::R4,
                )
                .await
                .expect("seed patient");
        }

        let mut config = ServerConfig::for_testing();
        config.request_timeout = 30;
        let server = create_test_server(Arc::clone(&backend), config);
        let tenant_hdr = HeaderValue::from_str(&tid).unwrap();

        // 1. stop=end (all 15 fit in first page and under limit=100).
        let end_resp = server
            .post("/$sql-run?_format=json&_limit=100")
            .add_header(X_TENANT_ID, tenant_hdr.clone())
            .add_header(PREFER, HeaderValue::from_static("peek, wait=5"))
            .json(&flat_patient_view())
            .await;
        end_resp.assert_status(StatusCode::OK);
        let end_peek = end_resp
            .headers()
            .get(&X_HFS_PEEK)
            .expect("X-HFS-Peek present")
            .to_str()
            .unwrap();
        assert_eq!(parse_receipt_field(end_peek, "complete"), Some("?1"));
        assert_eq!(parse_receipt_field(end_peek, "stop"), Some("end"));
        assert_eq!(parse_receipt_field(end_peek, "basis"), Some("all"));
        assert_eq!(parse_receipt_field(end_peek, "fidelity"), Some("exact"));
        assert_eq!(parse_receipt_field(end_peek, "rows"), Some("15"));
        assert_eq!(parse_receipt_field(end_peek, "resources"), Some("15"));
        assert_eq!(
            end_resp
                .headers()
                .get(&PREFERENCE_APPLIED)
                .and_then(|v| v.to_str().ok()),
            Some("peek=prefix, wait=5")
        );
        assert_eq!(
            end_resp
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        // 2. stop=rows on the final page (limit=5 out of 15).
        let rows_resp = server
            .post("/$sql-run?_format=json&_limit=5")
            .add_header(X_TENANT_ID, tenant_hdr.clone())
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .json(&flat_patient_view())
            .await;
        rows_resp.assert_status(StatusCode::OK);
        let rows_peek = rows_resp
            .headers()
            .get(&X_HFS_PEEK)
            .unwrap()
            .to_str()
            .unwrap();
        assert_eq!(parse_receipt_field(rows_peek, "complete"), Some("?0"));
        assert_eq!(parse_receipt_field(rows_peek, "stop"), Some("rows"));
        assert_eq!(parse_receipt_field(rows_peek, "basis"), Some("all"));
        assert_eq!(parse_receipt_field(rows_peek, "fidelity"), Some("exact"));
        assert_eq!(parse_receipt_field(rows_peek, "rows"), Some("5"));

        // 3. stop=scan: cap max_resources at 5 with a zero-match filter.
        let mut scan_config = ServerConfig::for_testing();
        scan_config.request_timeout = 30;
        scan_config.sof_peek_max_resources = 5;
        let scan_server = create_test_server(backend, scan_config);
        let zero_match_view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "where": [{"path": "gender = 'unknown'"}],
            "select": [{"column": [{"name": "id", "path": "id", "type": "id"}]}]
        });
        let scan_resp = scan_server
            .post("/$sql-run?_format=json&_limit=100")
            .add_header(X_TENANT_ID, tenant_hdr)
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .json(&zero_match_view)
            .await;
        scan_resp.assert_status(StatusCode::OK);
        let scan_peek = scan_resp
            .headers()
            .get(&X_HFS_PEEK)
            .unwrap()
            .to_str()
            .unwrap();
        assert_eq!(parse_receipt_field(scan_peek, "complete"), Some("?0"));
        assert_eq!(parse_receipt_field(scan_peek, "stop"), Some("scan"));
        assert_eq!(parse_receipt_field(scan_peek, "basis"), Some("prefix"));
        assert_eq!(parse_receipt_field(scan_peek, "fidelity"), Some("subset"));
        assert_eq!(parse_receipt_field(scan_peek, "rows"), Some("0"));
        assert_eq!(parse_receipt_field(scan_peek, "resources"), Some("5"));
    }

    #[tokio::test]
    async fn postgres_rest_peek_timeout_answers_200_within_budget_and_clears_pg_stat_activity() {
        let backend = create_backend(5).await;
        let observer_backend = create_backend(2).await;
        let tid = format!("pg-peek-time-{}", Uuid::new_v4().simple());
        let ctx = tenant(&tid);

        // Seed heavy Patients whose `unionAll` over a triple lateral expansion
        // forces PostgreSQL to materialize and sort millions of rows for the
        // deterministic per-page ORDER BY before LIMIT can emit a row,
        // reliably hitting PostgreSQL `SET LOCAL statement_timeout` at wait=1.
        let names: Vec<Value> = (0..120)
            .map(|i| json!({"family": format!("Fam{i}")}))
            .collect();
        let addrs: Vec<Value> = (0..120)
            .map(|i| json!({"city": format!("City{i}")}))
            .collect();
        let telecoms: Vec<Value> = (0..120)
            .map(|i| json!({"value": format!("555-{i:04}")}))
            .collect();
        for i in 0..8 {
            backend
                .create(
                    &ctx,
                    "Patient",
                    json!({
                        "resourceType": "Patient",
                        "id": format!("heavy-{i:03}"),
                        "name": names,
                        "address": addrs,
                        "telecom": telecoms,
                    }),
                    FhirVersion::R4,
                )
                .await
                .expect("seed heavy patient");
        }

        let slow_view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{
                "unionAll": [
                    {
                        "select": [
                            {"forEach": "name", "column": [{"name": "f", "path": "family", "type": "string"}]},
                            {"forEach": "address", "column": [{"name": "c", "path": "city", "type": "string"}]},
                            {"forEach": "telecom", "column": [{"name": "t", "path": "value", "type": "string"}]}
                        ]
                    },
                    {
                        "select": [
                            {"forEach": "name", "column": [{"name": "f", "path": "family", "type": "string"}]},
                            {"forEach": "address", "column": [{"name": "c", "path": "city", "type": "string"}]},
                            {"forEach": "telecom", "column": [{"name": "t", "path": "value", "type": "string"}]}
                        ]
                    }
                ]
            }]
        });

        let mut config = ServerConfig::for_testing();
        config.request_timeout = 30;
        let server = create_test_server(backend, config);

        let started = Instant::now();
        let resp = server
            .post("/$sql-run?_format=json&_limit=100")
            .add_header(X_TENANT_ID, HeaderValue::from_str(&tid).unwrap())
            .add_header(PREFER, HeaderValue::from_static("peek, wait=1"))
            .json(&slow_view)
            .await;
        let elapsed = started.elapsed();

        resp.assert_status(StatusCode::OK);
        assert!(
            elapsed <= Duration::from_millis(1500),
            "timed-out peek must answer within wait + 0.5 s, took {elapsed:?}"
        );
        let peek_hdr = resp
            .headers()
            .get(&X_HFS_PEEK)
            .expect("X-HFS-Peek present")
            .to_str()
            .unwrap();
        assert_eq!(parse_receipt_field(peek_hdr, "complete"), Some("?0"));
        assert_eq!(parse_receipt_field(peek_hdr, "stop"), Some("time"));
        assert_eq!(parse_receipt_field(peek_hdr, "basis"), Some("prefix"));
        assert_eq!(parse_receipt_field(peek_hdr, "fidelity"), Some("subset"));

        // Confirm PostgreSQL cancelled the statement and no active peek query
        // remains in `pg_stat_activity` within ~1 s.
        let observer = observer_backend
            .get_client()
            .await
            .expect("observer PG connection");
        let deadline = Instant::now() + Duration::from_secs(1);
        let active_peek_queries: Vec<String> = loop {
            let rows = observer
                .query(
                    "SELECT query FROM pg_stat_activity \
                     WHERE datname = current_database() \
                       AND pid <> pg_backend_pid() \
                       AND state = 'active' \
                       AND query ILIKE '%resources%' \
                       AND query ILIKE '%telecom%' \
                       AND query ILIKE '%address%'",
                    &[],
                )
                .await
                .expect("query pg_stat_activity");
            let queries: Vec<String> = rows.into_iter().map(|r| r.get::<_, String>(0)).collect();
            if queries.is_empty() || Instant::now() >= deadline {
                break queries;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert!(
            active_peek_queries.is_empty(),
            "expected no active peek statements in pg_stat_activity after timeout, found: {active_peek_queries:?}"
        );
    }

    #[tokio::test]
    async fn postgres_rest_library_row_wise_and_oneshot_g4_repeat_and_explain() {
        let backend = create_backend(5).await;
        let tid = format!("pg-peek-lib-{}", Uuid::new_v4().simple());
        super::sof_peek_library::seed_patients_and_observations(backend.as_ref(), &tid, 15).await;

        let mut config = ServerConfig::for_testing();
        config.request_timeout = 30;
        let server = create_test_server(Arc::clone(&backend), config);

        // Shared inline Library peek assertions.
        super::sof_peek_library::assert_inline_library_peek_contract(&server, &tid, 15, 15).await;
        super::sof_peek_library::assert_inline_library_cohort_contract(&server, &tid, true, false)
            .await;
        let mut capped_config = ServerConfig::for_testing();
        capped_config.request_timeout = 30;
        capped_config.sof_peek_first_page_size = Some(2);
        capped_config.sof_peek_max_resources = 4;
        let capped_server = create_test_server(Arc::clone(&backend), capped_config);
        super::sof_peek_library::assert_inline_library_peek_capped_join(&capped_server, &tid, 4)
            .await;

        let tenant_hdr = HeaderValue::from_str(&tid).unwrap();
        let pt_vd =
            super::sof_peek_library::patient_view("http://example.org/ViewDefinition/pg-lib-pts");
        let obs_vd = super::sof_peek_library::observation_view(
            "http://example.org/ViewDefinition/pg-lib-obs",
        );

        // 1. RowWise G4 repeat at stop=rows (_limit=5 over 15 patients, multi-page via first_page_size=3).
        let mut rw_config = ServerConfig::for_testing();
        rw_config.request_timeout = 30;
        rw_config.sof_peek_first_page_size = Some(3);
        let rw_server = create_test_server(Arc::clone(&backend), rw_config);
        let rw_body = super::sof_peek_library::inline_library_parameters(
            "SELECT patient_id, gender FROM pts",
            &[("pts", pt_vd.clone())],
            "json",
            Some(5),
        );
        let rw_first = rw_server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, tenant_hdr.clone())
            .add_header(PREFER, HeaderValue::from_static("peek, wait=5"))
            .json(&rw_body)
            .await;
        rw_first.assert_status(StatusCode::OK);
        let rw_second = rw_server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, tenant_hdr.clone())
            .add_header(PREFER, HeaderValue::from_static("peek, wait=5"))
            .json(&rw_body)
            .await;
        rw_second.assert_status(StatusCode::OK);
        let rw_peek = rw_first
            .headers()
            .get(&X_HFS_PEEK)
            .unwrap()
            .to_str()
            .unwrap();
        assert_eq!(parse_receipt_field(rw_peek, "stop"), Some("rows"));
        assert_eq!(parse_receipt_field(rw_peek, "rows"), Some("5"));
        assert_eq!(parse_receipt_field(rw_peek, "complete"), Some("?0"));
        assert_eq!(
            rw_first.text(),
            rw_second.text(),
            "G4: repeated RowWise Library peek at stop=rows must return identical rows and order"
        );

        // 2. OneShot join G4 repeat at stop=rows (_limit=5 over 15x15 join, capped at 6 resources -> joins=unaligned).
        let mut os_config = ServerConfig::for_testing();
        os_config.request_timeout = 30;
        os_config.sof_peek_first_page_size = Some(6);
        os_config.sof_peek_max_resources = 6;
        let os_server = create_test_server(Arc::clone(&backend), os_config);
        let os_body = super::sof_peek_library::inline_library_parameters(
            "SELECT p.patient_id, o.obs_id FROM pts p INNER JOIN obs o ON p.patient_id = o.patient_id",
            &[("pts", pt_vd), ("obs", obs_vd)],
            "json",
            Some(5),
        );
        let os_first = os_server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, tenant_hdr.clone())
            .add_header(PREFER, HeaderValue::from_static("peek=prefix, wait=5"))
            .json(&os_body)
            .await;
        os_first.assert_status(StatusCode::OK);
        let os_second = os_server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, tenant_hdr)
            .add_header(PREFER, HeaderValue::from_static("peek=prefix, wait=5"))
            .json(&os_body)
            .await;
        os_second.assert_status(StatusCode::OK);
        let os_peek = os_first
            .headers()
            .get(&X_HFS_PEEK)
            .unwrap()
            .to_str()
            .unwrap();
        assert_eq!(parse_receipt_field(os_peek, "stop"), Some("rows"));
        assert_eq!(parse_receipt_field(os_peek, "basis"), Some("prefix"));
        assert_eq!(parse_receipt_field(os_peek, "fidelity"), Some("subset"));
        assert_eq!(parse_receipt_field(os_peek, "joins"), Some("unaligned"));
        assert_eq!(parse_receipt_field(os_peek, "rows"), Some("5"));
        assert_eq!(
            os_first.text(),
            os_second.text(),
            "G4: repeated OneShot Library peek at stop=rows must return identical rows and order"
        );

        // 2b. R8: PostgreSQL canonical ordering (`ROW(__hfs_peek_q.*)::text COLLATE "C"`)
        // survives duplicate output columns named `peek_q` or `__hfs_peek_q`.
        for sql in [
            "SELECT patient_id AS peek_q, gender AS peek_q FROM pts",
            "SELECT patient_id AS __hfs_peek_q, gender AS __hfs_peek_q FROM pts",
        ] {
            let dup_body = super::sof_peek_library::inline_library_parameters(
                sql,
                &[(
                    "pts",
                    super::sof_peek_library::patient_view(
                        "http://example.org/ViewDefinition/pg-lib-dup-pts",
                    ),
                )],
                "json",
                Some(5),
            );
            let dup_first = rw_server
                .post("/$sql-run")
                .add_header(X_TENANT_ID, HeaderValue::from_str(&tid).unwrap())
                .add_header(PREFER, HeaderValue::from_static("peek, wait=5"))
                .json(&dup_body)
                .await;
            dup_first.assert_status(StatusCode::OK);
            let dup_second = rw_server
                .post("/$sql-run")
                .add_header(X_TENANT_ID, HeaderValue::from_str(&tid).unwrap())
                .add_header(PREFER, HeaderValue::from_static("peek, wait=5"))
                .json(&dup_body)
                .await;
            dup_second.assert_status(StatusCode::OK);
            assert_eq!(
                dup_first.text(),
                dup_second.text(),
                "R8: canonical ordering must succeed and be repeatable for `{sql}`"
            );
        }

        // 3. R12: EXPLAIN assertion on the composed and wrapped production
        // statement with bound parameters: sliced CTE uses an index scan with
        // an Index Cond referencing `id`.
        let client = backend.get_client().await.expect("pg client");
        let explain_tid = format!("pg-peek-explain-{}", Uuid::new_v4().simple());
        let explain_ctx = tenant(&explain_tid);
        for i in 0..400 {
            backend
                .create(
                    &explain_ctx,
                    "Patient",
                    json!({"resourceType": "Patient", "id": format!("ep-{i:04}"), "gender": "female"}),
                    FhirVersion::R4,
                )
                .await
                .expect("seed explain patient");
        }
        client
            .batch_execute("ANALYZE resources")
            .await
            .expect("analyze resources");

        let explain_query = helios_persistence::core::sof_runner::NativeSqlQuery {
            relations: vec![helios_persistence::core::sof_runner::NativeRelation {
                name: "__sof_node_0".to_string(),
                display: "pts".to_string(),
                labels: vec!["pts".to_string()],
                source: helios_persistence::core::sof_runner::NativeRelationSource::View(
                    flat_patient_view(),
                ),
                slice: Some(helios_persistence::core::sof_runner::ViewSlice::Range {
                    after: "ep-0001".to_string(),
                    through: "ep-0010".to_string(),
                }),
            }],
            sql: "SELECT id, gender FROM pts".to_string(),
            bindings: Vec::new(),
            filters: helios_persistence::core::sof_runner::ViewFilters::default(),
            max_rows: 101,
            timeout: Duration::from_secs(5),
            peek: true,
            peek_order: helios_persistence::core::sof_runner::PeekOrder::Canonical { columns: 2 },
            export: false,
        };
        let plan_json = backend
            .explain_sql_query(FhirVersion::R4, &explain_ctx, explain_query)
            .await
            .expect("explain composed and wrapped sliced query");

        fn index_cond_has_resource_id_predicate(cond: &str) -> bool {
            // Require a standalone `id` column comparison (`(id >`, `(id <=`,
            // `(id =`, etc.), never matching `tenant_id` or `resource_id` (S8).
            // PostgreSQL may render the column with a cast, as in
            // `((id)::text > 'ep-0001'::text)`.
            let bytes = cond.as_bytes();
            for (idx, _) in cond.match_indices("id") {
                let prev_ok =
                    idx == 0 || !(bytes[idx - 1].is_ascii_alphanumeric() || bytes[idx - 1] == b'_');
                let after = idx + 2;
                let next_ok = after == bytes.len()
                    || !(bytes[after].is_ascii_alphanumeric() || bytes[after] == b'_');
                if prev_ok && next_ok {
                    let mut rest = &cond[after..];
                    for cast in [")::text", "::text"] {
                        if let Some(stripped) = rest.strip_prefix(cast) {
                            rest = stripped;
                            break;
                        }
                    }
                    let rest = rest.trim_start();
                    if rest.starts_with('>') || rest.starts_with('<') || rest.starts_with('=') {
                        return true;
                    }
                }
            }
            false
        }
        assert!(!index_cond_has_resource_id_predicate(
            "((tenant_id = $1) AND (resource_type = $2))"
        ));
        assert!(index_cond_has_resource_id_predicate(
            "((tenant_id = $1) AND (resource_type = $2) AND (id > $3) AND (id <= $4))"
        ));
        assert!(index_cond_has_resource_id_predicate(
            "((tenant_id = $1) AND (resource_type = $2) AND (id = ANY ($3::text[])))"
        ));
        assert!(index_cond_has_resource_id_predicate(
            "((tenant_id = 't'::text) AND ((id)::text > 'ep-0001'::text))"
        ));
        assert!(!index_cond_has_resource_id_predicate(
            "((tenant_id)::text = 't'::text)"
        ));

        fn has_id_index_scan(node: &Value) -> bool {
            let is_index_scan = node
                .get("Node Type")
                .and_then(Value::as_str)
                .is_some_and(|t| {
                    matches!(t, "Index Scan" | "Index Only Scan" | "Bitmap Index Scan")
                });
            let index_cond_has_id = node
                .get("Index Cond")
                .and_then(Value::as_str)
                .is_some_and(index_cond_has_resource_id_predicate);
            if is_index_scan && index_cond_has_id {
                return true;
            }
            if let Some(plan) = node.get("Plan")
                && has_id_index_scan(plan)
            {
                return true;
            }
            if let Some(plans) = node.get("Plans").and_then(Value::as_array)
                && plans.iter().any(has_id_index_scan)
            {
                return true;
            }
            if let Some(arr) = node.as_array()
                && arr.iter().any(has_id_index_scan)
            {
                return true;
            }
            false
        }

        assert!(
            has_id_index_scan(&plan_json),
            "expected PostgreSQL EXPLAIN on composed+wrapped sliced query to use an index scan with an Index Cond on `id`, got:\n{plan_json}"
        );

        // 4. H4-B: EXPLAIN on the production cohort compartment ID query
        // (`search_index` reference lookup) and a `ViewSlice::Ids` CTE.
        for i in 0..400 {
            backend
                .create(
                    &explain_ctx,
                    "Observation",
                    json!({
                        "resourceType": "Observation",
                        "id": format!("eo-{i:04}"),
                        "status": "final",
                        "subject": {"reference": format!("Patient/ep-{:04}", i % 400)},
                        "code": {"coding": [{"system": "http://loinc.org", "code": "8302-2"}]}
                    }),
                    FhirVersion::R4,
                )
                .await
                .expect("seed explain observation");
        }
        client
            .batch_execute("ANALYZE search_index; ANALYZE resources")
            .await
            .expect("analyze search_index and resources");

        let cohort_explain = backend
            .explain_cohort_resource_ids(
                FhirVersion::R4,
                &explain_ctx,
                "Observation",
                &["ep-0001".to_string(), "ep-0002".to_string()],
                100,
            )
            .await
            .expect("explain cohort_resource_ids");

        fn index_cond_has_value_reference_eq(cond: &str) -> bool {
            cond.contains("value_reference = ") || cond.contains("value_reference = ANY")
        }
        assert!(index_cond_has_value_reference_eq(
            "((tenant_id = $1) AND (resource_type = $2) AND (param_name = ANY ($3::text[])) AND (value_reference = ANY ($4::text[])))"
        ));
        assert!(!index_cond_has_value_reference_eq(
            "((tenant_id = $1) AND (resource_type = $2) AND (value_reference IS NOT NULL))"
        ));

        fn has_reference_index_scan(node: &Value) -> bool {
            let is_index_scan = node
                .get("Node Type")
                .and_then(Value::as_str)
                .is_some_and(|t| {
                    matches!(t, "Index Scan" | "Index Only Scan" | "Bitmap Index Scan")
                });
            let uses_ref_eq = node
                .get("Index Cond")
                .and_then(Value::as_str)
                .is_some_and(index_cond_has_value_reference_eq);
            if is_index_scan && uses_ref_eq {
                return true;
            }
            if let Some(plan) = node.get("Plan")
                && has_reference_index_scan(plan)
            {
                return true;
            }
            if let Some(plans) = node.get("Plans").and_then(Value::as_array)
                && plans.iter().any(has_reference_index_scan)
            {
                return true;
            }
            if let Some(arr) = node.as_array()
                && arr.iter().any(has_reference_index_scan)
            {
                return true;
            }
            false
        }

        assert!(
            has_reference_index_scan(&cohort_explain),
            "expected PostgreSQL EXPLAIN on cohort_resource_ids to use an index scan with a value_reference equality Index Cond, got:\n{cohort_explain}"
        );

        // B11: High-fan-out patient (>= 200 Observations) with EXPLAIN
        // (ANALYZE, BUFFERS) on the production cohort compartment ID query.
        backend
            .create(
                &explain_ctx,
                "Patient",
                json!({
                    "resourceType": "Patient",
                    "id": "ep-fanout",
                    "gender": "female"
                }),
                FhirVersion::R4,
            )
            .await
            .expect("seed high-fan-out patient");
        for i in 0..220 {
            backend
                .create(
                    &explain_ctx,
                    "Observation",
                    json!({
                        "resourceType": "Observation",
                        "id": format!("eof-{i:04}"),
                        "status": "final",
                        "subject": {"reference": "Patient/ep-fanout"},
                        "code": {"coding": [{"system": "http://loinc.org", "code": "8302-2"}]}
                    }),
                    FhirVersion::R4,
                )
                .await
                .expect("seed high-fan-out observation");
        }
        client
            .batch_execute("ANALYZE search_index; ANALYZE resources")
            .await
            .expect("analyze search_index and resources after fanout seed");

        let fanout_explain = backend
            .explain_cohort_resource_ids_analyze(
                FhirVersion::R4,
                &explain_ctx,
                "Observation",
                &["ep-fanout".to_string()],
                500,
            )
            .await
            .expect("explain analyze high-fan-out cohort_resource_ids");
        println!(
            "HIGH_FANOUT_COHORT_EXPLAIN_ANALYZE:\n{}",
            serde_json::to_string_pretty(&fanout_explain).unwrap()
        );
        assert!(
            has_reference_index_scan(&fanout_explain),
            "expected EXPLAIN (ANALYZE, BUFFERS) on high-fan-out cohort_resource_ids to seek value_reference via Index Cond, got:\n{fanout_explain}"
        );

        let ids_explain_query = helios_persistence::core::sof_runner::NativeSqlQuery {
            relations: vec![helios_persistence::core::sof_runner::NativeRelation {
                name: "__sof_node_0".to_string(),
                display: "pts".to_string(),
                labels: vec!["pts".to_string()],
                source: helios_persistence::core::sof_runner::NativeRelationSource::View(
                    flat_patient_view(),
                ),
                slice: Some(helios_persistence::core::sof_runner::ViewSlice::Ids(
                    std::sync::Arc::from(["ep-0001".to_string(), "ep-0002".to_string()]),
                )),
            }],
            sql: "SELECT id, gender FROM pts".to_string(),
            bindings: Vec::new(),
            filters: helios_persistence::core::sof_runner::ViewFilters::default(),
            max_rows: 101,
            timeout: Duration::from_secs(5),
            peek: true,
            peek_order: helios_persistence::core::sof_runner::PeekOrder::Canonical { columns: 2 },
            export: false,
        };
        let ids_plan_json = backend
            .explain_sql_query(FhirVersion::R4, &explain_ctx, ids_explain_query)
            .await
            .expect("explain composed ViewSlice::Ids query");
        assert!(
            has_id_index_scan(&ids_plan_json),
            "expected PostgreSQL EXPLAIN on ViewSlice::Ids CTE to use an index scan with an Index Cond on `id`, got:\n{ids_plan_json}"
        );
    }

    #[tokio::test]
    async fn postgres_rest_peek_prefix_and_cohort_scalar_foreach_fusion_parity() {
        use std::collections::BTreeMap;

        fn receipt_without_ms(header: &str) -> BTreeMap<String, String> {
            let mut map: BTreeMap<String, String> =
                super::sof_peek_library::parse_rfc8941_dict(header)
                    .into_iter()
                    .collect();
            map.remove("elapsed-ms");
            map
        }

        assert!(
            !PostgresConfig::default().sof_scalar_foreach_fusion,
            "PostgresConfig must default to sof_scalar_foreach_fusion = false"
        );
        let default_backend = create_backend_with_fusion(5, false).await;
        let fused_backend = create_backend_with_fusion(5, true).await;

        let tid = format!("pg-peek-fusion-{}", Uuid::new_v4().simple());
        let ctx = tenant(&tid);
        for i in 0..10 {
            default_backend
                .create(
                    &ctx,
                    "Patient",
                    json!({
                        "resourceType": "Patient",
                        "id": format!("pf-{i:04}"),
                        "gender": if i % 2 == 0 { "female" } else { "male" }
                    }),
                    FhirVersion::R4,
                )
                .await
                .expect("seed patient");

            let condition = match i % 4 {
                0 => json!({
                    "resourceType": "Condition",
                    "id": format!("cf-{i:04}"),
                    "subject": {"reference": format!("Patient/pf-{i:04}")},
                    "code": {"coding": [
                        {"system": "http://snomed.info/sct", "code": format!("44054006-{i}")},
                        {"system": "http://hl7.org/fhir/sid/icd-10-cm", "code": "E11.9"}
                    ]}
                }),
                1 => json!({
                    "resourceType": "Condition",
                    "id": format!("cf-{i:04}"),
                    "subject": {"reference": format!("Patient/pf-{i:04}")},
                    "code": {"coding": [
                        {"system": "http://hl7.org/fhir/sid/icd-10-cm", "code": "I10"}
                    ]}
                }),
                2 => json!({
                    "resourceType": "Condition",
                    "id": format!("cf-{i:04}"),
                    "subject": {"reference": format!("Patient/pf-{i:04}")},
                    "code": {"coding": []}
                }),
                _ => json!({
                    "resourceType": "Condition",
                    "id": format!("cf-{i:04}"),
                    "subject": {"reference": format!("Patient/pf-{i:04}")}
                }),
            };
            default_backend
                .create(&ctx, "Condition", condition, FhirVersion::R4)
                .await
                .expect("seed condition");
        }

        let make_server = |backend: Arc<PostgresBackend>| {
            let mut config = ServerConfig::for_testing();
            config.request_timeout = 30;
            config.sof_peek_first_page_size = Some(3);
            create_test_server(backend, config)
        };
        let default_server = make_server(Arc::clone(&default_backend));
        let fused_server = make_server(Arc::clone(&fused_backend));
        let tenant_hdr = HeaderValue::from_str(&tid).unwrap();

        let cond_view = |url: &str, mode: &str| {
            json!({
                "resourceType": "ViewDefinition",
                "url": url,
                "name": "conditions_coding",
                "status": "active",
                "resource": "Condition",
                "select": [
                    {
                        "column": [
                            {"name": "cond_id", "path": "id", "type": "id"},
                            {"name": "patient_id", "path": "subject.getReferenceKey(Patient)", "type": "string"}
                        ]
                    },
                    {
                        mode: "code.coding",
                        "column": [
                            {"name": "code", "path": "code", "type": "code"},
                            {"name": "system", "path": "system", "type": "uri"}
                        ]
                    }
                ]
            })
        };

        // 1. Prefix peek parity on direct ViewDefinitions (`forEach` and `forEachOrNull`
        //    over `code.coding`, both paginated `stop=rows` and full `stop=end`).
        for (mode, limit, expected_stop) in [
            ("forEach", 5, "rows"),
            ("forEach", 100, "end"),
            ("forEachOrNull", 5, "rows"),
            ("forEachOrNull", 100, "end"),
        ] {
            let vd = cond_view(
                &format!("http://example.org/ViewDefinition/pg-peek-fusion-{mode}"),
                mode,
            );
            let url = format!("/$sql-run?_format=json&_limit={limit}");
            let def_resp = default_server
                .post(&url)
                .add_header(X_TENANT_ID, tenant_hdr.clone())
                .add_header(PREFER, HeaderValue::from_static("peek=prefix, wait=5"))
                .json(&vd)
                .await;
            let fused_resp = fused_server
                .post(&url)
                .add_header(X_TENANT_ID, tenant_hdr.clone())
                .add_header(PREFER, HeaderValue::from_static("peek=prefix, wait=5"))
                .json(&vd)
                .await;
            def_resp.assert_status(StatusCode::OK);
            fused_resp.assert_status(StatusCode::OK);
            assert_eq!(
                fused_resp.text(),
                def_resp.text(),
                "prefix peek row mismatch for {mode} limit={limit}"
            );
            assert_eq!(
                fused_resp.headers().get(&PREFERENCE_APPLIED),
                def_resp.headers().get(&PREFERENCE_APPLIED),
                "prefix peek Preference-Applied mismatch for {mode} limit={limit}"
            );
            let def_peek = def_resp
                .headers()
                .get(&X_HFS_PEEK)
                .expect("default X-HFS-Peek")
                .to_str()
                .unwrap();
            let fused_peek = fused_resp
                .headers()
                .get(&X_HFS_PEEK)
                .expect("fused X-HFS-Peek")
                .to_str()
                .unwrap();
            let def_dict = receipt_without_ms(def_peek);
            let fused_dict = receipt_without_ms(fused_peek);
            assert_eq!(
                fused_dict.get("stop").map(String::as_str),
                Some(expected_stop),
                "unexpected stop for {mode} limit={limit}: {fused_peek}"
            );
            assert_eq!(
                fused_dict, def_dict,
                "prefix peek X-HFS-Peek receipt mismatch for {mode} limit={limit}"
            );
        }

        // 2. Cohort peek parity on an inline sql-query Library joining Patient
        //    with the `forEach: "code.coding"` Condition view.
        let pt_vd = super::sof_peek_library::patient_view(
            "http://example.org/ViewDefinition/pg-peek-fusion-pts",
        );
        let cond_vd = cond_view(
            "http://example.org/ViewDefinition/pg-peek-fusion-conds",
            "forEach",
        );
        let cohort_body = super::sof_peek_library::inline_library_parameters(
            "SELECT p.patient_id, c.cond_id, c.code \
             FROM pts p INNER JOIN conds c ON p.patient_id = c.patient_id \
             ORDER BY p.patient_id, c.cond_id, c.code",
            &[("pts", pt_vd.clone()), ("conds", cond_vd.clone())],
            "json",
            Some(100),
        );
        let def_cohort = default_server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, tenant_hdr.clone())
            .add_header(
                PREFER,
                HeaderValue::from_static("peek=cohort; patients=4, wait=5"),
            )
            .json(&cohort_body)
            .await;
        let fused_cohort = fused_server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, tenant_hdr.clone())
            .add_header(
                PREFER,
                HeaderValue::from_static("peek=cohort; patients=4, wait=5"),
            )
            .json(&cohort_body)
            .await;
        def_cohort.assert_status(StatusCode::OK);
        fused_cohort.assert_status(StatusCode::OK);
        assert_eq!(
            fused_cohort.text(),
            def_cohort.text(),
            "cohort peek row mismatch with sof_scalar_foreach_fusion=true"
        );
        let cohort_rows: Vec<Value> = serde_json::from_str(&fused_cohort.text()).unwrap();
        assert!(
            !cohort_rows.is_empty(),
            "cohort peek over 4 patients must return Condition coding rows"
        );
        assert_eq!(
            fused_cohort.headers().get(&PREFERENCE_APPLIED),
            def_cohort.headers().get(&PREFERENCE_APPLIED),
            "cohort peek Preference-Applied mismatch"
        );
        let pref_applied = fused_cohort
            .headers()
            .get(&PREFERENCE_APPLIED)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        assert!(
            pref_applied.contains("peek=cohort"),
            "expected peek=cohort in Preference-Applied, got: {pref_applied}"
        );
        let def_cohort_dict = receipt_without_ms(
            def_cohort
                .headers()
                .get(&X_HFS_PEEK)
                .expect("default cohort X-HFS-Peek")
                .to_str()
                .unwrap(),
        );
        let fused_cohort_dict = receipt_without_ms(
            fused_cohort
                .headers()
                .get(&X_HFS_PEEK)
                .expect("fused cohort X-HFS-Peek")
                .to_str()
                .unwrap(),
        );
        assert_eq!(
            fused_cohort_dict.get("basis").map(String::as_str),
            Some("cohort")
        );
        assert_eq!(
            fused_cohort_dict.get("patients").map(String::as_str),
            Some("4")
        );
        assert_eq!(
            fused_cohort_dict, def_cohort_dict,
            "cohort peek X-HFS-Peek receipt mismatch"
        );
    }
}
