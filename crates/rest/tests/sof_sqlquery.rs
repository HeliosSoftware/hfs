//! Integration tests for `POST /$sql-run` (SoF v2).

#[allow(dead_code)]
#[path = "common/sof_ordering.rs"]
mod sof_ordering;

mod sof_sqlquery_tests {
    use super::sof_ordering;
    use axum::http::{HeaderName, HeaderValue, StatusCode};
    use axum_test::TestServer;
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as B64;
    use helios_fhir::FhirVersion;
    use helios_persistence::backends::sqlite::SqliteBackend;
    use helios_persistence::core::ResourceStorage;
    use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
    use helios_rest::ServerConfig;
    use serde_json::{Value, json};
    use std::sync::Arc;

    const X_TENANT_ID: HeaderName = HeaderName::from_static("x-tenant-id");
    const CONTENT_TYPE: HeaderName = HeaderName::from_static("content-type");

    const LIB_TYPE_SYSTEM: &str = "https://sql-on-fhir.org/ig/CodeSystem/LibraryTypesCodes";
    /// Relative `Type/{id}` reference used in `relatedArtifact.resource`. The
    /// spec pins this slot to `canonical([Resource])`, but FHIR servers
    /// commonly accept a relative reference there — and ViewDefinition has no
    /// standard `url` search parameter, so a relative reference is the
    /// portable lookup form on HFS.
    const PATIENT_VIEW_REF: &str = "ViewDefinition/patient-flat";
    const PATIENT_VIEW_ID: &str = "patient-flat";

    async fn create_test_server() -> (TestServer, Arc<SqliteBackend>) {
        create_test_server_with_config(ServerConfig::for_testing()).await
    }

    async fn create_test_server_with_config(
        config: ServerConfig,
    ) -> (TestServer, Arc<SqliteBackend>) {
        let backend = SqliteBackend::with_config(":memory:", Default::default())
            .expect("failed to create SQLite backend");
        backend.init_schema().expect("failed to init schema");
        let backend = Arc::new(backend);

        let runner = backend
            .sof_runner()
            .expect("SqliteBackend must provide an in-DB SOF runner");

        let state =
            helios_rest::AppState::new(Arc::clone(&backend), config).with_sof_runner(runner);
        let app = helios_rest::routing::fhir_routes::create_routes(state);
        let server = TestServer::new(app).expect("failed to create test server");

        (server, backend)
    }

    fn tenant() -> TenantContext {
        TenantContext::new(
            TenantId::new("test-tenant"),
            TenantPermissions::full_access(),
        )
    }

    async fn seed_patient(backend: &SqliteBackend, id: &str, family: &str, active: bool) {
        let p = json!({
            "resourceType": "Patient",
            "id": id,
            "name": [{"family": family}],
            "active": active,
        });
        backend
            .create(&tenant(), "Patient", p, FhirVersion::R4)
            .await
            .expect("seed patient");
    }

    /// Seeds a ViewDefinition that flattens `Patient` to (`patient_id`, `family`, `active`)
    /// and returns the relative `ViewDefinition/{id}` reference for use in
    /// `relatedArtifact.resource`.
    async fn seed_patient_view(backend: &SqliteBackend) -> String {
        let vd = json!({
            "resourceType": "ViewDefinition",
            "id": PATIENT_VIEW_ID,
            "url": "http://example.org/sof/ViewDefinition/patient-flat",
            "name": "patient_flat",
            "version": "1.0.0",
            "resource": "Patient",
            "status": "active",
            "select": [{
                "column": [
                    {"path": "id", "name": "patient_id", "type": "string"},
                    {"path": "name.family", "name": "family", "type": "string"},
                    {"path": "active", "name": "active", "type": "boolean"}
                ]
            }]
        });
        backend
            .create_or_update(
                &tenant(),
                "ViewDefinition",
                PATIENT_VIEW_ID,
                vd,
                FhirVersion::R4,
            )
            .await
            .expect("seed view definition");
        PATIENT_VIEW_REF.to_string()
    }

    /// Build a spec-conforming SQLQuery Library with the given SQL, depends-on URL,
    /// and declared parameters.
    fn library_with_canonical_vd(
        sql: &str,
        depends_on_url: &str,
        label: &str,
        parameters: Vec<Value>,
    ) -> Value {
        let data = B64.encode(sql.as_bytes());
        let mut lib = json!({
            "resourceType": "Library",
            "id": "demo",
            "status": "active",
            "type": {"coding": [{"system": LIB_TYPE_SYSTEM, "code": "sql-query"}]},
            "content": [{ "contentType": "application/sql", "data": data }],
            "relatedArtifact": [{
                "type": "depends-on",
                "label": label,
                "resource": depends_on_url
            }],
        });
        if !parameters.is_empty() {
            lib["parameter"] = json!(parameters);
        }
        lib
    }

    fn run_body_inline(library: Value, format: &str, inner_params: Option<Value>) -> Value {
        let mut entries = vec![
            json!({"name": "_format", "valueCode": format}),
            json!({"name": "subjectResource", "resource": library}),
        ];
        if let Some(p) = inner_params {
            entries.push(json!({"name": "parameters", "resource": p}));
        }
        json!({"resourceType": "Parameters", "parameter": entries})
    }

    fn run_body_reference(reference: &str, format: &str, inner_params: Option<Value>) -> Value {
        let mut entries = vec![
            json!({"name": "_format", "valueCode": format}),
            json!({"name": "subjectReference", "valueReference": {"reference": reference}}),
        ];
        if let Some(p) = inner_params {
            entries.push(json!({"name": "parameters", "resource": p}));
        }
        json!({"resourceType": "Parameters", "parameter": entries})
    }

    // =========================================================================
    // Happy path: queryResource with canonical depends-on
    // =========================================================================

    #[tokio::test]
    async fn queryresource_with_canonical_vd_csv() {
        let (server, backend) = create_test_server().await;
        seed_patient(&backend, "p1", "Smith", true).await;
        seed_patient(&backend, "p2", "Jones", false).await;
        let vd_url = seed_patient_view(&backend).await;

        let lib = library_with_canonical_vd(
            "SELECT patient_id, family FROM t ORDER BY patient_id",
            &vd_url,
            "t",
            vec![],
        );
        let body = run_body_inline(lib, "csv", None);

        let response = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&body)
            .await;

        response.assert_status(StatusCode::OK);
        let ct = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(ct.starts_with("text/csv"), "got {ct}");
        let text = response.text();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "patient_id,family");
        assert!(text.contains("p1,Smith"));
        assert!(text.contains("p2,Jones"));
    }

    #[tokio::test]
    async fn queryresource_returns_json_array() {
        let (server, backend) = create_test_server().await;
        seed_patient(&backend, "x1", "Doe", true).await;
        let vd_url = seed_patient_view(&backend).await;

        let lib = library_with_canonical_vd("SELECT patient_id FROM t", &vd_url, "t", vec![]);
        let body = run_body_inline(lib, "json", None);

        let response = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&body)
            .await;
        response.assert_status(StatusCode::OK);
        let v: Value = response.json();
        assert!(v.is_array());
        assert_eq!(v[0]["patient_id"], json!("x1"));
    }

    // =========================================================================
    // queryReference resolution: by relative reference and by canonical URL
    // =========================================================================

    #[tokio::test]
    async fn queryreference_by_relative_library_id() {
        let (server, backend) = create_test_server().await;
        seed_patient(&backend, "p1", "Smith", true).await;
        let vd_url = seed_patient_view(&backend).await;
        let lib = library_with_canonical_vd("SELECT patient_id FROM t", &vd_url, "t", vec![]);
        backend
            .create(&tenant(), "Library", lib, FhirVersion::R4)
            .await
            .expect("seed library");

        let body = run_body_reference("Library/demo", "json", None);
        let response = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&body)
            .await;
        response.assert_status(StatusCode::OK);
        let v: Value = response.json();
        assert_eq!(v[0]["patient_id"], json!("p1"));
    }

    // =========================================================================
    // Parameter binding (injection-safe)
    // =========================================================================

    #[tokio::test]
    async fn parameter_binding_filters_by_string_with_injection_payload() {
        let (server, backend) = create_test_server().await;
        seed_patient(&backend, "p1", "Smith", true).await;
        seed_patient(&backend, "p2", "Jones", true).await;
        let vd_url = seed_patient_view(&backend).await;
        // SQL payload injected via the parameter value; must be bound as data.
        let injection = "Smith'; DROP TABLE t; --";

        let lib = library_with_canonical_vd(
            "SELECT patient_id, family FROM t WHERE family = :family",
            &vd_url,
            "t",
            vec![json!({"name": "family", "use": "in", "type": "string"})],
        );
        let inner = json!({
            "resourceType": "Parameters",
            "parameter": [{"name": "family", "valueString": injection}]
        });
        let body = run_body_inline(lib, "ndjson", Some(inner));

        let response = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&body)
            .await;
        response.assert_status(StatusCode::OK);
        let text = response.text();
        assert!(!text.contains("Smith"));
        // Follow-up COUNT proves the DROP didn't fire (the engine is per-request,
        // but if injection had worked, the prior request's bytes would have shown
        // unexpected behavior — the more rigorous proof).
        let lib2 = library_with_canonical_vd("SELECT COUNT(*) AS n FROM t", &vd_url, "t", vec![]);
        let body2 = run_body_inline(lib2, "json", None);
        let r2 = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&body2)
            .await;
        r2.assert_status(StatusCode::OK);
        let v: Value = r2.json();
        assert_eq!(v[0]["n"], json!(2));
    }

    // =========================================================================
    // _format=fhir output
    // =========================================================================

    #[tokio::test]
    async fn fhir_output_uses_column_types() {
        let (server, backend) = create_test_server().await;
        seed_patient(&backend, "p1", "Smith", true).await;
        let vd_url = seed_patient_view(&backend).await;

        let lib = library_with_canonical_vd(
            "SELECT patient_id, family, active FROM t",
            &vd_url,
            "t",
            vec![],
        );
        let body = run_body_inline(lib, "fhir", None);

        let response = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&body)
            .await;
        response.assert_status(StatusCode::OK);
        let v: Value = response.json();
        assert_eq!(v["resourceType"], json!("Parameters"));
        let row = &v["parameter"][0]["part"];
        let active_part = row
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "active")
            .expect("active part present");
        assert!(active_part.get("valueBoolean").is_some(), "{active_part}");
    }

    // =========================================================================
    // Naming a stored Library as the subject
    // =========================================================================

    /// `$sql-run` is `instance=false`, so a stored Library is named by
    /// `subjectReference` rather than by an instance-level URL.
    #[tokio::test]
    async fn subject_reference_binds_stored_library() {
        let (server, backend) = create_test_server().await;
        seed_patient(&backend, "p1", "Smith", true).await;
        let vd_url = seed_patient_view(&backend).await;
        let lib = library_with_canonical_vd("SELECT patient_id FROM t", &vd_url, "t", vec![]);
        backend
            .create(&tenant(), "Library", lib, FhirVersion::R4)
            .await
            .expect("seed library");

        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "_format", "valueCode": "json"},
                {"name": "subjectReference", "valueReference": {"reference": "Library/demo"}}
            ]
        });
        let response = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&body)
            .await;
        response.assert_status(StatusCode::OK);
        let v: Value = response.json();
        assert_eq!(v[0]["patient_id"], json!("p1"));
    }

    /// The pre-ballot type- and instance-level Library endpoints were
    /// consolidated into the system-level `$sql-run`.
    #[tokio::test]
    async fn pre_ballot_library_urls_are_not_routed() {
        let (server, _) = create_test_server().await;
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [{"name": "_format", "valueCode": "json"}]
        });
        for url in [
            "/Library/$sqlquery-run",
            "/Library/demo/$sqlquery-run",
            "/$sqlquery-run",
        ] {
            let response = server
                .post(url)
                .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
                .add_header(
                    CONTENT_TYPE,
                    HeaderValue::from_static("application/fhir+json"),
                )
                .json(&body)
                .expect_failure()
                .await;
            assert_ne!(
                response.status_code(),
                StatusCode::OK,
                "{url} was consolidated into $sql-run"
            );
        }
    }

    // =========================================================================
    // Errors
    // =========================================================================

    #[tokio::test]
    async fn missing_format_defaults_to_ndjson() {
        // SoF v2 PR #353: `_format` is `0..1` and defaults to `ndjson` when
        // neither `_format` (body or query) nor a usable `Accept` header is
        // supplied. Previously returned 400; now returns ndjson.
        let (server, backend) = create_test_server().await;
        seed_patient(&backend, "p1", "Smith", true).await;
        let vd_url = seed_patient_view(&backend).await;
        let lib = library_with_canonical_vd("SELECT patient_id FROM t", &vd_url, "t", vec![]);
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [{"name": "subjectResource", "resource": lib}]
        });
        let response = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&body)
            .await;
        response.assert_status(StatusCode::OK);
        let content_type = response
            .header(axum::http::header::CONTENT_TYPE)
            .to_str()
            .unwrap()
            .to_string();
        assert!(
            content_type.starts_with("application/x-ndjson"),
            "default _format should be ndjson, got Content-Type: {content_type}"
        );
    }

    /// SoF v2 PR #353: `_limit` truncates the final result set silently;
    /// returning fewer rows than the cap is not an error.
    #[tokio::test]
    async fn limit_in_body_truncates_silently() {
        let (server, backend) = create_test_server().await;
        seed_patient(&backend, "p1", "Smith", true).await;
        seed_patient(&backend, "p2", "Jones", false).await;
        seed_patient(&backend, "p3", "Lee", true).await;
        let vd_url = seed_patient_view(&backend).await;
        let lib = library_with_canonical_vd(
            "SELECT patient_id FROM t ORDER BY patient_id",
            &vd_url,
            "t",
            vec![],
        );
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "_format", "valueCode": "json"},
                {"name": "subjectResource", "resource": lib},
                {"name": "_limit", "valueInteger": 2}
            ]
        });
        let response = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&body)
            .await;
        response.assert_status(StatusCode::OK);
        let rows: Value = response.json();
        assert_eq!(
            rows.as_array().map(|a| a.len()),
            Some(2),
            "_limit=2 should cap at 2 rows, got {rows}"
        );
    }

    /// A final result cap must not truncate the ViewDefinition dependency before SQL runs.
    #[tokio::test]
    async fn limit_on_final_query_does_not_truncate_view_dependency_above_preview_cap() {
        let (server, backend) = create_test_server().await;
        for i in 0..80 {
            seed_patient(&backend, &format!("count-all-{i:03}"), "CountAll", true).await;
        }
        let vd_url = seed_patient_view(&backend).await;
        let library =
            library_with_canonical_vd("SELECT COUNT(*) AS total FROM t", &vd_url, "t", vec![]);
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "_format", "valueCode": "json"},
                {"name": "subjectResource", "resource": library},
                {"name": "_limit", "valueInteger": 1}
            ]
        });
        let response = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&body)
            .await;
        response.assert_status(StatusCode::OK);
        let rows: Value = response.json();
        assert_eq!(
            rows,
            json!([{"total": 80}]),
            "_limit=1 caps the final query, while COUNT must see all 80 dependency rows"
        );
    }

    /// Posts a `$sql-run` for `library` with `extra` Parameters entries and
    /// returns the response.
    async fn post_library_run(
        server: &TestServer,
        url: &str,
        library: Value,
        extra: Vec<Value>,
    ) -> axum_test::TestResponse {
        let mut entries = vec![
            json!({"name": "_format", "valueCode": "json"}),
            json!({"name": "subjectResource", "resource": library}),
        ];
        entries.extend(extra);
        server
            .post(url)
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&json!({"resourceType": "Parameters", "parameter": entries}))
            .await
    }

    /// `$sql-run` as Parquet, selecting from the ViewDefinition at `vd_ref`.
    async fn run_sql_as_parquet(
        server: &TestServer,
        sql: &str,
        vd_ref: &str,
    ) -> axum_test::TestResponse {
        let library = library_with_canonical_vd(sql, vd_ref, "t", vec![]);
        server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&json!({"resourceType": "Parameters", "parameter": [
                {"name": "_format", "valueCode": "parquet"},
                {"name": "subjectResource", "resource": library},
            ]}))
            .await
    }

    /// SQLite stores a `boolean` column as the integers 0/1; the typed Parquet
    /// schema must still be `Boolean` and carry the values (#569 review).
    #[tokio::test]
    async fn sqlquery_parquet_boolean_column_from_sqlite_integers() {
        use arrow::array::{Array, BooleanArray};
        use arrow::datatypes::DataType;
        use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

        let (server, backend) = create_test_server().await;
        seed_patient(&backend, "p1", "Smith", true).await;
        seed_patient(&backend, "p2", "Jones", false).await;
        let vd_ref = seed_patient_view(&backend).await;

        let response = run_sql_as_parquet(
            &server,
            "SELECT patient_id, active FROM t ORDER BY patient_id",
            &vd_ref,
        )
        .await;
        assert_eq!(
            response.status_code(),
            StatusCode::OK,
            "{}",
            response.text()
        );
        let builder =
            ParquetRecordBatchReaderBuilder::try_new(response.into_bytes()).expect("valid parquet");
        assert_eq!(
            builder
                .schema()
                .field_with_name("active")
                .unwrap()
                .data_type(),
            &DataType::Boolean
        );
        let mut values = Vec::new();
        for batch in builder.build().unwrap() {
            let batch = batch.unwrap();
            let active = batch
                .column_by_name("active")
                .unwrap()
                .as_any()
                .downcast_ref::<BooleanArray>()
                .expect("boolean array");
            values.extend((0..active.len()).map(|i| active.value(i)));
        }
        assert_eq!(values, vec![true, false]);
    }

    /// An `ansi/type` tag on a ViewDefinition column survives into the
    /// `$sql-run` Parquet schema (#569 review): `DOUBLE PRECISION` on an
    /// `integer` column gives `Float64`, not the default `Int32`.
    #[tokio::test]
    async fn sqlquery_parquet_honours_ansi_type_tag_of_the_view_column() {
        use arrow::datatypes::DataType;
        use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

        let (server, backend) = create_test_server().await;
        backend
            .create(
                &tenant(),
                "Patient",
                json!({"resourceType": "Patient", "id": "p1", "multipleBirthInteger": 2}),
                FhirVersion::R4,
            )
            .await
            .expect("seed patient");
        backend
            .create_or_update(
                &tenant(),
                "ViewDefinition",
                "patient-tagged",
                json!({
                    "resourceType": "ViewDefinition",
                    "id": "patient-tagged",
                    "name": "patient_tagged",
                    "resource": "Patient",
                    "status": "active",
                    "select": [{"column": [
                        {"path": "id", "name": "patient_id", "type": "string"},
                        {"path": "multipleBirthInteger", "name": "birth_n", "type": "integer",
                         "tag": [{"name": "ansi/type", "value": "DOUBLE PRECISION"}]}
                    ]}]
                }),
                FhirVersion::R4,
            )
            .await
            .expect("seed view definition");

        let response = run_sql_as_parquet(
            &server,
            "SELECT patient_id, birth_n FROM t",
            "ViewDefinition/patient-tagged",
        )
        .await;
        assert_eq!(
            response.status_code(),
            StatusCode::OK,
            "{}",
            response.text()
        );
        let builder =
            ParquetRecordBatchReaderBuilder::try_new(response.into_bytes()).expect("valid parquet");
        assert_eq!(
            builder
                .schema()
                .field_with_name("birth_n")
                .unwrap()
                .data_type(),
            &DataType::Float64
        );
    }

    /// #1701: `patient`, `group` and `_since` narrow every dependency
    /// ViewDefinition of a Library subject.
    #[tokio::test]
    async fn dependency_views_honour_patient_group_and_since() {
        let (server, backend) = create_test_server().await;
        for id in ["p1", "p2", "p3"] {
            seed_patient(&backend, id, "Smith", true).await;
        }
        backend
            .create(
                &tenant(),
                "Group",
                json!({
                    "resourceType": "Group",
                    "id": "g1",
                    "type": "person",
                    "actual": true,
                    "member": [{"entity": {"reference": "Patient/p2"}}]
                }),
                FhirVersion::R4,
            )
            .await
            .expect("seed group");
        let vd_url = seed_patient_view(&backend).await;
        let lib = library_with_canonical_vd(
            "SELECT patient_id FROM t ORDER BY patient_id",
            &vd_url,
            "t",
            vec![],
        );

        let cases: Vec<(&str, Vec<Value>, Value)> = vec![
            (
                "/$sql-run",
                vec![json!({"name": "patient", "valueReference": {"reference": "Patient/p1"}})],
                json!([{"patient_id": "p1"}]),
            ),
            (
                "/$sql-run",
                vec![json!({"name": "group", "valueReference": {"reference": "Group/g1"}})],
                json!([{"patient_id": "p2"}]),
            ),
            (
                "/$sql-run?patient=Patient/p3",
                vec![],
                json!([{"patient_id": "p3"}]),
            ),
            (
                "/$sql-run",
                vec![json!({"name": "_since", "valueInstant": "2999-01-01T00:00:00Z"})],
                json!([]),
            ),
            (
                "/$sql-run",
                vec![json!({"name": "group", "valueReference": {"reference": "Group/missing"}})],
                json!([]),
            ),
            (
                "/$sql-run",
                vec![json!({"name": "_since", "valueInstant": "2000-01-01T00:00:00Z"})],
                json!([
                    {"patient_id": "p1"},
                    {"patient_id": "p2"},
                    {"patient_id": "p3"}
                ]),
            ),
        ];
        for (url, extra, expected) in cases {
            let response = post_library_run(&server, url, lib.clone(), extra.clone()).await;
            response.assert_status(StatusCode::OK);
            let rows: Value = response.json();
            assert_eq!(rows, expected, "url={url} extra={extra:?}");
        }
    }

    /// #1701: `_limit` caps the subject's final rows, never a filtered
    /// dependency: two patients reach the leaf, the COUNT sees both, and the
    /// single result row survives `_limit=1`.
    #[tokio::test]
    async fn limit_caps_final_rows_not_filtered_dependencies() {
        let (server, backend) = create_test_server().await;
        for id in ["p1", "p2", "p3"] {
            seed_patient(&backend, id, "Smith", true).await;
        }
        let vd_url = seed_patient_view(&backend).await;
        let lib =
            library_with_canonical_vd("SELECT COUNT(*) AS total FROM t", &vd_url, "t", vec![]);
        let response = post_library_run(
            &server,
            "/$sql-run",
            lib,
            vec![
                json!({"name": "patient", "valueReference": {"reference": "Patient/p1"}}),
                json!({"name": "patient", "valueReference": {"reference": "Patient/p2"}}),
                json!({"name": "_limit", "valueInteger": 1}),
            ],
        )
        .await;
        response.assert_status(StatusCode::OK);
        let rows: Value = response.json();
        assert_eq!(rows, json!([{"total": 2}]));
    }

    /// An unparsable `_since` is a 400 for a Library subject, as for a
    /// ViewDefinition (#1550).
    #[tokio::test]
    async fn invalid_since_returns_400_for_library_subject() {
        let (server, backend) = create_test_server().await;
        let vd_url = seed_patient_view(&backend).await;
        let lib = library_with_canonical_vd("SELECT patient_id FROM t", &vd_url, "t", vec![]);
        let response = post_library_run(
            &server,
            "/$sql-run",
            lib,
            vec![json!({"name": "_since", "valueInstant": "yesterday"})],
        )
        .await;
        response.assert_status(StatusCode::BAD_REQUEST);
    }

    /// `_limit` works from the URL query string too, and body wins on conflict.
    #[tokio::test]
    async fn limit_in_query_truncates_silently() {
        let (server, backend) = create_test_server().await;
        seed_patient(&backend, "p1", "Smith", true).await;
        seed_patient(&backend, "p2", "Jones", false).await;
        seed_patient(&backend, "p3", "Lee", true).await;
        let vd_url = seed_patient_view(&backend).await;
        let lib = library_with_canonical_vd(
            "SELECT patient_id FROM t ORDER BY patient_id",
            &vd_url,
            "t",
            vec![],
        );
        let body = run_body_inline(lib, "json", None);
        let response = server
            .post("/$sql-run?_limit=1")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&body)
            .await;
        response.assert_status(StatusCode::OK);
        let rows: Value = response.json();
        assert_eq!(
            rows.as_array().map(|a| a.len()),
            Some(1),
            "_limit=1 (query) should cap at 1 row, got {rows}"
        );
    }

    /// Result set smaller than `_limit` returns all rows without erroring.
    #[tokio::test]
    async fn limit_larger_than_result_is_not_an_error() {
        let (server, backend) = create_test_server().await;
        seed_patient(&backend, "p1", "Smith", true).await;
        let vd_url = seed_patient_view(&backend).await;
        let lib = library_with_canonical_vd("SELECT patient_id FROM t", &vd_url, "t", vec![]);
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "_format", "valueCode": "json"},
                {"name": "subjectResource", "resource": lib},
                {"name": "_limit", "valueInteger": 100}
            ]
        });
        let response = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&body)
            .await;
        response.assert_status(StatusCode::OK);
        let rows: Value = response.json();
        assert_eq!(rows.as_array().map(|a| a.len()), Some(1));
    }

    #[tokio::test]
    async fn non_select_sql_returns_400() {
        let (server, backend) = create_test_server().await;
        let vd_url = seed_patient_view(&backend).await;
        let lib = library_with_canonical_vd("DELETE FROM t", &vd_url, "t", vec![]);
        let body = run_body_inline(lib, "json", None);
        let response = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&body)
            .await;
        response.assert_status(StatusCode::BAD_REQUEST);
    }

    /// #1702: a `WITH`-prefixed INSERT / UPDATE parses as a query but is still
    /// rejected as non-SELECT SQL before anything runs.
    #[tokio::test]
    async fn with_prefixed_insert_or_update_returns_400() {
        let (server, backend) = create_test_server().await;
        let vd_url = seed_patient_view(&backend).await;
        for (sql, keyword) in [
            (
                "WITH c AS (SELECT 'p9' AS id) INSERT INTO t (patient_id) SELECT id FROM c",
                "INSERT",
            ),
            ("WITH c AS (SELECT 1) UPDATE t SET family = 'x'", "UPDATE"),
        ] {
            let lib = library_with_canonical_vd(sql, &vd_url, "t", vec![]);
            let response = post_inline_json(&server, lib).await;
            response.assert_status(StatusCode::BAD_REQUEST);
            let outcome: Value = response.json();
            assert_eq!(
                outcome["issue"][0]["details"]["text"],
                format!("only SELECT queries are allowed; {keyword} statements are not permitted"),
                "{sql}"
            );
        }
    }

    #[tokio::test]
    async fn source_parameter_returns_400() {
        // Spec marks `source` as 0..1 — an external data source containing
        // ViewDefinition tables. We don't implement external sources, so a
        // request that supplies one is asking for behavior we can't honor.
        // Per the spec's error mapping, return 400 BadRequest.
        let (server, backend) = create_test_server().await;
        seed_patient(&backend, "p1", "Smith", true).await;
        let vd_url = seed_patient_view(&backend).await;
        let lib = library_with_canonical_vd("SELECT patient_id FROM t", &vd_url, "t", vec![]);
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "_format", "valueCode": "json"},
                {"name": "subjectResource", "resource": lib},
                {"name": "source", "valueString": "http://example.org/data.ndjson"}
            ]
        });
        let response = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&body)
            .await;
        response.assert_status(StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn format_from_query_string() {
        let (server, backend) = create_test_server().await;
        seed_patient(&backend, "p1", "Smith", true).await;
        let vd_url = seed_patient_view(&backend).await;
        let lib =
            library_with_canonical_vd("SELECT patient_id, family FROM t", &vd_url, "t", vec![]);
        // No `_format` in the body; only in the URL query.
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [{"name": "subjectResource", "resource": lib}]
        });
        let response = server
            .post("/$sql-run?_format=csv")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&body)
            .await;
        response.assert_status(StatusCode::OK);
        let ct = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(ct.starts_with("text/csv"), "got {ct}");
        assert!(response.text().contains("p1,Smith"));
    }

    #[tokio::test]
    async fn format_from_accept_header() {
        let (server, backend) = create_test_server().await;
        seed_patient(&backend, "p1", "Smith", true).await;
        let vd_url = seed_patient_view(&backend).await;
        let lib = library_with_canonical_vd("SELECT patient_id FROM t", &vd_url, "t", vec![]);
        // No _format in body or URL; rely on Accept.
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [{"name": "subjectResource", "resource": lib}]
        });
        let response = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .add_header(
                HeaderName::from_static("accept"),
                HeaderValue::from_static("application/x-ndjson"),
            )
            .json(&body)
            .await;
        response.assert_status(StatusCode::OK);
        let ct = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(ct.starts_with("application/x-ndjson"), "got {ct}");
    }

    #[tokio::test]
    async fn body_format_wins_over_query_string() {
        let (server, backend) = create_test_server().await;
        seed_patient(&backend, "p1", "Smith", true).await;
        let vd_url = seed_patient_view(&backend).await;
        let lib = library_with_canonical_vd("SELECT patient_id FROM t", &vd_url, "t", vec![]);
        let body = run_body_inline(lib, "json", None);
        // URL says csv, body says json — body wins.
        let response = server
            .post("/$sql-run?_format=csv")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&body)
            .await;
        response.assert_status(StatusCode::OK);
        let ct = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(ct.starts_with("application/json"), "got {ct}");
    }

    #[tokio::test]
    async fn accept_fhir_json_wraps_flat_format_as_binary() {
        let (server, backend) = create_test_server().await;
        seed_patient(&backend, "p1", "Smith", true).await;
        let vd_url = seed_patient_view(&backend).await;
        let lib =
            library_with_canonical_vd("SELECT patient_id, family FROM t", &vd_url, "t", vec![]);
        let body = run_body_inline(lib, "csv", None);
        let response = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .add_header(
                HeaderName::from_static("accept"),
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&body)
            .await;
        response.assert_status(StatusCode::OK);
        let ct = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(ct.starts_with("application/fhir+json"), "got {ct}");
        let v: Value = response.json();
        assert_eq!(v["resourceType"], json!("Binary"));
        assert!(
            v["contentType"]
                .as_str()
                .unwrap_or("")
                .starts_with("text/csv")
        );
        let data = v["data"].as_str().expect("Binary.data string");
        let decoded = B64.decode(data).expect("Binary.data is valid base64");
        let text = String::from_utf8(decoded).expect("decoded csv is utf8");
        assert!(text.contains("p1,Smith"), "decoded csv: {text}");
    }

    #[tokio::test]
    async fn both_query_resource_and_query_reference_returns_400() {
        let (server, backend) = create_test_server().await;
        let vd_url = seed_patient_view(&backend).await;
        let lib = library_with_canonical_vd("SELECT 1 FROM t", &vd_url, "t", vec![]);
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "_format", "valueCode": "json"},
                {"name": "subjectResource", "resource": lib},
                {"name": "subjectReference", "valueReference": {"reference": "Library/other"}}
            ]
        });
        let response = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&body)
            .await;
        response.assert_status(StatusCode::BAD_REQUEST);
    }

    /// A `subjectReference` naming a Library that does not exist is a 404: the
    /// subject is what the operation is about, so it cannot proceed without it.
    #[tokio::test]
    async fn subject_reference_to_absent_library_returns_404() {
        let (server, _) = create_test_server().await;
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "_format", "valueCode": "json"},
                {"name": "subjectReference", "valueString": "Library/does-not-exist"}
            ]
        });
        let response = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&body)
            .await;
        response.assert_status(StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn unknown_supplied_parameter_returns_400() {
        let (server, backend) = create_test_server().await;
        seed_patient(&backend, "p1", "Smith", true).await;
        let vd_url = seed_patient_view(&backend).await;
        let lib = library_with_canonical_vd("SELECT patient_id FROM t", &vd_url, "t", vec![]);
        let inner = json!({
            "resourceType": "Parameters",
            "parameter": [{"name": "nope", "valueString": "x"}]
        });
        let body = run_body_inline(lib, "json", Some(inner));
        let response = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&body)
            .await;
        response.assert_status(StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn missing_required_parameter_returns_400() {
        let (server, backend) = create_test_server().await;
        seed_patient(&backend, "p1", "Smith", true).await;
        let vd_url = seed_patient_view(&backend).await;
        let lib = library_with_canonical_vd(
            "SELECT patient_id FROM t WHERE family = :family",
            &vd_url,
            "t",
            vec![json!({"name": "family", "use": "in", "type": "string"})],
        );
        let body = run_body_inline(lib, "json", None);
        let response = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&body)
            .await;
        response.assert_status(StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn missing_library_returns_404() {
        let (server, _) = create_test_server().await;
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "_format", "valueCode": "json"},
                {"name": "subjectReference", "valueReference": {"reference": "Library/does-not-exist"}}
            ]
        });
        let response = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&body)
            .await;
        response.assert_status(StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn unknown_view_definition_returns_404() {
        // Spec: "Library or ViewDefinition not found" → 404. Both the
        // relative `ViewDefinition/{id}` and the canonical-URL lookup
        // paths now return 404 consistently.
        let (server, _) = create_test_server().await;
        let lib = library_with_canonical_vd(
            "SELECT 1 FROM t",
            "ViewDefinition/does-not-exist",
            "t",
            vec![],
        );
        let body = run_body_inline(lib, "json", None);
        let response = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&body)
            .await;
        response.assert_status(StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn unknown_canonical_view_definition_returns_404() {
        // Same expectation when the depends-on resource is an unresolved
        // canonical URL rather than a relative reference.
        let (server, _) = create_test_server().await;
        let lib = library_with_canonical_vd(
            "SELECT 1 FROM t",
            "http://example.org/ViewDefinition/never-registered",
            "t",
            vec![],
        );
        let body = run_body_inline(lib, "json", None);
        let response = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&body)
            .await;
        response.assert_status(StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn library_without_sql_query_type_returns_422() {
        let (server, backend) = create_test_server().await;
        let vd_url = seed_patient_view(&backend).await;
        let mut lib = library_with_canonical_vd("SELECT 1 FROM t", &vd_url, "t", vec![]);
        // Strip the spec-required Library.type → 422 MalformedLibrary.
        lib.as_object_mut().unwrap().remove("type");
        let body = run_body_inline(lib, "json", None);
        let response = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&body)
            .await;
        response.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn inline_view_definition_in_related_artifact_returns_422() {
        // SoF v2 SQLQuery profile pins relatedArtifact.resource to canonical(...);
        // an inline ViewDefinition object must be rejected as malformed.
        let (server, _) = create_test_server().await;
        let data = B64.encode("SELECT 1 FROM t".as_bytes());
        let lib = json!({
            "resourceType": "Library",
            "type": {"coding": [{"system": LIB_TYPE_SYSTEM, "code": "sql-query"}]},
            "content": [{ "contentType": "application/sql", "data": data }],
            "relatedArtifact": [{
                "type": "depends-on",
                "label": "t",
                "resource": {"resourceType": "ViewDefinition"}
            }]
        });
        let body = run_body_inline(lib, "json", None);
        let response = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&body)
            .await;
        response.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    }

    // =========================================================================
    // Capability statement
    // =========================================================================

    /// A Library subject runs through the same `$sql-run` the CapabilityStatement
    /// advertises; there is no separate `$sqlquery-run` to declare.
    #[tokio::test]
    async fn capabilities_declare_one_run_operation() {
        let (server, _) = create_test_server().await;
        let response = server
            .get("/metadata")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .await;
        response.assert_status(StatusCode::OK);
        let v: Value = response.json();
        let names: Vec<&str> = v["rest"][0]["operation"]
            .as_array()
            .expect("rest[0].operation")
            .iter()
            .filter_map(|op| op["name"].as_str())
            .collect();
        assert!(names.contains(&"sql-run"), "{names:?}");
        assert!(
            !names.contains(&"sqlquery-run"),
            "$sqlquery-run was consolidated into $sql-run: {names:?}"
        );
    }

    // =========================================================================
    // Inline `context` artifacts on `$sql-run`
    // =========================================================================

    /// A `$sql-run` with an inline `queryResource` whose `depends-on`
    /// ViewDefinition is supplied via `context` in the same body succeeds
    /// without the ViewDefinition being stored on the server.
    #[tokio::test]
    async fn inline_view_resource_satisfies_depends_on_without_storage() {
        let (server, backend) = create_test_server().await;
        seed_patient(&backend, "p1", "Smith", true).await;
        seed_patient(&backend, "p2", "Jones", false).await;

        let vd_url = "http://example.org/sof/ViewDefinition/patient-flat-inline";
        let vd = json!({
            "resourceType": "ViewDefinition",
            "url": vd_url,
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [
                {"path": "id", "name": "patient_id", "type": "string"},
                {"path": "name.family", "name": "family", "type": "string"}
            ]}]
        });

        let lib = library_with_canonical_vd(
            "SELECT patient_id, family FROM t ORDER BY patient_id",
            vd_url,
            "t",
            vec![],
        );

        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "_format", "valueCode": "json"},
                {"name": "subjectResource", "resource": lib},
                {"name": "context", "resource": vd}
            ]
        });

        let response = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&body)
            .await;

        response.assert_status(StatusCode::OK);
        let rows: Value = response.json();
        assert_eq!(rows.as_array().map(|a| a.len()), Some(2));
        let ids: Vec<&str> = rows
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["patient_id"].as_str())
            .collect();
        assert!(ids.contains(&"p1") && ids.contains(&"p2"));
    }

    /// When a `context` entry's URL matches a `depends-on` canonical, the
    /// inline VD is used and storage is never consulted for that dependency.
    /// A dependency whose URL does NOT appear in any supplied `context` entry
    /// still falls back to storage and returns 404 when absent.
    #[tokio::test]
    async fn depends_on_not_in_inline_views_falls_back_to_storage_404() {
        let (server, _) = create_test_server().await;

        let vd_url = "http://example.org/sof/ViewDefinition/not-stored";
        let lib = library_with_canonical_vd("SELECT patient_id FROM t", vd_url, "t", vec![]);

        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "_format", "valueCode": "json"},
                {"name": "subjectResource", "resource": lib}
            ]
        });

        let response = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&body)
            .await;

        response.assert_status(StatusCode::NOT_FOUND);
    }

    // =========================================================================
    // Undeclared table check (#841/#842)
    // =========================================================================

    /// A table the subject's own SQL reads but doesn't declare as a
    /// `relatedArtifact[depends-on]` label is rejected before SQLite ever
    /// runs — `422` with one `OperationOutcome.issue` whose `diagnostics`
    /// carries the same `Line: N, Column: M` marker a SQL parse error
    /// already uses.
    #[tokio::test]
    async fn undeclared_table_returns_422_with_line_and_column() {
        let (server, backend) = create_test_server().await;
        let vd_url = seed_patient_view(&backend).await;
        let lib = library_with_canonical_vd("SELECT * FROM vv", &vd_url, "v", vec![]);
        let body = run_body_inline(lib, "json", None);
        let response = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&body)
            .await;
        response.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        let outcome: Value = response.json();
        let issues = outcome["issue"].as_array().expect("issue array");
        assert_eq!(issues.len(), 1);
        assert_eq!(
            issues[0]["diagnostics"],
            "unknown table 'vv' at Line: 1, Column: 15; declare it as a \
             relatedArtifact depends-on label or fix the name"
        );
    }

    /// Two tables the subject's SQL reads and doesn't declare produce two
    /// issues, not one — every problem is reported together, the same way
    /// the dependency-graph resolver reports multiple structural problems
    /// found at once.
    #[tokio::test]
    async fn two_undeclared_tables_return_two_issues() {
        let (server, backend) = create_test_server().await;
        let vd_url = seed_patient_view(&backend).await;
        let lib = library_with_canonical_vd(
            "SELECT * FROM aa JOIN bb ON aa.id = bb.id",
            &vd_url,
            "v",
            vec![],
        );
        let body = run_body_inline(lib, "json", None);
        let response = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&body)
            .await;
        response.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        let outcome: Value = response.json();
        let issues = outcome["issue"].as_array().expect("issue array");
        assert_eq!(issues.len(), 2);
        let diagnostics: Vec<&str> = issues
            .iter()
            .map(|i| i["diagnostics"].as_str().unwrap_or_default())
            .collect();
        assert!(diagnostics[0].contains("'aa'"), "{diagnostics:?}");
        assert!(diagnostics[1].contains("'bb'"), "{diagnostics:?}");
    }

    /// A SQL whose tables all match a declared label runs exactly as it did
    /// before this check existed — same `200`, same rows.
    #[tokio::test]
    async fn declared_tables_run_unchanged() {
        let (server, backend) = create_test_server().await;
        seed_patient(&backend, "p1", "Smith", true).await;
        let vd_url = seed_patient_view(&backend).await;
        let lib = library_with_canonical_vd("SELECT patient_id FROM t", &vd_url, "t", vec![]);
        let body = run_body_inline(lib, "json", None);
        let response = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&body)
            .await;
        response.assert_status(StatusCode::OK);
        let rows: Value = response.json();
        assert_eq!(rows.as_array().map(|a| a.len()), Some(1));
    }

    // =========================================================================
    // Per-dependency row cap (#1473)
    // =========================================================================

    async fn post_inline_json(server: &TestServer, library: Value) -> axum_test::TestResponse {
        server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&run_body_inline(library, "json", None))
            .await
    }

    /// #2902: on a backend that speaks SQL the query runs inside the primary
    /// database, over the compiled view, so no dependency is materialized and
    /// `HFS_SOF_SQLQUERY_MAX_SOURCE_ROWS_PER_VD` does not apply. Five patients
    /// over a cap of three, under a filter no pushdown could move into the
    /// view (it sits under a function): the query answers with its one row.
    /// (The cap, and the 422 that names the dependency and the setting, are
    /// covered for the embedded engine by the unit tests of `graph.rs`.)
    #[tokio::test]
    async fn dependency_larger_than_the_source_row_cap_runs_in_the_primary_database() {
        let mut config = ServerConfig::for_testing();
        config.sof_sqlquery_max_source_rows_per_vd = 3;
        let (server, backend) = create_test_server_with_config(config).await;
        for i in 0..5 {
            seed_patient(&backend, &format!("p{i}"), "Smith", true).await;
        }
        let vd_url = seed_patient_view(&backend).await;

        let lib = library_with_canonical_vd(
            "SELECT patient_id FROM t WHERE lower(patient_id) = 'p1'",
            &vd_url,
            "t",
            vec![],
        );
        let response = post_inline_json(&server, lib.clone()).await;
        response.assert_status(StatusCode::OK);
        let rows: Value = response.json();
        assert_eq!(rows, json!([{ "patient_id": "p1" }]));

        // An aggregate over every row of the view is not capped either.
        let lib = library_with_canonical_vd("SELECT count(*) AS n FROM t", &vd_url, "t", vec![]);
        let response = post_inline_json(&server, lib).await;
        response.assert_status(StatusCode::OK);
        let rows: Value = response.json();
        assert_eq!(rows, json!([{ "n": 5 }]));
    }

    /// #2574: a plain filter of the query's WHERE on a typed column of its one
    /// dependency is pushed into the view as a `where`, so the store yields
    /// only the rows the SQL can keep. Five patients over a cap of three: the
    /// same query that is a 422 under `lower(patient_id)` runs under
    /// `patient_id = 'p1'`, and a boolean, a `<>` and an `IS NOT NULL` push
    /// the same way. The SQL still runs its own WHERE over what arrives, so
    /// the rows are those of the unpushed query.
    #[tokio::test]
    async fn a_filter_the_query_can_push_into_the_view_keeps_it_under_the_cap() {
        let mut config = ServerConfig::for_testing();
        config.sof_sqlquery_max_source_rows_per_vd = 3;
        let (server, backend) = create_test_server_with_config(config).await;
        for i in 0..5 {
            seed_patient(&backend, &format!("p{i}"), "Smith", i % 2 == 0).await;
        }
        seed_patient(&backend, "p5", "O'Hara", false).await;
        let vd_url = seed_patient_view(&backend).await;

        for (sql, expected) in [
            (
                "SELECT patient_id FROM t WHERE patient_id = 'p1'",
                vec!["p1"],
            ),
            (
                "SELECT patient_id FROM t AS v WHERE v.active = false AND v.family <> 'Smith'",
                vec!["p5"],
            ),
            (
                "SELECT patient_id FROM t WHERE 'O''Hara' = family AND family IS NOT NULL",
                vec!["p5"],
            ),
            (
                "SELECT patient_id FROM t WHERE active = true AND patient_id <> 'p0' ORDER BY 1",
                vec!["p2", "p4"],
            ),
        ] {
            let lib = library_with_canonical_vd(sql, &vd_url, "t", vec![]);
            let response = post_inline_json(&server, lib).await;
            response.assert_status(StatusCode::OK);
            let rows: Value = response.json();
            let mut ids: Vec<String> = rows
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["patient_id"].as_str().unwrap().to_string())
                .collect();
            ids.sort();
            assert_eq!(ids, expected, "{sql}");
        }
    }

    /// The cap is inclusive: a dependency of exactly the cap's size runs.
    #[tokio::test]
    async fn dependency_at_the_source_row_cap_still_runs() {
        let mut config = ServerConfig::for_testing();
        config.sof_sqlquery_max_source_rows_per_vd = 5;
        let (server, backend) = create_test_server_with_config(config).await;
        for i in 0..5 {
            seed_patient(&backend, &format!("p{i}"), "Smith", true).await;
        }
        let vd_url = seed_patient_view(&backend).await;

        let lib = library_with_canonical_vd("SELECT patient_id FROM t", &vd_url, "t", vec![]);
        let response = post_inline_json(&server, lib).await;

        response.assert_status(StatusCode::OK);
        let rows: Value = response.json();
        assert_eq!(rows.as_array().map(|a| a.len()), Some(5));
    }

    /// The subject's own result is not a dependency: `HFS_SOF_SQLQUERY_MAX_ROWS`
    /// silently truncates it (SoF v2 PR #353) instead of failing the request.
    #[tokio::test]
    async fn subject_result_over_max_rows_is_silently_truncated() {
        let mut config = ServerConfig::for_testing();
        config.sof_sqlquery_max_rows = 2;
        let (server, backend) = create_test_server_with_config(config).await;
        for i in 0..5 {
            seed_patient(&backend, &format!("p{i}"), "Smith", true).await;
        }
        let vd_url = seed_patient_view(&backend).await;

        let lib = library_with_canonical_vd("SELECT patient_id FROM t", &vd_url, "t", vec![]);
        let response = post_inline_json(&server, lib).await;

        response.assert_status(StatusCode::OK);
        let rows: Value = response.json();
        assert_eq!(rows.as_array().map(|a| a.len()), Some(2));
    }

    #[tokio::test]
    async fn total_order_expanded_dependencies_materialize_without_limit() {
        use helios_rest::export::{InMemoryController, InMemorySink};
        let (_, backend) = create_test_server().await;
        let tenant = tenant();
        let tenant_id = "test-tenant";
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
            tenant_id,
            recorder.as_ref(),
        )
        .await;
    }

    async fn seed_typed_observation_view(backend: &SqliteBackend) {
        backend
            .create(
                &tenant(),
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": "o1",
                    "status": "final",
                    "code": {"text": "t"},
                    "effectiveInstant": "2024-03-05T10:20:30+02:00",
                    "valueQuantity": {"value": 1.50},
                    "component": [{"code": {"text": "c"}, "valueInteger": 5000000000i64}],
                    "valueDateTime": "2024-03-05"
                }),
                FhirVersion::R4,
            )
            .await
            .expect("seed observation");
        backend
            .create_or_update(
                &tenant(),
                "ViewDefinition",
                "obs-typed",
                json!({
                    "resourceType": "ViewDefinition",
                    "id": "obs-typed",
                    "name": "obs_typed",
                    "resource": "Observation",
                    "status": "active",
                    "select": [{"column": [
                        {"path": "id", "name": "obs_id", "type": "string"},
                        {"path": "valueQuantity.value", "name": "dec", "type": "decimal"},
                        {"path": "effectiveInstant", "name": "inst", "type": "instant"},
                        {"path": "component.first().valueInteger", "name": "big",
                         "type": "integer64"},
                        {"path": "valueDateTime", "name": "day",
                         "type": "date",
                         "tag": [{"name": "ansi/type", "value": "DATE"}]}
                    ]}]
                }),
                FhirVersion::R4,
            )
            .await
            .expect("seed view definition");
    }

    /// Typed columns of a dependency view keep their spec Parquet types
    /// through the SQL query: decimal is text, instant a UTC timestamp,
    /// integer64 is Int64 and a `DATE` tag gives Date32.
    #[tokio::test]
    async fn sqlquery_parquet_types_dependency_view_columns() {
        use arrow::array::{
            Array, Date32Array, Int64Array, StringArray, TimestampMicrosecondArray,
        };
        use arrow::datatypes::{DataType, TimeUnit};
        use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

        let (server, backend) = create_test_server().await;
        seed_typed_observation_view(&backend).await;
        let response = run_sql_as_parquet(
            &server,
            "SELECT obs_id, dec, inst, big, day FROM t",
            "ViewDefinition/obs-typed",
        )
        .await;
        assert_eq!(
            response.status_code(),
            StatusCode::OK,
            "{}",
            response.text()
        );
        let mut reader = ParquetRecordBatchReaderBuilder::try_new(response.into_bytes())
            .expect("valid parquet")
            .build()
            .unwrap();
        let batch = reader.next().expect("a batch").unwrap();
        let schema = batch.schema();
        let ty = |n: &str| schema.field_with_name(n).unwrap().data_type().clone();
        assert_eq!(ty("dec"), DataType::Utf8);
        assert_eq!(
            ty("inst"),
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into()))
        );
        assert_eq!(ty("big"), DataType::Int64);
        assert_eq!(ty("day"), DataType::Date32);

        let dec = batch
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        let inst = batch
            .column(2)
            .as_any()
            .downcast_ref::<TimestampMicrosecondArray>()
            .unwrap();
        let big = batch
            .column(3)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        let day = batch
            .column(4)
            .as_any()
            .downcast_ref::<Date32Array>()
            .unwrap();
        assert!(matches!(dec.value(0), "1.5" | "1.50"), "{}", dec.value(0));
        // 2024-03-05T10:20:30+02:00 == 08:20:30 UTC
        assert_eq!(inst.value(0), 1_709_626_830_000_000);
        assert_eq!(big.value(0), 5_000_000_000);
        // 2024-03-05 is 19787 days after the epoch
        assert_eq!(day.value(0), 19_787);
    }

    /// An invalid `ansi/type` tag in a dependency view is a client error
    /// naming the column, not a silently ignored tag (G3).
    #[tokio::test]
    async fn sqlquery_rejects_an_invalid_ansi_type_tag_in_a_dependency_view() {
        let (server, backend) = create_test_server().await;
        seed_patient(&backend, "p1", "Smith", true).await;
        for (id, tag) in [("bad-unknown", "NOT A TYPE"), ("bad-incompat", "INT")] {
            let (name, ty) = if tag == "INT" {
                ("dec_col", "decimal")
            } else {
                ("family", "string")
            };
            backend
                .create_or_update(
                    &tenant(),
                    "ViewDefinition",
                    id,
                    json!({
                        "resourceType": "ViewDefinition",
                        "id": id,
                        "name": id.replace('-', "_"),
                        "resource": "Patient",
                        "status": "active",
                        "select": [{"column": [
                            {"path": "id", "name": "patient_id", "type": "string"},
                            {"path": "name.family", "name": name, "type": ty,
                             "tag": [{"name": "ansi/type", "value": tag}]}
                        ]}]
                    }),
                    FhirVersion::R4,
                )
                .await
                .expect("seed view definition");
            let response = run_sql_as_parquet(
                &server,
                "SELECT patient_id FROM t",
                &format!("ViewDefinition/{id}"),
            )
            .await;
            assert!(
                response.status_code().is_client_error(),
                "{id}: {} {}",
                response.status_code(),
                response.text()
            );
            assert!(
                response.text().contains(name),
                "{id}: message must name the column: {}",
                response.text()
            );
        }
    }

    /// A dependency view column declared `integer` over a value beyond Int32
    /// is the caller's view/data mismatch: a 422 naming the column, not a 500.
    #[tokio::test]
    async fn sqlquery_declared_misfit_in_a_dependency_view_is_a_422_naming_the_column() {
        let (server, backend) = create_test_server().await;
        seed_typed_observation_view(&backend).await;
        backend
            .create_or_update(
                &tenant(),
                "ViewDefinition",
                "obs-misfit",
                json!({
                    "resourceType": "ViewDefinition",
                    "id": "obs-misfit",
                    "name": "obs_misfit",
                    "resource": "Observation",
                    "status": "active",
                    "select": [{"column": [
                        {"path": "id", "name": "obs_id", "type": "string"},
                        {"path": "component.first().valueInteger", "name": "too_big",
                         "type": "integer"}
                    ]}]
                }),
                FhirVersion::R4,
            )
            .await
            .expect("seed view definition");
        let response = run_sql_as_parquet(
            &server,
            "SELECT obs_id, too_big FROM t",
            "ViewDefinition/obs-misfit",
        )
        .await;
        assert_eq!(
            response.status_code(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{}",
            response.text()
        );
        assert!(response.text().contains("too_big"), "{}", response.text());
    }

    /// Wraps a real `SofRunner` and records every `NativeSqlQuery::max_rows`
    /// passed to `run_sql_query`, proving caller `_limit` is pushed into the
    /// engine as `min(_limit, sof_sqlquery_max_rows)`.
    struct RecordingMaxRowsRunner {
        inner: Arc<dyn helios_persistence::core::sof_runner::SofRunner>,
        seen_max_rows: std::sync::Mutex<Vec<usize>>,
    }

    #[async_trait::async_trait]
    impl helios_persistence::core::sof_runner::SofRunner for RecordingMaxRowsRunner {
        async fn run_view(
            &self,
            tenant: &TenantContext,
            view_definition: Value,
            filters: helios_persistence::core::sof_runner::ViewFilters,
        ) -> Result<
            helios_persistence::core::sof_runner::RowStream,
            helios_persistence::core::sof_runner::SofError,
        > {
            self.inner.run_view(tenant, view_definition, filters).await
        }

        fn runner_name(&self) -> &'static str {
            self.inner.runner_name()
        }

        fn native_sql_dialect(&self) -> Option<helios_sof::NativeDialect> {
            self.inner.native_sql_dialect()
        }

        async fn run_sql_query(
            &self,
            tenant: &TenantContext,
            query: helios_persistence::core::sof_runner::NativeSqlQuery,
        ) -> Result<helios_sof::QueryResult, helios_sof::sqlquery::SqlQueryError> {
            self.seen_max_rows.lock().unwrap().push(query.max_rows);
            self.inner.run_sql_query(tenant, query).await
        }
    }

    /// `_limit` reaches the native runner as `min(_limit, sof_sqlquery_max_rows)`
    /// for values below the cap, `0`, above the cap, omitted, and body-over-URL.
    #[tokio::test]
    async fn limit_reaches_native_runner_with_min_of_limit_and_server_cap() {
        let backend = SqliteBackend::with_config(":memory:", Default::default())
            .expect("failed to create SQLite backend");
        backend.init_schema().expect("failed to init schema");
        let backend = Arc::new(backend);
        for i in 1..=5 {
            seed_patient(&backend, &format!("p{i}"), &format!("Family{i}"), true).await;
        }
        let vd_url = seed_patient_view(&backend).await;

        let recorder = Arc::new(RecordingMaxRowsRunner {
            inner: backend.sof_runner().expect("SQLite SOF runner"),
            seen_max_rows: std::sync::Mutex::new(Vec::new()),
        });
        let runner: Arc<dyn helios_persistence::core::sof_runner::SofRunner> = recorder.clone();
        let mut config = ServerConfig::for_testing();
        config.sof_sqlquery_max_rows = 3;
        let state =
            helios_rest::AppState::new(Arc::clone(&backend), config).with_sof_runner(runner);
        let server =
            TestServer::new(helios_rest::routing::fhir_routes::create_routes(state)).unwrap();

        let lib = library_with_canonical_vd(
            "SELECT patient_id, family FROM t ORDER BY patient_id",
            &vd_url,
            "t",
            vec![],
        );

        // 1. Below cap (_limit=2, cap=3) -> runner gets 2, response has 2 rows.
        let resp = post_library_run(
            &server,
            "/$sql-run",
            lib.clone(),
            vec![json!({"name": "_limit", "valueInteger": 2})],
        )
        .await;
        resp.assert_status(StatusCode::OK);
        let rows: Vec<Value> = resp.json();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["patient_id"], "p1");
        assert_eq!(rows[1]["patient_id"], "p2");

        // 2. Zero (_limit=0, cap=3) -> runner gets 0, response is 200 with 0 rows.
        let resp = post_library_run(
            &server,
            "/$sql-run",
            lib.clone(),
            vec![json!({"name": "_limit", "valueInteger": 0})],
        )
        .await;
        resp.assert_status(StatusCode::OK);
        let rows: Vec<Value> = resp.json();
        assert!(rows.is_empty());

        // 3. Above cap (_limit=100001, cap=3) -> runner gets 3, response is 200 with 3 rows.
        let resp = post_library_run(
            &server,
            "/$sql-run",
            lib.clone(),
            vec![json!({"name": "_limit", "valueInteger": 100_001})],
        )
        .await;
        resp.assert_status(StatusCode::OK);
        let rows: Vec<Value> = resp.json();
        assert_eq!(rows.len(), 3);

        // 4. Omitted _limit -> runner gets server cap (3).
        let resp = post_library_run(&server, "/$sql-run", lib.clone(), vec![]).await;
        resp.assert_status(StatusCode::OK);
        let rows: Vec<Value> = resp.json();
        assert_eq!(rows.len(), 3);

        // 5. Body _limit wins over URL _limit (body=2, url=1 -> 2; body=0, url=2 -> 0).
        let resp = post_library_run(
            &server,
            "/$sql-run?_limit=1",
            lib.clone(),
            vec![json!({"name": "_limit", "valueInteger": 2})],
        )
        .await;
        resp.assert_status(StatusCode::OK);
        assert_eq!(resp.json::<Vec<Value>>().len(), 2);

        let resp = post_library_run(
            &server,
            "/$sql-run?_limit=2",
            lib.clone(),
            vec![json!({"name": "_limit", "valueInteger": 0})],
        )
        .await;
        resp.assert_status(StatusCode::OK);
        assert!(resp.json::<Vec<Value>>().is_empty());

        // 6. URL _limit without body _limit (url=1 -> 1; url=100001 -> 3).
        let resp = post_library_run(&server, "/$sql-run?_limit=1", lib.clone(), vec![]).await;
        resp.assert_status(StatusCode::OK);
        assert_eq!(resp.json::<Vec<Value>>().len(), 1);

        let resp = post_library_run(&server, "/$sql-run?_limit=100001", lib, vec![]).await;
        resp.assert_status(StatusCode::OK);
        assert_eq!(resp.json::<Vec<Value>>().len(), 3);

        assert_eq!(
            *recorder.seen_max_rows.lock().unwrap(),
            vec![2, 0, 3, 3, 2, 0, 1, 3]
        );
    }

    /// `_limit=0` returns 200 with zero rows and preserves columns across formats.
    #[tokio::test]
    async fn limit_zero_preserves_columns_across_formats() {
        let (server, backend) = create_test_server().await;
        seed_patient(&backend, "p1", "Smith", true).await;
        seed_patient(&backend, "p2", "Jones", false).await;
        let vd_url = seed_patient_view(&backend).await;
        let lib = library_with_canonical_vd(
            "SELECT patient_id, family FROM t ORDER BY patient_id",
            &vd_url,
            "t",
            vec![],
        );

        // CSV with header still emits the header row with the query's columns.
        let csv_body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "_format", "valueCode": "csv"},
                {"name": "subjectResource", "resource": lib},
                {"name": "_limit", "valueInteger": 0}
            ]
        });
        let csv_resp = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&csv_body)
            .await;
        csv_resp.assert_status(StatusCode::OK);
        let csv_text = csv_resp.text();
        let csv_lines: Vec<&str> = csv_text.lines().collect();
        assert_eq!(csv_lines, vec!["patient_id,family"]);

        // FHIR format returns an empty Parameters resource.
        let fhir_body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "_format", "valueCode": "fhir"},
                {"name": "subjectResource", "resource": lib},
                {"name": "_limit", "valueInteger": 0}
            ]
        });
        let fhir_resp = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&fhir_body)
            .await;
        fhir_resp.assert_status(StatusCode::OK);
        assert_eq!(
            fhir_resp.json::<Value>(),
            json!({"resourceType": "Parameters"})
        );

        // Parquet returns a valid 0-row Parquet file preserving both declared
        // ViewDefinition column types and undeclared computed column types.
        let parquet_lib = library_with_canonical_vd(
            "SELECT patient_id, active, COUNT(*) AS n FROM t GROUP BY patient_id, active ORDER BY patient_id",
            &vd_url,
            "t",
            vec![],
        );
        let parquet_body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "_format", "valueCode": "parquet"},
                {"name": "subjectResource", "resource": parquet_lib},
                {"name": "_limit", "valueInteger": 0}
            ]
        });
        let parquet_resp = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/fhir+json"),
            )
            .json(&parquet_body)
            .await;
        parquet_resp.assert_status(StatusCode::OK);
        use arrow::array::RecordBatchReader as _;
        use arrow::datatypes::DataType;
        let bytes = bytes::Bytes::from(parquet_resp.as_bytes().to_vec());
        let reader = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(bytes)
            .expect("valid parquet")
            .build()
            .expect("parquet reader");
        let schema = reader.schema();
        let fields: Vec<(&str, &DataType)> = schema
            .fields()
            .iter()
            .map(|f| (f.name().as_str(), f.data_type()))
            .collect();
        assert_eq!(
            fields,
            vec![
                ("patient_id", &DataType::Utf8),
                ("active", &DataType::Boolean),
                ("n", &DataType::Utf8),
            ]
        );
        let total_rows: usize = reader.map(|b| b.expect("batch").num_rows()).sum();
        assert_eq!(total_rows, 0);
    }

    /// Storing a non-string JSON value at `Coding.code` (`123`, `1.00`, `1e2`,
    /// `true`, `[1]`, `{}`) must keep SQLite single-table `$sql-run` results
    /// identical to an unprefiltered scan (`CAST(c AS TEXT)`), without
    /// altering write responses or `$reindex` status.
    #[tokio::test]
    async fn sqlite_sql_run_single_table_non_string_codes() {
        use helios_persistence::backends::sqlite::SqliteBackendConfig;
        use std::path::PathBuf;

        let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data");
        // Note: REST write paths strip empty JSON objects `{}` (#2554), so
        // `obj_empty` is written via the storage API while `obj_nonempty` and
        // the other shapes go through HTTP PUT.
        let cases: &[(&str, &str, &str, bool)] = &[
            ("int_123", "123", "123", false),
            ("dec_1_00", "1.00", "1.0", false),
            ("exp_1e2", "1e2", "100.0", false),
            ("bool_true", "true", "1", false),
            ("arr_1", "[1]", "[1]", false),
            ("obj_nonempty", r#"{"k":1}"#, r#"{"k":1}"#, false),
            ("obj_empty", "{}", "{}", true),
        ];

        let mut failures = Vec::new();
        for &(case_name, raw_json_code, expected_text, via_storage) in cases {
            let tmp = tempfile::tempdir().expect("tempdir");
            let db_path = tmp.path().join(format!("sqlite-{case_name}.db"));
            let mut cfg = SqliteBackendConfig::default();
            cfg.data_dir = Some(data_dir.clone());
            let backend = SqliteBackend::with_config(db_path.to_str().unwrap(), cfg)
                .expect("create SQLite backend");
            backend.init_schema().expect("init schema");
            let backend = Arc::new(backend);
            let runner = backend
                .sof_runner()
                .expect("SqliteBackend must provide an in-DB SOF runner");
            let reindex = Arc::new(helios_persistence::search::ReindexOperation::new(
                Arc::clone(&backend),
                backend.tenant_registries().clone(),
            ));
            let state =
                helios_rest::AppState::new(Arc::clone(&backend), ServerConfig::for_testing())
                    .with_sof_runner(runner)
                    .with_reindex(reindex);
            let server = TestServer::new(helios_rest::routing::fhir_routes::create_routes(state))
                .expect("test server");

            let tenant_id = format!("sqlite-nonstring-{case_name}");
            let obs_url = format!("http://example.org/sof/vd/sqlite-obs-{case_name}");
            let vd = json!({
                "resourceType": "ViewDefinition",
                "id": format!("obs-{case_name}"),
                "url": obs_url,
                "name": format!("obs_{case_name}"),
                "status": "active",
                "resource": "Observation",
                "select": [{
                    "column": [
                        {"name": "id", "path": "id", "type": "id"},
                        {"name": "code", "path": "code.coding.first().code", "type": "code"}
                    ]
                }]
            });
            let tenant =
                TenantContext::new(TenantId::new(&tenant_id), TenantPermissions::full_access());
            backend
                .create(&tenant, "ViewDefinition", vd, FhirVersion::R4)
                .await
                .expect("seed vd");

            let raw_body = format!(
                r#"{{"resourceType":"Observation","id":"o-bad","status":"final","code":{{"coding":[{{"system":"http://loinc.org","code":{raw_json_code}}}]}}}}"#
            );
            if via_storage {
                let parsed: Value = serde_json::from_str(&raw_body).expect("parse raw obs");
                backend
                    .create(&tenant, "Observation", parsed, FhirVersion::R4)
                    .await
                    .expect("create malformed obs via storage");
            } else {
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
                    "code": {"coding": [{"system": "http://loinc.org", "code": expected_text}]}
                }))
                .await;
            put_str.assert_status(StatusCode::CREATED);

            let sql = format!("SELECT id FROM obs WHERE code = '{expected_text}' ORDER BY id");
            let lib = library_with_canonical_vd(&sql, &obs_url, "obs", vec![]);
            let run = || {
                server
                    .post("/$sql-run")
                    .add_header(X_TENANT_ID, HeaderValue::from_str(&tenant_id).unwrap())
                    .add_header(
                        CONTENT_TYPE,
                        HeaderValue::from_static("application/fhir+json"),
                    )
                    .json(&json!({
                        "resourceType": "Parameters",
                        "parameter": [
                            {"name": "_format", "valueCode": "json"},
                            {"name": "subjectResource", "resource": lib.clone()},
                        ]
                    }))
            };

            let resp = run().await;
            resp.assert_status(StatusCode::OK);
            let ids: Vec<String> = resp
                .json::<Vec<Value>>()
                .into_iter()
                .map(|r| r["id"].as_str().expect("id").to_string())
                .collect();
            let expected_ids = vec!["o-bad".to_string(), "o-str".to_string()];
            if ids != expected_ids {
                failures.push(format!(
                    "SQLite single-table {case_name} (raw {raw_json_code}): got {ids:?}, expected {expected_ids:?}"
                ));
            }

            // Verify `$reindex` completes cleanly with errorCount=0 and preserves
            // fallback while o-bad stays malformed.
            if case_name == "int_123" {
                fn find_param<'a>(body: &'a Value, name: &str) -> Option<&'a Value> {
                    body.get("parameter")?
                        .as_array()?
                        .iter()
                        .find(|p| p.get("name").and_then(Value::as_str) == Some(name))
                }
                let kickoff = server
                    .post("/Observation/$reindex")
                    .add_header(X_TENANT_ID, HeaderValue::from_str(&tenant_id).unwrap())
                    .await;
                kickoff.assert_status(StatusCode::ACCEPTED);
                let kickoff_body: Value = kickoff.json();
                let job_id = find_param(&kickoff_body, "jobId")
                    .and_then(|p| p.get("valueString"))
                    .and_then(Value::as_str)
                    .expect("jobId")
                    .to_string();
                let mut final_body = Value::Null;
                for _ in 0..200 {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    let st = server
                        .get(&format!("/$reindex-status/{job_id}"))
                        .add_header(X_TENANT_ID, HeaderValue::from_str(&tenant_id).unwrap())
                        .await;
                    if st.status_code() != StatusCode::OK {
                        continue;
                    }
                    let body: Value = st.json();
                    let state = find_param(&body, "status")
                        .and_then(|p| p.get("valueCode"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if matches!(state, "completed" | "failed" | "cancelled") {
                        final_body = body;
                        break;
                    }
                }
                assert_eq!(
                    find_param(&final_body, "status")
                        .and_then(|p| p.get("valueCode"))
                        .and_then(Value::as_str),
                    Some("completed"),
                    "SQLite reindex did not complete cleanly: {final_body}"
                );
                let error_count = find_param(&final_body, "errorCount")
                    .and_then(|p| p.get("valueInteger"))
                    .and_then(Value::as_i64);
                assert_eq!(
                    error_count,
                    Some(0),
                    "SQLite reindex must have 0 failures: {final_body}"
                );

                let resp2 = run().await;
                resp2.assert_status(StatusCode::OK);
                let ids2: Vec<String> = resp2
                    .json::<Vec<Value>>()
                    .into_iter()
                    .map(|r| r["id"].as_str().expect("id").to_string())
                    .collect();
                if ids2 != expected_ids {
                    failures.push(format!(
                        "SQLite post-reindex {case_name}: got {ids2:?}, expected {expected_ids:?}"
                    ));
                }
            }
        }
        assert!(
            failures.is_empty(),
            "SQLite non-string code failures:\n{}",
            failures.join("\n")
        );
    }
}
