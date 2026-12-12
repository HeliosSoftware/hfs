//! Integration tests for `$sql-run` peek-by-slice (`Prefer: peek`,
//! `Preference-Applied`, `X-HFS-Peek`, buffered formatting across all `_format`
//! values, `$sql-export` rejection, CORS, `/metadata`, and audit details).

mod sof_peek_tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use async_trait::async_trait;
    use axum::http::{HeaderName, HeaderValue, StatusCode};
    use axum_test::TestServer;
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as B64;
    use helios_audit::{AuditConfig, AuditMiddlewareState, AuditSink, ExclusionFilter};
    use helios_auth::{AuthConfig, AuthError, AuthProvider, Principal, ScopeSet};
    use helios_fhir::FhirVersion;
    use helios_fhir::r4::AuditEvent;
    use helios_persistence::backends::sqlite::SqliteBackend;
    use helios_persistence::core::ResourceStorage;
    use helios_persistence::core::sof_runner::{
        PageBound, RowStream, SofError, SofRunner, ViewFilters,
    };
    use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
    use helios_rest::handlers::sof::peek::SOF_PEEK_EXTENSION_URL;
    use helios_rest::{AuthMiddlewareState, ServerConfig};
    use serde_json::{Value, json};

    const X_TENANT_ID: HeaderName = HeaderName::from_static("x-tenant-id");
    const PREFER: HeaderName = HeaderName::from_static("prefer");
    const ACCEPT: HeaderName = HeaderName::from_static("accept");
    const ORIGIN: HeaderName = HeaderName::from_static("origin");
    const AUTHORIZATION: HeaderName = HeaderName::from_static("authorization");
    const LIB_TYPE_SYSTEM: &str = "https://sql-on-fhir.org/ig/CodeSystem/LibraryTypesCodes";

    fn test_tenant() -> TenantContext {
        TenantContext::new(
            TenantId::new("test-tenant"),
            TenantPermissions::full_access(),
        )
    }

    /// Parses an RFC 8941 dictionary header like `complete=?0, stop=rows, ...`
    /// into a map of key -> raw value string.
    fn parse_rfc8941_dict(raw: &str) -> HashMap<String, String> {
        raw.split(',')
            .filter_map(|part| {
                let (k, v) = part.trim().split_once('=')?;
                Some((k.trim().to_string(), v.trim().to_string()))
            })
            .collect()
    }

    async fn create_server_with(
        configure: impl FnOnce(&mut ServerConfig),
    ) -> (TestServer, Arc<SqliteBackend>) {
        let data_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data");
        let backend = SqliteBackend::with_config(
            ":memory:",
            helios_persistence::backends::sqlite::SqliteBackendConfig {
                data_dir: Some(data_dir),
                ..Default::default()
            },
        )
        .expect("failed to create SQLite backend");
        backend.init_schema().expect("failed to init schema");
        let backend = Arc::new(backend);
        let runner = backend
            .sof_runner()
            .expect("SqliteBackend must provide a SOF runner");
        let mut config = ServerConfig::for_testing();
        config.request_timeout = 30;
        configure(&mut config);
        let state =
            helios_rest::AppState::new(Arc::clone(&backend), config).with_sof_runner(runner);
        let app = helios_rest::routing::fhir_routes::create_routes(state);
        let server = TestServer::new(app).expect("create test server");
        (server, backend)
    }

    async fn create_full_app_server_with(
        seed_count: usize,
        configure: impl FnOnce(&mut ServerConfig),
    ) -> TestServer {
        let backend = SqliteBackend::with_config(":memory:", Default::default())
            .expect("failed to create SQLite backend");
        backend.init_schema().expect("failed to init schema");
        seed_patients(&backend, seed_count).await;
        let mut config = ServerConfig::for_testing();
        config.request_timeout = 30;
        configure(&mut config);
        let app = helios_rest::create_app_with_config(backend, config);
        TestServer::new(app).expect("create full app test server")
    }

    async fn seed_patients(backend: &SqliteBackend, count: usize) {
        let tenant = test_tenant();
        for i in 0..count {
            let id = format!("p-{i:04}");
            let patient = json!({
                "resourceType": "Patient",
                "id": id,
                "gender": if i % 2 == 0 { "female" } else { "male" },
                "active": true,
                "name": [{"family": format!("Family-{i:04}")}]
            });
            backend
                .create(&tenant, "Patient", patient, FhirVersion::R4)
                .await
                .expect("seed patient");
        }
    }

    fn patient_view() -> Value {
        json!({
            "resourceType": "ViewDefinition",
            "name": "patient_peek",
            "resource": "Patient",
            "status": "active",
            "select": [{
                "column": [
                    {"name": "patient_id", "path": "id", "type": "id"},
                    {"name": "family", "path": "name.family", "type": "string"}
                ]
            }]
        })
    }

    fn zero_match_patient_view() -> Value {
        json!({
            "resourceType": "ViewDefinition",
            "name": "patient_zero_match",
            "resource": "Patient",
            "status": "active",
            "where": [{"path": "gender = 'never-matches'"}],
            "select": [{
                "column": [
                    {"name": "patient_id", "path": "id", "type": "id"},
                    {"name": "family", "path": "name.family", "type": "string"}
                ]
            }]
        })
    }

    // =========================================================================
    // 1. Receipt stop reasons & exact boundaries
    // =========================================================================

    #[tokio::test]
    async fn stop_end_and_exact_s_boundary_are_complete() {
        let (server, backend) = create_server_with(|c| {
            c.sof_peek_max_resources = 5;
            c.sof_peek_first_page_size = Some(2);
        })
        .await;
        seed_patients(&backend, 5).await;

        let resp = server
            .post("/$sql-run?_format=json&_limit=100")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .json(&patient_view())
            .await;

        resp.assert_status(StatusCode::OK);
        assert_eq!(
            resp.header("preference-applied").to_str().unwrap(),
            "peek=prefix, wait=5"
        );
        assert_eq!(resp.header("cache-control").to_str().unwrap(), "no-store");
        assert!(
            resp.header("vary")
                .to_str()
                .unwrap()
                .to_ascii_lowercase()
                .contains("prefer")
        );

        let dict = parse_rfc8941_dict(resp.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(dict.get("complete").map(String::as_str), Some("?1"));
        assert_eq!(dict.get("stop").map(String::as_str), Some("end"));
        assert_eq!(dict.get("basis").map(String::as_str), Some("all"));
        assert_eq!(dict.get("fidelity").map(String::as_str), Some("exact"));
        assert_eq!(dict.get("rows").map(String::as_str), Some("5"));
        assert_eq!(dict.get("resources").map(String::as_str), Some("5"));
        assert!(dict.contains_key("elapsed-ms"));
        assert!(!dict.contains_key("patients"));
        assert!(!dict.contains_key("joins"));

        let body: Vec<Value> = serde_json::from_str(&resp.text()).unwrap();
        assert_eq!(body.len(), 5);
    }

    #[tokio::test]
    async fn stop_rows_on_prefix_vs_final_page() {
        // Non-final page cut -> basis=prefix, fidelity=subset, complete=?0.
        let (server, backend) = create_server_with(|c| {
            c.sof_peek_first_page_size = Some(3);
        })
        .await;
        seed_patients(&backend, 10).await;

        let resp = server
            .post("/$sql-run?_format=json&_limit=2")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek=prefix, wait=4"))
            .json(&patient_view())
            .await;

        resp.assert_status(StatusCode::OK);
        assert_eq!(
            resp.header("preference-applied").to_str().unwrap(),
            "peek=prefix, wait=4"
        );
        let dict = parse_rfc8941_dict(resp.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(dict.get("complete").map(String::as_str), Some("?0"));
        assert_eq!(dict.get("stop").map(String::as_str), Some("rows"));
        assert_eq!(dict.get("basis").map(String::as_str), Some("prefix"));
        assert_eq!(dict.get("fidelity").map(String::as_str), Some("subset"));
        assert_eq!(dict.get("rows").map(String::as_str), Some("2"));
        assert_eq!(dict.get("resources").map(String::as_str), Some("3"));

        // Final page cut (all 10 fit in first page of 256, _limit=4 cuts rows) ->
        // basis=all, fidelity=exact, complete=?0.
        let (server2, backend2) = create_server_with(|_| {}).await;
        seed_patients(&backend2, 10).await;

        let resp2 = server2
            .post("/$sql-run?_format=json&_limit=4")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .json(&patient_view())
            .await;

        resp2.assert_status(StatusCode::OK);
        let dict2 = parse_rfc8941_dict(resp2.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(dict2.get("complete").map(String::as_str), Some("?0"));
        assert_eq!(dict2.get("stop").map(String::as_str), Some("rows"));
        assert_eq!(dict2.get("basis").map(String::as_str), Some("all"));
        assert_eq!(dict2.get("fidelity").map(String::as_str), Some("exact"));
        assert_eq!(dict2.get("rows").map(String::as_str), Some("4"));
        assert_eq!(dict2.get("resources").map(String::as_str), Some("10"));
    }

    #[tokio::test]
    async fn zero_match_filter_reports_scan_past_s_and_end_under_s() {
        let (server, backend) = create_server_with(|c| {
            c.sof_peek_max_resources = 5;
            c.sof_peek_first_page_size = Some(2);
        })
        .await;
        seed_patients(&backend, 8).await;

        let resp = server
            .post("/$sql-run?_format=json")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .json(&zero_match_patient_view())
            .await;

        resp.assert_status(StatusCode::OK);
        let dict = parse_rfc8941_dict(resp.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(dict.get("complete").map(String::as_str), Some("?0"));
        assert_eq!(dict.get("stop").map(String::as_str), Some("scan"));
        assert_eq!(dict.get("basis").map(String::as_str), Some("prefix"));
        assert_eq!(dict.get("fidelity").map(String::as_str), Some("subset"));
        assert_eq!(dict.get("rows").map(String::as_str), Some("0"));
        assert_eq!(dict.get("resources").map(String::as_str), Some("5"));

        // Under S: honest answer is stop=end, complete=?1, rows=0.
        let (server_small, backend_small) = create_server_with(|c| {
            c.sof_peek_max_resources = 10;
        })
        .await;
        seed_patients(&backend_small, 4).await;

        let resp_small = server_small
            .post("/$sql-run?_format=json")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .json(&zero_match_patient_view())
            .await;

        resp_small.assert_status(StatusCode::OK);
        let dict_small = parse_rfc8941_dict(resp_small.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(dict_small.get("complete").map(String::as_str), Some("?1"));
        assert_eq!(dict_small.get("stop").map(String::as_str), Some("end"));
        assert_eq!(dict_small.get("basis").map(String::as_str), Some("all"));
        assert_eq!(
            dict_small.get("fidelity").map(String::as_str),
            Some("exact")
        );
        assert_eq!(dict_small.get("rows").map(String::as_str), Some("0"));
        assert_eq!(dict_small.get("resources").map(String::as_str), Some("4"));
    }

    // =========================================================================
    // 2. Timeout (G2): 200 stop=time never 408/504, partial rows survive,
    //    timeout on last page stays basis=prefix
    // =========================================================================

    struct SlowPeekRunner {
        /// Whether the page bound reports `has_more` on the slow page.
        last_page: bool,
        /// Rows emitted before stalling on page 1.
        rows_before_stall: usize,
        /// Sleep duration exceeding the peek wait.
        stall: Duration,
    }

    #[async_trait]
    impl SofRunner for SlowPeekRunner {
        fn runner_name(&self) -> &'static str {
            "slow-peek-test"
        }

        fn supports_slices(&self) -> bool {
            true
        }

        fn with_statement_timeout(&self, _budget: Duration) -> Option<Arc<dyn SofRunner>> {
            Some(Arc::new(SlowPeekRunner {
                last_page: self.last_page,
                rows_before_stall: self.rows_before_stall,
                stall: self.stall,
            }))
        }

        async fn peek_page_bound(
            &self,
            _tenant: &TenantContext,
            _resource_type: &str,
            after: &str,
            _max: usize,
        ) -> Result<PageBound, SofError> {
            if after.is_empty() {
                Ok(PageBound {
                    count: 2,
                    through: Some("p-0002".to_string()),
                    has_more: !self.last_page,
                })
            } else {
                Ok(PageBound {
                    count: 2,
                    through: Some("p-0004".to_string()),
                    has_more: false,
                })
            }
        }

        async fn run_view(
            &self,
            _tenant: &TenantContext,
            _view_definition: Value,
            filters: ViewFilters,
        ) -> Result<RowStream, SofError> {
            if matches!(
                &filters.slice,
                Some(helios_persistence::core::sof_runner::ViewSlice::Range { after, through })
                    if after == through
            ) {
                return Ok(Box::pin(futures::stream::empty()));
            }
            let rows_before_stall = self.rows_before_stall;
            let stall = self.stall;
            let (tx, rx) = tokio::sync::mpsc::channel(8);
            tokio::spawn(async move {
                for i in 0..rows_before_stall {
                    let _ = tx
                        .send(Ok(json!({
                            "patient_id": format!("p-{i:04}"),
                            "family": format!("F-{i:04}")
                        })))
                        .await;
                }
                tokio::time::sleep(stall).await;
                let _ = tx
                    .send(Err(SofError::Timeout("budget elapsed".into())))
                    .await;
            });
            Ok(Box::pin(futures::stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|item| (item, rx))
            })))
        }
    }

    #[tokio::test]
    async fn timeout_returns_200_within_budget_keeps_partial_rows_and_never_408() {
        for last_page in [false, true] {
            let backend = SqliteBackend::with_config(":memory:", Default::default()).unwrap();
            backend.init_schema().unwrap();
            let backend = Arc::new(backend);
            let mut config = ServerConfig::for_testing();
            // Full router with TimeoutLayer at 2 s + Prefer: wait=1 -> must
            // finish around 0.75 s (1 s - 250 ms reserve), never 408.
            config.request_timeout = 2;
            let state = helios_rest::AppState::new(Arc::clone(&backend), config.clone())
                .with_sof_runner(Arc::new(SlowPeekRunner {
                    last_page,
                    rows_before_stall: 2,
                    stall: Duration::from_secs(5),
                }));
            let app = helios_rest::routing::fhir_routes::create_routes(state).layer(
                tower_http::timeout::TimeoutLayer::with_status_code(
                    StatusCode::REQUEST_TIMEOUT,
                    Duration::from_secs(config.request_timeout),
                ),
            );
            let server = TestServer::new(app).unwrap();

            let start = Instant::now();
            let resp = server
                .post("/$sql-run?_format=json&_limit=100")
                .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
                .add_header(PREFER, HeaderValue::from_static("peek, wait=1"))
                .json(&patient_view())
                .await;
            let elapsed = start.elapsed();

            resp.assert_status(StatusCode::OK);
            assert!(
                elapsed <= Duration::from_millis(1500),
                "last_page={last_page}: peek took {elapsed:?}, expected <= wait + 0.5 s"
            );
            let dict = parse_rfc8941_dict(resp.header("x-hfs-peek").to_str().unwrap());
            assert_eq!(dict.get("stop").map(String::as_str), Some("time"));
            assert_eq!(dict.get("basis").map(String::as_str), Some("prefix"));
            assert_eq!(dict.get("fidelity").map(String::as_str), Some("subset"));
            assert_eq!(dict.get("complete").map(String::as_str), Some("?0"));
            assert_eq!(dict.get("rows").map(String::as_str), Some("2"));

            let rows: Vec<Value> = serde_json::from_str(&resp.text()).unwrap();
            assert_eq!(rows.len(), 2, "rows received before timeout must survive");
        }
    }

    // =========================================================================
    // 3. Header parse matrix, clamping, strict 422, disabled, short timeout
    // =========================================================================

    #[tokio::test]
    async fn header_matrix_validation_clamping_and_strict() {
        let (server, backend) = create_server_with(|c| {
            c.sof_peek_max_wait_secs = 12;
            c.sof_peek_max_patients = 50;
            c.request_timeout = 30;
        })
        .await;
        seed_patients(&backend, 3).await;

        // Multiple Prefer lines, case-insensitive, first wins, wait clamped to max_wait_secs.
        let resp = server
            .post("/$sql-run?_format=json")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("PEEK=COHORT; patients=25"))
            .add_header(PREFER, HeaderValue::from_static("wait=999, peek=prefix"))
            .json(&patient_view())
            .await;
        resp.assert_status(StatusCode::OK);
        assert_eq!(
            resp.header("preference-applied").to_str().unwrap(),
            "peek=prefix, wait=12"
        );

        // peek=cohort + handling=strict -> 422 in H3.
        let strict = server
            .post("/$sql-run?_format=json")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                PREFER,
                HeaderValue::from_static("peek=cohort, handling=strict"),
            )
            .json(&patient_view())
            .await;
        strict.assert_status(StatusCode::UNPROCESSABLE_ENTITY);

        // Malformed Prefer / out-of-range _limit -> 400.
        for (prefer, query) in [
            ("peek=bogus", "/$sql-run?_format=json"),
            ("peek, wait=0", "/$sql-run?_format=json"),
            ("peek, wait=abc", "/$sql-run?_format=json"),
            ("peek; patients=0", "/$sql-run?_format=json"),
            ("peek; patients=51", "/$sql-run?_format=json"),
            ("peek", "/$sql-run?_format=json&_limit=0"),
            ("peek", "/$sql-run?_format=json&_limit=1001"),
        ] {
            let bad = server
                .post(query)
                .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
                .add_header(PREFER, HeaderValue::from_str(prefer).unwrap())
                .json(&patient_view())
                .await;
            bad.assert_status(StatusCode::BAD_REQUEST);
            // A refused peek is as uncacheable as one that ran, and varies
            // on `Prefer` like every other response of the operation.
            assert_eq!(
                bad.header("cache-control").to_str().unwrap(),
                "no-store",
                "{prefer} {query}"
            );
            assert!(
                bad.header("vary")
                    .to_str()
                    .unwrap()
                    .to_ascii_lowercase()
                    .contains("prefer"),
                "{prefer} {query}"
            );
        }
        assert_eq!(strict.header("cache-control").to_str().unwrap(), "no-store");
        assert!(
            strict
                .header("vary")
                .to_str()
                .unwrap()
                .to_ascii_lowercase()
                .contains("prefer")
        );

        // An error without `Prefer: peek` varies on `Prefer` too, and keeps
        // the cache policy of an ordinary run.
        let plain_error = server
            .post("/$sql-run?_format=no-such-format")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .json(&patient_view())
            .await;
        plain_error.assert_status(StatusCode::BAD_REQUEST);
        assert!(
            plain_error
                .header("vary")
                .to_str()
                .unwrap()
                .to_ascii_lowercase()
                .contains("prefer")
        );
        assert_ne!(
            plain_error
                .maybe_header("cache-control")
                .map(|v| v.to_str().unwrap().to_string()),
            Some("no-store".to_string())
        );

        // `wait=0` without `peek` is ignored -> 200 non-peek.
        let no_peek = server
            .post("/$sql-run?_format=json")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("wait=0"))
            .json(&patient_view())
            .await;
        no_peek.assert_status(StatusCode::OK);
        assert!(no_peek.maybe_header("preference-applied").is_none());
        assert!(no_peek.maybe_header("x-hfs-peek").is_none());
        // Vary: Prefer is still present while peek is enabled.
        assert!(
            no_peek
                .header("vary")
                .to_str()
                .unwrap()
                .to_ascii_lowercase()
                .contains("prefer")
        );
    }

    #[tokio::test]
    async fn disabled_and_short_request_timeout_ignore_peek() {
        let (disabled_server, backend) = create_server_with(|c| {
            c.sof_peek_enabled = false;
        })
        .await;
        seed_patients(&backend, 3).await;

        let resp = disabled_server
            .post("/$sql-run?_format=json")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek=bogus, wait=0"))
            .json(&patient_view())
            .await;
        resp.assert_status(StatusCode::OK);
        assert!(resp.maybe_header("preference-applied").is_none());
        assert!(resp.maybe_header("x-hfs-peek").is_none());
        assert!(resp.maybe_header("vary").is_none());

        let (short_server, backend2) = create_server_with(|c| {
            c.request_timeout = 1;
        })
        .await;
        seed_patients(&backend2, 3).await;

        let resp2 = short_server
            .post("/$sql-run?_format=json")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .json(&patient_view())
            .await;
        resp2.assert_status(StatusCode::OK);
        assert!(resp2.maybe_header("preference-applied").is_none());
        assert!(resp2.maybe_header("x-hfs-peek").is_none());
    }

    // =========================================================================
    // 4. Every _format (non-empty + empty schema preservation), fhir SUBSETTED,
    //    Binary envelope, GET and POST
    // =========================================================================

    #[tokio::test]
    async fn all_formats_empty_and_non_empty_with_fhir_subsetted_and_envelope() {
        let (server, backend) = create_server_with(|c| {
            c.sof_peek_max_resources = 2;
            c.sof_peek_first_page_size = Some(2);
        })
        .await;
        seed_patients(&backend, 5).await;

        // Non-empty formats: ndjson, json, csv, parquet, arrow, fhir (incomplete -> SUBSETTED).
        let ndjson = server
            .post("/$sql-run?_format=ndjson&_limit=2")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .json(&patient_view())
            .await;
        ndjson.assert_status(StatusCode::OK);
        assert_eq!(ndjson.text().lines().count(), 2);
        assert!(ndjson.maybe_header("x-hfs-peek").is_some());

        let csv_resp = server
            .post("/$sql-run?_format=csv&_limit=2")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .json(&patient_view())
            .await;
        csv_resp.assert_status(StatusCode::OK);
        let csv_text = csv_resp.text();
        let csv_lines: Vec<&str> = csv_text.lines().collect();
        assert_eq!(csv_lines.len(), 3);
        assert!(csv_lines[0].contains("patient_id"));
        assert!(csv_lines[0].contains("family"));

        let parquet_resp = server
            .post("/$sql-run?_format=parquet&_limit=2")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .json(&patient_view())
            .await;
        parquet_resp.assert_status(StatusCode::OK);
        let pq_bytes = parquet_resp.as_bytes();
        assert_eq!(&pq_bytes[..4], b"PAR1");
        assert_eq!(&pq_bytes[pq_bytes.len() - 4..], b"PAR1");

        let arrow_resp = server
            .post("/$sql-run?_format=arrow&_limit=2")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .json(&patient_view())
            .await;
        arrow_resp.assert_status(StatusCode::OK);
        assert!(!arrow_resp.as_bytes().is_empty());
        assert!(arrow_resp.maybe_header("x-hfs-peek").is_some());

        // `_format=fhir` incomplete => SUBSETTED tag present.
        let fhir_partial = server
            .post("/$sql-run?_format=fhir&_limit=2")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .json(&patient_view())
            .await;
        fhir_partial.assert_status(StatusCode::OK);
        let fhir_val: Value = serde_json::from_str(&fhir_partial.text()).unwrap();
        assert_eq!(fhir_val["resourceType"], "Parameters");
        let tags = fhir_val["meta"]["tag"]
            .as_array()
            .expect("meta.tag present");
        assert!(tags.iter().any(|t| t["code"] == "SUBSETTED"));

        // `_format=fhir` complete => NO SUBSETTED tag.
        let (complete_server, complete_backend) = create_server_with(|_| {}).await;
        seed_patients(&complete_backend, 2).await;
        let fhir_complete = complete_server
            .post("/$sql-run?_format=fhir&_limit=10")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .json(&patient_view())
            .await;
        fhir_complete.assert_status(StatusCode::OK);
        let complete_val: Value = serde_json::from_str(&fhir_complete.text()).unwrap();
        assert!(complete_val.get("meta").is_none());

        // Binary envelope carries the same peek headers.
        let envelope = server
            .post("/$sql-run?_format=json&_limit=2")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(ACCEPT, HeaderValue::from_static("application/fhir+json"))
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .json(&patient_view())
            .await;
        envelope.assert_status(StatusCode::OK);
        assert!(envelope.maybe_header("preference-applied").is_some());
        assert!(envelope.maybe_header("x-hfs-peek").is_some());
        assert_eq!(
            envelope.header("cache-control").to_str().unwrap(),
            "no-store"
        );
        let env_json: Value = serde_json::from_str(&envelope.text()).unwrap();
        assert_eq!(env_json["resourceType"], "Binary");

        // Empty results (zero-match filter) preserve declared columns across CSV, Parquet, Arrow.
        let empty_csv = server
            .post("/$sql-run?_format=csv&_limit=1")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .json(&zero_match_patient_view())
            .await;
        empty_csv.assert_status(StatusCode::OK);
        assert_eq!(empty_csv.text().trim(), "patient_id,family");

        let empty_parquet = server
            .post("/$sql-run?_format=parquet&_limit=1")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .json(&zero_match_patient_view())
            .await;
        empty_parquet.assert_status(StatusCode::OK);
        let epq = empty_parquet.as_bytes();
        assert_eq!(&epq[..4], b"PAR1");
        assert_eq!(&epq[epq.len() - 4..], b"PAR1");
        // Verify Parquet footer contains both declared column names.
        let epq_str = String::from_utf8_lossy(epq);
        assert!(
            epq_str.contains("patient_id"),
            "empty parquet must keep schema"
        );
        assert!(epq_str.contains("family"), "empty parquet must keep schema");

        let empty_arrow = server
            .post("/$sql-run?_format=arrow&_limit=1")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .json(&zero_match_patient_view())
            .await;
        empty_arrow.assert_status(StatusCode::OK);
        let earr = String::from_utf8_lossy(empty_arrow.as_bytes());
        assert!(earr.contains("patient_id"), "empty arrow must keep schema");
        assert!(earr.contains("family"), "empty arrow must keep schema");
    }

    #[tokio::test]
    async fn get_sql_run_with_peek_works() {
        let (server, backend) = create_server_with(|_| {}).await;
        seed_patients(&backend, 4).await;
        let tenant = test_tenant();
        let mut vd = patient_view();
        vd["id"] = json!("vd-get-peek");
        vd["url"] = json!("http://example.org/ViewDefinition/get-peek");
        backend
            .create(&tenant, "ViewDefinition", vd, FhirVersion::R4)
            .await
            .expect("seed vd");

        let resp = server
            .get("/$sql-run?subjectCanonical=http://example.org/ViewDefinition/get-peek&_format=json&_limit=2")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .await;
        resp.assert_status(StatusCode::OK);
        assert_eq!(
            resp.header("preference-applied").to_str().unwrap(),
            "peek=prefix, wait=5"
        );
        let dict = parse_rfc8941_dict(resp.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(dict.get("rows").map(String::as_str), Some("2"));
        assert_eq!(dict.get("stop").map(String::as_str), Some("rows"));
    }

    // =========================================================================
    // 5. Invalid view on empty type, inline ignored, Library ignored,
    //    non-slice runner ignored, $sql-export 400
    // =========================================================================

    #[tokio::test]
    async fn invalid_stored_view_on_empty_type_fails_422() {
        let (server, backend) = create_server_with(|_| {}).await;
        let tenant = test_tenant();
        let bad_vd = json!({
            "resourceType": "ViewDefinition",
            "id": "bad-empty-type",
            "url": "http://example.org/ViewDefinition/bad-empty",
            "status": "active",
            "resource": "Condition",
            "select": [{
                "column": [{"name": "x", "path": "invalid(((", "type": "string"}]
            }]
        });
        backend
            .create(&tenant, "ViewDefinition", bad_vd, FhirVersion::R4)
            .await
            .expect("seed invalid vd");

        let resp = server
            .get("/$sql-run?subjectReference=ViewDefinition/bad-empty-type&_format=json")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .await;
        resp.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn inline_resource_and_library_ignore_peek() {
        let (server, backend) = create_server_with(|_| {}).await;
        seed_patients(&backend, 3).await;

        // Inline resource with _limit=2000 (above peek's 1000 cap, valid for inline 1..=10000).
        let inline_body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "subjectResource", "resource": patient_view()},
                {"name": "resource", "resource": {
                    "resourceType": "Patient",
                    "id": "inline-1",
                    "name": [{"family": "Inline"}]
                }},
                {"name": "_format", "valueCode": "json"},
                {"name": "_limit", "valueInteger": 2000}
            ]
        });
        let resp = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .json(&inline_body)
            .await;
        resp.assert_status(StatusCode::OK);
        assert!(resp.maybe_header("preference-applied").is_none());
        assert!(resp.maybe_header("x-hfs-peek").is_none());

        // Library subject applies peek in H4-A.
        let tenant = test_tenant();
        let mut vd = patient_view();
        vd["id"] = json!("vd-lib-dep");
        vd["url"] = json!("http://example.org/ViewDefinition/lib-dep");
        backend
            .create(&tenant, "ViewDefinition", vd, FhirVersion::R4)
            .await
            .unwrap();
        let lib = json!({
            "resourceType": "Library",
            "id": "lib-peek-stored",
            "url": "http://example.org/Library/peek-stored",
            "status": "active",
            "type": {"coding": [{"system": LIB_TYPE_SYSTEM, "code": "sql-query"}]},
            "relatedArtifact": [{
                "type": "depends-on",
                "resource": "http://example.org/ViewDefinition/lib-dep",
                "label": "pts"
            }],
            "content": [{
                "contentType": "application/sql",
                "data": B64.encode("SELECT patient_id FROM pts")
            }]
        });
        backend
            .create(&tenant, "Library", lib, FhirVersion::R4)
            .await
            .unwrap();

        let lib_resp = server
            .get("/$sql-run?subjectReference=Library/lib-peek-stored&_format=json")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .await;
        lib_resp.assert_status(StatusCode::OK);
        assert_eq!(
            lib_resp.header("preference-applied").to_str().unwrap(),
            "peek=prefix, wait=5"
        );
        let dict = parse_rfc8941_dict(lib_resp.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(dict.get("complete").map(String::as_str), Some("?1"));
        assert_eq!(dict.get("stop").map(String::as_str), Some("end"));
        assert_eq!(dict.get("basis").map(String::as_str), Some("all"));
        assert_eq!(dict.get("fidelity").map(String::as_str), Some("exact"));
        assert_eq!(dict.get("rows").map(String::as_str), Some("3"));
    }

    #[tokio::test]
    async fn sql_export_rejects_peek_when_enabled_and_ignores_when_disabled() {
        let exports = tempfile::tempdir().unwrap();
        let server_on = create_full_app_server_with(0, |c| {
            c.sof_peek_enabled = true;
            c.export_dir = exports.path().to_string_lossy().into_owned();
        })
        .await;

        let bad = server_on
            .post("/$sql-export")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("respond-async, peek"))
            .json(&patient_view())
            .await;
        bad.assert_status(StatusCode::BAD_REQUEST);

        let exports_off = tempfile::tempdir().unwrap();
        let server_off = create_full_app_server_with(0, |c| {
            c.sof_peek_enabled = false;
            c.export_dir = exports_off.path().to_string_lossy().into_owned();
        })
        .await;

        let ok = server_off
            .post("/$sql-export")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("respond-async, peek"))
            .json(&patient_view())
            .await;
        ok.assert_status(StatusCode::ACCEPTED);
    }

    // =========================================================================
    // 6. CORS exposed headers, /metadata extension, OperationDefinition text
    // =========================================================================

    #[tokio::test]
    async fn cors_exposes_peek_headers_and_metadata_advertises_peek() {
        let server = create_full_app_server_with(2, |c| {
            c.enable_cors = true;
            c.sof_peek_enabled = true;
        })
        .await;

        let resp = server
            .post("/$sql-run?_format=json")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(ORIGIN, HeaderValue::from_static("https://app.example.org"))
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .json(&patient_view())
            .await;
        resp.assert_status(StatusCode::OK);
        let exposed = resp
            .header("access-control-expose-headers")
            .to_str()
            .unwrap()
            .to_ascii_lowercase();
        assert!(exposed.contains("preference-applied"), "{exposed}");
        assert!(exposed.contains("x-hfs-peek"), "{exposed}");

        // /metadata extension present when enabled + slice-capable.
        let meta = server
            .get("/metadata")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .await;
        meta.assert_status(StatusCode::OK);
        let cap: Value = serde_json::from_str(&meta.text()).unwrap();
        let sql_run_op = cap["rest"][0]["operation"]
            .as_array()
            .unwrap()
            .iter()
            .find(|op| op["name"] == "sql-run")
            .expect("sql-run op");
        let exts = sql_run_op["extension"]
            .as_array()
            .expect("sof-peek extension");
        assert!(
            exts.iter()
                .any(|e| { e["url"] == SOF_PEEK_EXTENSION_URL && e["valueCode"] == "prefix" })
        );
        assert!(
            exts.iter()
                .any(|e| { e["url"] == SOF_PEEK_EXTENSION_URL && e["valueCode"] == "cohort" }),
            "normal SQLite runner must advertise cohort in /metadata: {exts:?}"
        );

        // Search-offloaded SQLite runner advertises `prefix` only (no `cohort`).
        let offloaded_backend = SqliteBackend::with_config(
            ":memory:",
            helios_persistence::backends::sqlite::SqliteBackendConfig {
                search_offloaded: true,
                ..Default::default()
            },
        )
        .unwrap();
        offloaded_backend.init_schema().unwrap();
        let offloaded_backend = Arc::new(offloaded_backend);
        let offloaded_runner = offloaded_backend.sof_runner().unwrap();
        let offloaded_state =
            helios_rest::AppState::new(offloaded_backend, ServerConfig::for_testing())
                .with_sof_runner(offloaded_runner);
        let offloaded_server = TestServer::new(helios_rest::routing::fhir_routes::create_routes(
            offloaded_state,
        ))
        .unwrap();
        let meta_offloaded = offloaded_server
            .get("/metadata")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .await;
        meta_offloaded.assert_status(StatusCode::OK);
        let cap_offloaded: Value = serde_json::from_str(&meta_offloaded.text()).unwrap();
        let exts_offloaded = cap_offloaded["rest"][0]["operation"]
            .as_array()
            .unwrap()
            .iter()
            .find(|op| op["name"] == "sql-run")
            .unwrap()["extension"]
            .as_array()
            .unwrap();
        assert!(
            exts_offloaded
                .iter()
                .any(|e| e["url"] == SOF_PEEK_EXTENSION_URL && e["valueCode"] == "prefix")
        );
        assert!(
            !exts_offloaded
                .iter()
                .any(|e| e["url"] == SOF_PEEK_EXTENSION_URL && e["valueCode"] == "cohort"),
            "search-offloaded SQLite runner must omit cohort from /metadata: {exts_offloaded:?}"
        );

        // OperationDefinition/hfs-sql-run documents Prefer: peek.
        let opdef = server
            .get("/OperationDefinition/hfs-sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .await;
        opdef.assert_status(StatusCode::OK);
        assert!(opdef.text().contains("Prefer: peek"));

        // Absent when disabled.
        let server_off = create_full_app_server_with(0, |c| {
            c.sof_peek_enabled = false;
        })
        .await;
        let meta_off = server_off
            .get("/metadata")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .await;
        let cap_off: Value = serde_json::from_str(&meta_off.text()).unwrap();
        let op_off = cap_off["rest"][0]["operation"]
            .as_array()
            .unwrap()
            .iter()
            .find(|op| op["name"] == "sql-run")
            .expect("sql-run op");
        assert!(op_off.get("extension").is_none());

        // Absent when runner does not support slices.
        struct NoSliceRunner;
        #[async_trait]
        impl SofRunner for NoSliceRunner {
            fn runner_name(&self) -> &'static str {
                "no-slice"
            }
            async fn run_view(
                &self,
                _t: &TenantContext,
                _v: Value,
                filters: ViewFilters,
            ) -> Result<RowStream, SofError> {
                assert!(filters.slice.is_none(), "handler must never send slice");
                Ok(Box::pin(futures::stream::empty()))
            }
        }
        let b = SqliteBackend::with_config(":memory:", Default::default()).unwrap();
        b.init_schema().unwrap();
        let state = helios_rest::AppState::new(Arc::new(b), ServerConfig::for_testing())
            .with_sof_runner(Arc::new(NoSliceRunner));
        let no_slice_server =
            TestServer::new(helios_rest::routing::fhir_routes::create_routes(state)).unwrap();
        let meta_ns = no_slice_server
            .get("/metadata")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .await;
        let cap_ns: Value = serde_json::from_str(&meta_ns.text()).unwrap();
        let op_ns = cap_ns["rest"][0]["operation"]
            .as_array()
            .unwrap()
            .iter()
            .find(|op| op["name"] == "sql-run")
            .expect("sql-run op");
        assert!(op_ns.get("extension").is_none());

        // Request with Prefer: peek on non-slice runner ignores peek.
        let ns_resp = no_slice_server
            .post("/$sql-run?_format=json")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .json(&patient_view())
            .await;
        ns_resp.assert_status(StatusCode::OK);
        assert!(ns_resp.maybe_header("preference-applied").is_none());
        assert!(ns_resp.maybe_header("x-hfs-peek").is_none());
    }

    // =========================================================================
    // 7. Audit details (§7.1.14)
    // =========================================================================

    #[derive(Clone, Default)]
    struct CollectorSink {
        events: Arc<Mutex<Vec<AuditEvent>>>,
    }

    #[async_trait]
    impl AuditSink for CollectorSink {
        async fn record(&self, event: AuditEvent) {
            self.events.lock().unwrap().push(event);
        }
        async fn flush(&self) {}
        fn name(&self) -> &str {
            "collector"
        }
    }

    struct StubProvider;

    #[async_trait]
    impl AuthProvider for StubProvider {
        async fn authenticate(&self, header: &str) -> Result<Principal, AuthError> {
            let scopes = header
                .strip_prefix("Bearer ")
                .ok_or(AuthError::InvalidSignature)?;
            Ok(Principal {
                subject: format!("sub {scopes}"),
                issuer: "https://idp.example.com".to_string(),
                scopes: ScopeSet::parse(scopes),
                expires_at: chrono::Utc::now() + chrono::Duration::minutes(5),
                ..Default::default()
            })
        }
        fn name(&self) -> &str {
            "stub"
        }
    }

    fn event_details(event: &Value, name: &str) -> Vec<String> {
        event["entity"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|entity| entity["detail"].as_array().into_iter().flatten())
            .filter(|d| d["type"] == name)
            .filter_map(|d| d["valueString"].as_str().map(str::to_string))
            .collect()
    }

    #[tokio::test]
    async fn audit_event_records_requested_peek_details_only_when_applied() {
        let backend = SqliteBackend::in_memory().unwrap();
        backend.init_schema().unwrap();
        let sink = CollectorSink::default();
        let auth = Arc::new(AuthMiddlewareState {
            provider: Arc::new(StubProvider),
            config: Arc::new(AuthConfig::default()),
            audit_sink: Arc::new(sink.clone()),
            audit_source_observer: "Device/test".to_string(),
            audit_exclusion_filter: ExclusionFilter::new(vec![]),
            tenant_url_routing: false,
            sessions: None,
            public_base_url: "http://localhost:8080".to_string(),
            trusted_proxies: Default::default(),
        });
        let audit = Arc::new(AuditMiddlewareState {
            sink: Arc::new(sink.clone()),
            config: AuditConfig::default(),
            exclusion_filter: ExclusionFilter::new(Vec::new()),
        });
        let mut config = ServerConfig::for_testing();
        config.request_timeout = 30;
        let app = helios_rest::create_app_with_auth(
            backend,
            config,
            AuthConfig::default(),
            Some(auth),
            Some(audit),
        );
        let server = TestServer::new(app).unwrap();

        // Peek request -> records peek-requested, peek-basis-requested, peek-wait.
        let resp = server
            .post("/$sql-run?_format=json")
            .add_header(
                AUTHORIZATION,
                HeaderValue::from_static("Bearer system/Patient.rs"),
            )
            .add_header(PREFER, HeaderValue::from_static("peek=prefix, wait=7"))
            .json(&patient_view())
            .await;
        resp.assert_status(StatusCode::OK);

        let events: Vec<Value> = sink
            .events
            .lock()
            .unwrap()
            .iter()
            .map(|e| serde_json::to_value(e).unwrap())
            .filter(|e| event_details(e, "audit-operation") == ["sql-run"])
            .collect();
        assert_eq!(events.len(), 1);
        assert_eq!(event_details(&events[0], "peek-requested"), ["true"]);
        assert_eq!(
            event_details(&events[0], "peek-basis-requested"),
            ["prefix"]
        );
        assert_eq!(event_details(&events[0], "peek-wait"), ["7"]);

        // Plain non-peek request -> none of the peek details.
        sink.events.lock().unwrap().clear();
        let plain = server
            .post("/$sql-run?_format=json")
            .add_header(
                AUTHORIZATION,
                HeaderValue::from_static("Bearer system/Patient.rs"),
            )
            .json(&patient_view())
            .await;
        plain.assert_status(StatusCode::OK);
        let plain_events: Vec<Value> = sink
            .events
            .lock()
            .unwrap()
            .iter()
            .map(|e| serde_json::to_value(e).unwrap())
            .filter(|e| event_details(e, "audit-operation") == ["sql-run"])
            .collect();
        assert_eq!(plain_events.len(), 1);
        assert!(event_details(&plain_events[0], "peek-requested").is_empty());
        assert!(event_details(&plain_events[0], "peek-basis-requested").is_empty());
        assert!(event_details(&plain_events[0], "peek-wait").is_empty());

        // Malformed Prefer: peek -> still audited (F9), without peek details,
        // and answers 400.
        sink.events.lock().unwrap().clear();
        let bad = server
            .post("/$sql-run?_format=json")
            .add_header(
                AUTHORIZATION,
                HeaderValue::from_static("Bearer system/Patient.rs"),
            )
            .add_header(PREFER, HeaderValue::from_static("peek=bogus"))
            .json(&patient_view())
            .await;
        bad.assert_status(StatusCode::BAD_REQUEST);
        let bad_events: Vec<Value> = sink
            .events
            .lock()
            .unwrap()
            .iter()
            .map(|e| serde_json::to_value(e).unwrap())
            .filter(|e| event_details(e, "audit-operation") == ["sql-run"])
            .collect();
        assert_eq!(
            bad_events.len(),
            1,
            "malformed Prefer: peek must still write a sql-run AuditEvent"
        );
        assert!(event_details(&bad_events[0], "peek-requested").is_empty());
        assert!(event_details(&bad_events[0], "peek-basis-requested").is_empty());
        assert!(event_details(&bad_events[0], "peek-wait").is_empty());
    }

    // =========================================================================
    // 8. CI stand-in for G1 (§7.2): 2,000 patients, _limit=100 -> resources<=256
    // =========================================================================

    #[tokio::test]
    async fn g1_standin_flat_view_over_2000_patients_reads_at_most_256_resources() {
        let (server, backend) = create_server_with(|_| {}).await;
        seed_patients(&backend, 2_000).await;

        let resp = server
            .post("/$sql-run?_format=json&_limit=100")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .json(&patient_view())
            .await;

        resp.assert_status(StatusCode::OK);
        let dict = parse_rfc8941_dict(resp.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(dict.get("stop").map(String::as_str), Some("rows"));
        assert_eq!(dict.get("basis").map(String::as_str), Some("prefix"));
        assert_eq!(dict.get("complete").map(String::as_str), Some("?0"));
        assert_eq!(dict.get("rows").map(String::as_str), Some("100"));
        let resources: usize = dict["resources"].parse().unwrap();
        assert!(
            resources <= 256,
            "expected at most 256 resources read, got {resources}"
        );
    }

    // =========================================================================
    // 9. H4-A: SQL Query (Library) prefix peek (RowWise & OneShot)
    // =========================================================================

    fn inline_lib_body(
        sql: &str,
        deps: &[(&str, Value)],
        format: &str,
        limit: Option<usize>,
    ) -> Value {
        let related: Vec<Value> = deps
            .iter()
            .map(|(label, vd)| {
                json!({
                    "type": "depends-on",
                    "label": label,
                    "resource": vd["url"].as_str().unwrap()
                })
            })
            .collect();
        let lib = json!({
            "resourceType": "Library",
            "status": "active",
            "type": {"coding": [{"system": LIB_TYPE_SYSTEM, "code": "sql-query"}]},
            "relatedArtifact": related,
            "content": [{
                "contentType": "application/sql",
                "data": B64.encode(sql.as_bytes())
            }]
        });
        let mut params = vec![
            json!({"name": "subjectResource", "resource": lib}),
            json!({"name": "_format", "valueCode": format}),
        ];
        if let Some(lim) = limit {
            params.push(json!({"name": "_limit", "valueInteger": lim}));
        }
        for (_, vd) in deps {
            params.push(json!({"name": "context", "resource": vd}));
        }
        json!({
            "resourceType": "Parameters",
            "parameter": params
        })
    }

    fn titled_patient_view() -> Value {
        json!({
            "resourceType": "ViewDefinition",
            "url": "http://example.org/ViewDefinition/h4a-pts",
            "name": "patients_flat",
            "status": "active",
            "resource": "Patient",
            "select": [{
                "column": [
                    {"name": "patient_id", "path": "id", "type": "id"},
                    {"name": "family", "path": "name.first().family", "type": "string"},
                    {"name": "gender", "path": "gender", "type": "code"}
                ]
            }]
        })
    }

    fn titled_obs_view() -> Value {
        json!({
            "resourceType": "ViewDefinition",
            "url": "http://example.org/ViewDefinition/h4a-obs",
            "name": "obs_flat",
            "status": "active",
            "resource": "Observation",
            "select": [{
                "column": [
                    {"name": "obs_id", "path": "id", "type": "id"},
                    {"name": "patient_id", "path": "subject.getReferenceKey(Patient)", "type": "string"},
                    {"name": "code", "path": "code.coding.first().code", "type": "code"}
                ]
            }]
        })
    }

    async fn seed_patients_and_obs(backend: &SqliteBackend, n: usize) {
        let tenant = test_tenant();
        for i in 0..n {
            backend
                .create(
                    &tenant,
                    "Patient",
                    json!({
                        "resourceType": "Patient",
                        "id": format!("p-{i:04}"),
                        "gender": if i % 2 == 0 { "female" } else { "male" },
                        "name": [{"family": format!("Fam{i:04}")}]
                    }),
                    FhirVersion::R4,
                )
                .await
                .expect("seed patient");
            backend
                .create(
                    &tenant,
                    "Observation",
                    json!({
                        "resourceType": "Observation",
                        "id": format!("o-{i:04}"),
                        "status": "final",
                        "subject": {"reference": format!("Patient/p-{i:04}")},
                        "code": {"coding": [{"system": "http://loinc.org", "code": "8302-2"}]}
                    }),
                    FhirVersion::R4,
                )
                .await
                .expect("seed obs");
        }
    }

    #[tokio::test]
    async fn library_inline_select_star_and_limit_one_across_sparse_pages() {
        let (server, backend) = create_server_with(|c| {
            c.sof_peek_first_page_size = Some(2);
            c.sof_peek_max_resources = 50;
        })
        .await;
        seed_patients_and_obs(&backend, 16).await;
        let pt_vd = titled_patient_view();

        // 1. `SELECT * FROM pts` with _limit=100 -> reads all 16, complete=?1, exact.
        let body = inline_lib_body(
            "SELECT * FROM pts",
            &[("pts", pt_vd.clone())],
            "json",
            Some(100),
        );
        let resp = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek, wait=5"))
            .json(&body)
            .await;
        resp.assert_status(StatusCode::OK);
        let dict = parse_rfc8941_dict(resp.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(dict.get("complete").map(String::as_str), Some("?1"));
        assert_eq!(dict.get("stop").map(String::as_str), Some("end"));
        assert_eq!(dict.get("basis").map(String::as_str), Some("all"));
        assert_eq!(dict.get("fidelity").map(String::as_str), Some("exact"));
        assert_eq!(dict.get("rows").map(String::as_str), Some("16"));
        assert_eq!(dict.get("resources").map(String::as_str), Some("16"));
        assert!(!dict.contains_key("joins"));

        // 2. `_limit=1` where page 1 (p-0000..p-0001, 2 resources) yields 0 rows
        // and page 2 (p-0002..p-0009, 8 resources) yields matching rows, leaving
        // p-0010..p-0015 unread -> RowWise stops at basis=prefix, resources=10
        // (distinct from OneShot, whose rung 2 would read 8 resources p-0000..p-0007).
        let sparse_body = inline_lib_body(
            "SELECT patient_id, family FROM pts WHERE patient_id >= 'p-0004'",
            &[("pts", pt_vd.clone())],
            "csv",
            Some(1),
        );
        let sparse = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .json(&sparse_body)
            .await;
        sparse.assert_status(StatusCode::OK);
        let sparse_dict = parse_rfc8941_dict(sparse.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(sparse_dict.get("rows").map(String::as_str), Some("1"));
        assert_eq!(sparse_dict.get("stop").map(String::as_str), Some("rows"));
        assert_eq!(sparse_dict.get("basis").map(String::as_str), Some("prefix"));
        assert_eq!(
            sparse_dict.get("fidelity").map(String::as_str),
            Some("subset")
        );
        assert_eq!(sparse_dict.get("resources").map(String::as_str), Some("10"));
        assert_eq!(sparse_dict.get("complete").map(String::as_str), Some("?0"));
        let csv_text = sparse.text();
        let csv_lines: Vec<&str> = csv_text.lines().collect();
        assert_eq!(csv_lines.len(), 2);
        assert_eq!(csv_lines[0], "patient_id,family");
        assert!(csv_lines[1].starts_with("p-0004,"));

        // 2b. R12: `_limit=1` where page 1 yields *exactly* 1 row (`p-0001`),
        // so RowWise must read page 2 to discover whether a second row exists.
        let one_hit_two_total = inline_lib_body(
            "SELECT patient_id, family FROM pts WHERE patient_id IN ('p-0001', 'p-0003')",
            &[("pts", pt_vd.clone())],
            "json",
            Some(1),
        );
        let one_hit_resp = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .json(&one_hit_two_total)
            .await;
        one_hit_resp.assert_status(StatusCode::OK);
        let oh_dict = parse_rfc8941_dict(one_hit_resp.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(oh_dict.get("rows").map(String::as_str), Some("1"));
        assert_eq!(oh_dict.get("stop").map(String::as_str), Some("rows"));
        assert_eq!(oh_dict.get("basis").map(String::as_str), Some("prefix"));
        assert_eq!(oh_dict.get("resources").map(String::as_str), Some("10"));
        assert_eq!(oh_dict.get("complete").map(String::as_str), Some("?0"));
        let oh_rows: Vec<Value> = serde_json::from_str(&one_hit_resp.text()).unwrap();
        assert_eq!(oh_rows.len(), 1);
        assert_eq!(oh_rows[0]["patient_id"], json!("p-0001"));

        // And when page 1 yields the *only* matching row in the entire type,
        // RowWise drains all pages to prove stop=end, basis=all, complete=?1.
        let one_hit_sole = inline_lib_body(
            "SELECT patient_id, family FROM pts WHERE patient_id = 'p-0001'",
            &[("pts", pt_vd.clone())],
            "json",
            Some(1),
        );
        let sole_resp = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .json(&one_hit_sole)
            .await;
        sole_resp.assert_status(StatusCode::OK);
        let sole_dict = parse_rfc8941_dict(sole_resp.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(sole_dict.get("rows").map(String::as_str), Some("1"));
        assert_eq!(sole_dict.get("stop").map(String::as_str), Some("end"));
        assert_eq!(sole_dict.get("basis").map(String::as_str), Some("all"));
        assert_eq!(sole_dict.get("resources").map(String::as_str), Some("16"));
        assert_eq!(sole_dict.get("complete").map(String::as_str), Some("?1"));

        // 3. `_limit=1` on an empty resource type preserves CSV column names.
        let empty_vd = json!({
            "resourceType": "ViewDefinition",
            "url": "http://example.org/ViewDefinition/h4a-empty-cond",
            "status": "active",
            "resource": "Condition",
            "select": [{"column": [
                {"name": "cond_id", "path": "id", "type": "id"},
                {"name": "status", "path": "clinicalStatus.coding.first().code", "type": "code"}
            ]}]
        });
        let empty_body = inline_lib_body(
            "SELECT * FROM conds",
            &[("conds", empty_vd)],
            "csv",
            Some(1),
        );
        let empty_resp = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .json(&empty_body)
            .await;
        empty_resp.assert_status(StatusCode::OK);
        assert_eq!(empty_resp.text().trim(), "cond_id,status");
        let ed = parse_rfc8941_dict(empty_resp.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(ed.get("complete").map(String::as_str), Some("?1"));
        assert_eq!(ed.get("stop").map(String::as_str), Some("end"));
        assert_eq!(ed.get("rows").map(String::as_str), Some("0"));
    }

    #[tokio::test]
    async fn library_row_wise_multi_page_multiset_equals_non_peek() {
        let (server, backend) = create_server_with(|c| {
            c.sof_peek_first_page_size = Some(2);
            c.sof_peek_max_resources = 50;
        })
        .await;
        seed_patients_and_obs(&backend, 11).await;
        let pt_vd = titled_patient_view();

        let sql = "SELECT patient_id, lower(family) AS fam FROM pts \
                   WHERE gender = 'female' AND length(patient_id) > 0";
        let body = inline_lib_body(sql, &[("pts", pt_vd)], "json", Some(100));

        let peek_resp = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .json(&body)
            .await;
        peek_resp.assert_status(StatusCode::OK);
        let dict = parse_rfc8941_dict(peek_resp.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(dict.get("complete").map(String::as_str), Some("?1"));
        assert_eq!(dict.get("basis").map(String::as_str), Some("all"));
        assert_eq!(dict.get("fidelity").map(String::as_str), Some("exact"));

        let plain_resp = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .json(&body)
            .await;
        plain_resp.assert_status(StatusCode::OK);

        let mut peek_rows: Vec<Value> = serde_json::from_str(&peek_resp.text()).unwrap();
        let mut plain_rows: Vec<Value> = serde_json::from_str(&plain_resp.text()).unwrap();
        peek_rows.sort_by_key(ToString::to_string);
        plain_rows.sort_by_key(ToString::to_string);
        assert_eq!(peek_rows, plain_rows);
        assert_eq!(peek_rows.len(), 6);
    }

    #[tokio::test]
    async fn library_oneshot_join_self_join_aggregate_volatile_and_resolve() {
        let (server, backend) = create_server_with(|c| {
            c.sof_peek_first_page_size = Some(2);
            c.sof_peek_max_resources = 4;
        })
        .await;
        seed_patients_and_obs(&backend, 10).await;
        let pt_vd = titled_patient_view();
        let obs_vd = titled_obs_view();

        // 1. Join capped at max_resources=4 -> basis=prefix, stop=scan, fidelity=subset, joins=unaligned.
        let join_body = inline_lib_body(
            "SELECT p.patient_id, o.obs_id FROM pts p INNER JOIN obs o ON p.patient_id = o.patient_id",
            &[("pts", pt_vd.clone()), ("obs", obs_vd.clone())],
            "json",
            Some(100),
        );
        let join_resp = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek=prefix"))
            .json(&join_body)
            .await;
        join_resp.assert_status(StatusCode::OK);
        let jd = parse_rfc8941_dict(join_resp.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(jd.get("basis").map(String::as_str), Some("prefix"));
        assert_eq!(jd.get("stop").map(String::as_str), Some("scan"));
        assert_eq!(jd.get("fidelity").map(String::as_str), Some("subset"));
        assert_eq!(jd.get("joins").map(String::as_str), Some("unaligned"));
        assert_eq!(jd.get("complete").map(String::as_str), Some("?0"));
        assert_eq!(jd.get("resources").map(String::as_str), Some("8"));

        // 2. Self-join over 1 graph node -> still joins=unaligned when prefix!
        let self_join_body = inline_lib_body(
            "SELECT a.patient_id, b.patient_id FROM pts a INNER JOIN pts b ON a.patient_id = b.patient_id",
            &[("pts", pt_vd.clone())],
            "json",
            Some(100),
        );
        let sj_resp = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek=prefix"))
            .json(&self_join_body)
            .await;
        sj_resp.assert_status(StatusCode::OK);
        let sjd = parse_rfc8941_dict(sj_resp.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(sjd.get("basis").map(String::as_str), Some("prefix"));
        assert_eq!(sjd.get("joins").map(String::as_str), Some("unaligned"));
        assert_eq!(sjd.get("fidelity").map(String::as_str), Some("subset"));

        // 3. Aggregate capped at max_resources=4 -> fidelity=estimate, stop=scan.
        let agg_body = inline_lib_body(
            "SELECT count(*) AS n FROM pts",
            &[("pts", pt_vd.clone())],
            "json",
            Some(100),
        );
        let agg_resp = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek=prefix"))
            .json(&agg_body)
            .await;
        agg_resp.assert_status(StatusCode::OK);
        let ad = parse_rfc8941_dict(agg_resp.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(ad.get("basis").map(String::as_str), Some("prefix"));
        assert_eq!(ad.get("stop").map(String::as_str), Some("scan"));
        assert_eq!(ad.get("fidelity").map(String::as_str), Some("estimate"));
        assert_eq!(ad.get("complete").map(String::as_str), Some("?0"));
        assert!(!ad.contains_key("joins"));
        let agg_rows: Vec<Value> = serde_json::from_str(&agg_resp.text()).unwrap();
        assert_eq!(agg_rows, vec![json!({"n": 4})]);

        // 4. Volatile function on a whole dataset (prefix) -> basis=all, stop=end, fidelity=estimate, complete=?0.
        let (whole_server, whole_backend) = create_server_with(|_| {}).await;
        seed_patients_and_obs(&whole_backend, 3).await;
        let vol_body = inline_lib_body(
            "SELECT patient_id, random() AS rnd FROM pts",
            &[("pts", pt_vd.clone())],
            "json",
            Some(100),
        );
        let vol_resp = whole_server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek=prefix"))
            .json(&vol_body)
            .await;
        vol_resp.assert_status(StatusCode::OK);
        let vd = parse_rfc8941_dict(vol_resp.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(vd.get("basis").map(String::as_str), Some("all"));
        assert_eq!(vd.get("stop").map(String::as_str), Some("end"));
        assert_eq!(vd.get("fidelity").map(String::as_str), Some("estimate"));
        assert_eq!(vd.get("complete").map(String::as_str), Some("?0"));

        // 5. Leaf ViewDefinition with `resolve()` -> basis=all, stop=end, fidelity=estimate, complete=?0.
        // SQLite's in-DB SQL compiler does not compile `resolve()` (in-process
        // runners like S3/embedded do), so wire a slice-capable embedded runner
        // into the full HTTP router to verify the Library `resolve()` receipt.
        struct ResolveLeafRunner;
        #[async_trait]
        impl SofRunner for ResolveLeafRunner {
            fn runner_name(&self) -> &'static str {
                "resolve-leaf-mock"
            }
            fn supports_slices(&self) -> bool {
                true
            }
            async fn peek_page_bound(
                &self,
                _tenant: &TenantContext,
                _resource_type: &str,
                _after: &str,
                _max: usize,
            ) -> Result<helios_persistence::core::sof_runner::PageBound, SofError> {
                Ok(helios_persistence::core::sof_runner::PageBound {
                    count: 2,
                    through: Some("o-0001".to_string()),
                    has_more: false,
                })
            }
            async fn run_view(
                &self,
                _tenant: &TenantContext,
                _view_definition: Value,
                filters: ViewFilters,
            ) -> Result<RowStream, SofError> {
                if let Some(helios_persistence::core::sof_runner::ViewSlice::Range {
                    after,
                    through,
                }) = &filters.slice
                    && after == through
                {
                    return Ok(Box::pin(futures::stream::empty()));
                }
                Ok(Box::pin(futures::stream::iter(vec![
                    Ok(json!({"obs_id": "o-0000", "pat_gender": "female"})),
                    Ok(json!({"obs_id": "o-0001", "pat_gender": "male"})),
                ])))
            }
        }
        let resolve_backend = SqliteBackend::with_config(":memory:", Default::default()).unwrap();
        resolve_backend.init_schema().unwrap();
        let resolve_state =
            helios_rest::AppState::new(Arc::new(resolve_backend), ServerConfig::for_testing())
                .with_sof_runner(Arc::new(ResolveLeafRunner));
        let resolve_server = TestServer::new(helios_rest::routing::fhir_routes::create_routes(
            resolve_state,
        ))
        .unwrap();

        let resolve_vd = json!({
            "resourceType": "ViewDefinition",
            "url": "http://example.org/ViewDefinition/h4a-resolve",
            "status": "active",
            "resource": "Observation",
            "select": [{"column": [
                {"name": "obs_id", "path": "id", "type": "id"},
                {"name": "pat_gender", "path": "subject.resolve().ofType(Patient).gender", "type": "code"}
            ]}]
        });
        let res_body = inline_lib_body(
            "SELECT * FROM robs",
            &[("robs", resolve_vd)],
            "json",
            Some(100),
        );
        let res_resp = resolve_server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .json(&res_body)
            .await;
        res_resp.assert_status(StatusCode::OK);
        let rd = parse_rfc8941_dict(res_resp.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(rd.get("basis").map(String::as_str), Some("all"));
        assert_eq!(rd.get("stop").map(String::as_str), Some("end"));
        assert_eq!(rd.get("fidelity").map(String::as_str), Some("estimate"));
        assert_eq!(rd.get("complete").map(String::as_str), Some("?0"));
    }

    #[tokio::test]
    async fn library_config_cap_stop_rows_cohort_fallback_non_peek_and_fhir_subsetted() {
        // Config cap HFS_SOF_SQLQUERY_MAX_ROWS=3 with _limit=10 -> stop=rows (never end).
        let (cap_server, cap_backend) = create_server_with(|c| {
            c.sof_sqlquery_max_rows = 3;
        })
        .await;
        seed_patients_and_obs(&cap_backend, 6).await;
        let pt_vd = titled_patient_view();

        let cap_body = inline_lib_body(
            "SELECT DISTINCT patient_id FROM pts",
            &[("pts", pt_vd.clone())],
            "json",
            Some(10),
        );
        let cap_resp = cap_server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .json(&cap_body)
            .await;
        cap_resp.assert_status(StatusCode::OK);
        let cd = parse_rfc8941_dict(cap_resp.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(cd.get("stop").map(String::as_str), Some("rows"));
        assert_eq!(cd.get("rows").map(String::as_str), Some("3"));
        assert_eq!(cd.get("complete").map(String::as_str), Some("?0"));

        // Standard server for cohort fallback, non-peek byte-identity, and _format=fhir SUBSETTED.
        let (server, backend) = create_server_with(|_| {}).await;
        seed_patients_and_obs(&backend, 5).await;

        // `peek=cohort` on cohort-capable SQLite runs cohort (`Preference-Applied: peek=cohort`),
        // even with `handling=strict`.
        let body = inline_lib_body(
            "SELECT * FROM pts",
            &[("pts", pt_vd.clone())],
            "json",
            Some(5),
        );
        let cohort_ok = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                PREFER,
                HeaderValue::from_static("peek=cohort, handling=strict"),
            )
            .json(&body)
            .await;
        cohort_ok.assert_status(StatusCode::OK);
        assert_eq!(
            cohort_ok.header("preference-applied").to_str().unwrap(),
            "peek=cohort, wait=5"
        );
        let cdict = parse_rfc8941_dict(cohort_ok.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(cdict.get("basis").map(String::as_str), Some("cohort"));
        assert_eq!(cdict.get("patients").map(String::as_str), Some("5"));

        // Non-peek Library: no X-HFS-Peek, no Preference-Applied, _limit > 1000 still accepted.
        let large_limit_body = inline_lib_body(
            "SELECT * FROM pts",
            &[("pts", pt_vd.clone())],
            "json",
            Some(2000),
        );
        let non_peek = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .json(&large_limit_body)
            .await;
        non_peek.assert_status(StatusCode::OK);
        assert!(non_peek.maybe_header("x-hfs-peek").is_none());
        assert!(non_peek.maybe_header("preference-applied").is_none());
        let np_rows: Vec<Value> = serde_json::from_str(&non_peek.text()).unwrap();
        assert_eq!(np_rows.len(), 5);

        // `_format=fhir` incomplete -> SUBSETTED tag present; complete -> absent.
        let fhir_partial_body = inline_lib_body(
            "SELECT * FROM pts",
            &[("pts", pt_vd.clone())],
            "fhir",
            Some(2),
        );
        let fhir_partial = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .json(&fhir_partial_body)
            .await;
        fhir_partial.assert_status(StatusCode::OK);
        let fp_val: Value = serde_json::from_str(&fhir_partial.text()).unwrap();
        assert!(
            fp_val["meta"]["tag"]
                .as_array()
                .expect("SUBSETTED meta.tag on incomplete fhir peek")
                .iter()
                .any(|t| t["code"] == "SUBSETTED")
        );

        let fhir_complete_body =
            inline_lib_body("SELECT * FROM pts", &[("pts", pt_vd)], "fhir", Some(10));
        let fhir_complete = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .json(&fhir_complete_body)
            .await;
        fhir_complete.assert_status(StatusCode::OK);
        let fc_val: Value = serde_json::from_str(&fhir_complete.text()).unwrap();
        assert!(
            fc_val.get("meta").is_none(),
            "complete fhir peek must omit SUBSETTED tag: {fc_val}"
        );
    }

    #[tokio::test]
    async fn library_audit_event_records_peek_details_and_audits_malformed_peek_before_400() {
        let backend = SqliteBackend::in_memory().unwrap();
        backend.init_schema().unwrap();
        let sink = CollectorSink::default();
        let auth = Arc::new(AuthMiddlewareState {
            provider: Arc::new(StubProvider),
            config: Arc::new(AuthConfig::default()),
            audit_sink: Arc::new(sink.clone()),
            audit_source_observer: "Device/test".to_string(),
            audit_exclusion_filter: ExclusionFilter::new(vec![]),
            tenant_url_routing: false,
            sessions: None,
            public_base_url: "http://localhost:8080".to_string(),
            trusted_proxies: Default::default(),
        });
        let audit = Arc::new(AuditMiddlewareState {
            sink: Arc::new(sink.clone()),
            config: AuditConfig::default(),
            exclusion_filter: ExclusionFilter::new(Vec::new()),
        });
        let mut config = ServerConfig::for_testing();
        config.request_timeout = 30;
        let app = helios_rest::create_app_with_auth(
            backend,
            config,
            AuthConfig::default(),
            Some(auth),
            Some(audit),
        );
        let server = TestServer::new(app).unwrap();
        let pt_vd = titled_patient_view();
        let body = inline_lib_body("SELECT * FROM pts", &[("pts", pt_vd)], "json", Some(10));

        // Valid peek -> records peek-requested, peek-basis-requested, peek-wait.
        let ok = server
            .post("/$sql-run")
            .add_header(
                AUTHORIZATION,
                HeaderValue::from_static("Bearer system/Patient.rs"),
            )
            .add_header(PREFER, HeaderValue::from_static("peek=prefix, wait=6"))
            .json(&body)
            .await;
        ok.assert_status(StatusCode::OK);
        let ok_events: Vec<Value> = sink
            .events
            .lock()
            .unwrap()
            .iter()
            .map(|e| serde_json::to_value(e).unwrap())
            .filter(|e| event_details(e, "audit-operation") == ["sql-run"])
            .collect();
        assert_eq!(ok_events.len(), 1);
        assert_eq!(event_details(&ok_events[0], "peek-requested"), ["true"]);
        assert_eq!(
            event_details(&ok_events[0], "peek-basis-requested"),
            ["prefix"]
        );
        assert_eq!(event_details(&ok_events[0], "peek-wait"), ["6"]);

        // Malformed Prefer: peek on Library -> audited first, THEN 400 Bad Request.
        sink.events.lock().unwrap().clear();
        let bad = server
            .post("/$sql-run")
            .add_header(
                AUTHORIZATION,
                HeaderValue::from_static("Bearer system/Patient.rs"),
            )
            .add_header(PREFER, HeaderValue::from_static("peek=bogus"))
            .json(&body)
            .await;
        bad.assert_status(StatusCode::BAD_REQUEST);
        let bad_events: Vec<Value> = sink
            .events
            .lock()
            .unwrap()
            .iter()
            .map(|e| serde_json::to_value(e).unwrap())
            .filter(|e| event_details(e, "audit-operation") == ["sql-run"])
            .collect();
        assert_eq!(
            bad_events.len(),
            1,
            "malformed Prefer: peek on Library must write a sql-run AuditEvent before 400"
        );
        assert!(event_details(&bad_events[0], "peek-requested").is_empty());
    }

    /// R1: A stalled terminology fetch during Phase 1 (`build_plan`) under
    /// `Prefer: peek, wait=1` times out under the shared deadline, audits, and
    /// returns `200 OK` with `stop=time, rows=0` within `wait + 0.5 s`.
    #[tokio::test]
    async fn library_peek_stalled_terminology_graph_build_answers_200_within_wait_budget() {
        let mock = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(wiremock::ResponseTemplate::new(200).set_delay(Duration::from_secs(5)))
            .mount(&mock)
            .await;

        let (server, _backend) = create_server_with(|c| {
            c.terminology_server = Some(mock.uri());
            c.request_timeout = 30;
        })
        .await;

        let lib = json!({
            "resourceType": "Library",
            "status": "active",
            "type": {"coding": [{"system": LIB_TYPE_SYSTEM, "code": "sql-query"}]},
            "relatedArtifact": [{
                "type": "depends-on",
                "label": "vs",
                "resource": "http://example.org/ValueSet/stalled-vs"
            }],
            "content": [{
                "contentType": "application/sql",
                "data": B64.encode(b"SELECT code FROM vs")
            }]
        });
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "subjectResource", "resource": lib},
                {"name": "_format", "valueCode": "json"},
                {"name": "_limit", "valueInteger": 10}
            ]
        });

        let started = Instant::now();
        let resp = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek, wait=1"))
            .json(&body)
            .await;
        let elapsed = started.elapsed();

        resp.assert_status(StatusCode::OK);
        assert!(
            elapsed <= Duration::from_millis(1500),
            "stalled terminology peek must answer within wait + 0.5 s, took {elapsed:?}"
        );
        let dict = parse_rfc8941_dict(resp.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(dict.get("complete").map(String::as_str), Some("?0"));
        assert_eq!(dict.get("stop").map(String::as_str), Some("time"));
        assert_eq!(dict.get("basis").map(String::as_str), Some("prefix"));
        assert_eq!(dict.get("rows").map(String::as_str), Some("0"));
        assert_eq!(dict.get("resources").map(String::as_str), Some("0"));
        assert_eq!(
            resp.header("preference-applied").to_str().unwrap(),
            "peek=prefix, wait=1"
        );
        assert_eq!(resp.header("cache-control").to_str().unwrap(), "no-store");
        let rows: Vec<Value> = serde_json::from_str(&resp.text()).unwrap();
        assert!(rows.is_empty());
    }

    /// R10: Under `Prefer: peek`, any supplied `_limit` outside `1..=1000`
    /// (`-1`, `0`, `1001`, `4294967297`) returns `400 Bad Request` whether it
    /// arrives on the URL or in the `Parameters` body (for both Library and
    /// ViewDefinition subjects).
    #[tokio::test]
    async fn peek_rejects_out_of_range_limit_from_url_and_body_before_narrowing() {
        let (server, backend) = create_server_with(|_| {}).await;
        seed_patients_and_obs(&backend, 3).await;
        let pt_vd = titled_patient_view();

        let base_lib_body =
            inline_lib_body("SELECT * FROM pts", &[("pts", pt_vd.clone())], "json", None);

        // Library URL `_limit` out of range.
        for bad_url_limit in ["-1", "0", "1001", "4294967297"] {
            let resp = server
                .post(&format!("/$sql-run?_limit={bad_url_limit}"))
                .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
                .add_header(PREFER, HeaderValue::from_static("peek"))
                .json(&base_lib_body)
                .await;
            resp.assert_status(StatusCode::BAD_REQUEST);
        }

        // Library body `_limit` out of range.
        for bad_body_limit in [-1_i64, 0, 1001, 4_294_967_297] {
            let mut body = base_lib_body.clone();
            body["parameter"]
                .as_array_mut()
                .unwrap()
                .push(json!({"name": "_limit", "valueInteger": bad_body_limit}));
            let resp = server
                .post("/$sql-run")
                .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
                .add_header(PREFER, HeaderValue::from_static("peek"))
                .json(&body)
                .await;
            resp.assert_status(StatusCode::BAD_REQUEST);
        }

        // ViewDefinition body `_limit` out of range (including -1 and 4294967297).
        for bad_body_limit in [-1_i64, 0, 1001, 4_294_967_297] {
            let vd_body = json!({
                "resourceType": "Parameters",
                "parameter": [
                    {"name": "subjectResource", "resource": patient_view()},
                    {"name": "_format", "valueCode": "json"},
                    {"name": "_limit", "valueInteger": bad_body_limit}
                ]
            });
            let resp = server
                .post("/$sql-run")
                .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
                .add_header(PREFER, HeaderValue::from_static("peek"))
                .json(&vd_body)
                .await;
            resp.assert_status(StatusCode::BAD_REQUEST);
        }
    }

    /// R12: G1 stand-in for a multi-relation Library — `resources` read stays
    /// flat when the dataset grows 10x (100 vs 1,000 per relation).
    #[tokio::test]
    async fn g1_standin_multi_relation_library_resources_stays_flat_1x_vs_10x() {
        let pt_vd = titled_patient_view();
        let obs_vd = titled_obs_view();
        let join_body = inline_lib_body(
            "SELECT p.patient_id, o.obs_id FROM pts p INNER JOIN obs o ON p.patient_id = o.patient_id",
            &[("pts", pt_vd), ("obs", obs_vd)],
            "json",
            Some(20),
        );

        let (server_1x, backend_1x) = create_server_with(|c| {
            c.sof_peek_first_page_size = Some(64);
        })
        .await;
        seed_patients_and_obs(&backend_1x, 100).await;

        let resp_1x = server_1x
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek=prefix"))
            .json(&join_body)
            .await;
        resp_1x.assert_status(StatusCode::OK);
        let d1 = parse_rfc8941_dict(resp_1x.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(d1.get("stop").map(String::as_str), Some("rows"));
        assert_eq!(d1.get("basis").map(String::as_str), Some("prefix"));
        assert_eq!(d1.get("joins").map(String::as_str), Some("unaligned"));
        assert_eq!(d1.get("rows").map(String::as_str), Some("20"));
        let res_1x: usize = d1["resources"].parse().unwrap();

        let (server_10x, backend_10x) = create_server_with(|c| {
            c.sof_peek_first_page_size = Some(64);
        })
        .await;
        seed_patients_and_obs(&backend_10x, 1_000).await;

        let resp_10x = server_10x
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek=prefix"))
            .json(&join_body)
            .await;
        resp_10x.assert_status(StatusCode::OK);
        let d10 = parse_rfc8941_dict(resp_10x.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(d10.get("stop").map(String::as_str), Some("rows"));
        assert_eq!(d10.get("basis").map(String::as_str), Some("prefix"));
        assert_eq!(d10.get("joins").map(String::as_str), Some("unaligned"));
        assert_eq!(d10.get("rows").map(String::as_str), Some("20"));
        let res_10x: usize = d10["resources"].parse().unwrap();

        assert_eq!(res_1x, 128);
        assert_eq!(
            res_10x, res_1x,
            "multi-relation peek resources must stay flat from 1x ({res_1x}) to 10x ({res_10x})"
        );
    }

    // =========================================================================
    // 10. H4-B: SQL Query (Library) cohort peek
    // =========================================================================

    fn titled_org_view() -> Value {
        json!({
            "resourceType": "ViewDefinition",
            "url": "http://example.org/ViewDefinition/h4b-org",
            "name": "orgs_flat",
            "status": "active",
            "resource": "Organization",
            "select": [{
                "column": [
                    {"name": "org_id", "path": "id", "type": "id"},
                    {"name": "name", "path": "name", "type": "string"}
                ]
            }]
        })
    }

    /// Cohort join alignment, G4 determinism repeat, and equivalence with a
    /// full run filtered to the same cohort patients.
    #[tokio::test]
    async fn library_cohort_join_aligned_equals_filtered_full_run_and_is_deterministic() {
        let (server, backend) = create_server_with(|_| {}).await;
        let tenant = test_tenant();
        // Seed 10 patients where Observation IDs are intentionally reversed
        // relative to Patient IDs so a prefix slice would misalign, while a
        // cohort slice aligns all Observations of the first 4 patients!
        for i in 0..10 {
            backend
                .create(
                    &tenant,
                    "Patient",
                    json!({
                        "resourceType": "Patient",
                        "id": format!("p-{i:02}"),
                        "gender": if i % 2 == 0 { "female" } else { "male" }
                    }),
                    FhirVersion::R4,
                )
                .await
                .unwrap();
            backend
                .create(
                    &tenant,
                    "Observation",
                    json!({
                        "resourceType": "Observation",
                        "id": format!("o-{:02}", 99 - i),
                        "status": "final",
                        "subject": {"reference": format!("Patient/p-{i:02}")},
                        "code": {"coding": [{"system": "http://loinc.org", "code": "8302-2"}]}
                    }),
                    FhirVersion::R4,
                )
                .await
                .unwrap();
        }

        let pt_vd = titled_patient_view();
        let obs_vd = titled_obs_view();
        let join_body = inline_lib_body(
            "SELECT p.patient_id, o.obs_id FROM pts p INNER JOIN obs o ON p.patient_id = o.patient_id",
            &[("pts", pt_vd.clone()), ("obs", obs_vd.clone())],
            "json",
            Some(100),
        );

        let resp1 = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                PREFER,
                HeaderValue::from_static("peek=cohort; patients=4, wait=5"),
            )
            .json(&join_body)
            .await;
        resp1.assert_status(StatusCode::OK);
        assert_eq!(
            resp1.header("preference-applied").to_str().unwrap(),
            "peek=cohort, wait=5"
        );
        let d1 = parse_rfc8941_dict(resp1.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(d1.get("basis").map(String::as_str), Some("cohort"));
        assert_eq!(d1.get("patients").map(String::as_str), Some("4"));
        assert_eq!(d1.get("stop").map(String::as_str), Some("end"));
        assert_eq!(d1.get("fidelity").map(String::as_str), Some("subset"));
        assert_eq!(d1.get("complete").map(String::as_str), Some("?0"));
        assert!(!d1.contains_key("joins"));
        assert_eq!(d1.get("rows").map(String::as_str), Some("4"));

        // G4 determinism repeat at stop=end.
        let resp2 = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                PREFER,
                HeaderValue::from_static("peek=cohort; patients=4, wait=5"),
            )
            .json(&join_body)
            .await;
        resp2.assert_status(StatusCode::OK);
        assert_eq!(resp1.text(), resp2.text());

        // Compare against a full non-peek run filtered to the same 4 patients.
        let mut full_body = join_body.clone();
        for pid in [
            "Patient/p-00",
            "Patient/p-01",
            "Patient/p-02",
            "Patient/p-03",
        ] {
            full_body["parameter"]
                .as_array_mut()
                .unwrap()
                .push(json!({"name": "patient", "valueReference": {"reference": pid}}));
        }
        let full_resp = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .json(&full_body)
            .await;
        full_resp.assert_status(StatusCode::OK);
        let mut cohort_rows: Vec<Value> = serde_json::from_str(&resp1.text()).unwrap();
        let mut full_rows: Vec<Value> = serde_json::from_str(&full_resp.text()).unwrap();
        cohort_rows.sort_by_key(ToString::to_string);
        full_rows.sort_by_key(ToString::to_string);
        assert_eq!(cohort_rows, full_rows);

        // G4 determinism repeat at stop=rows (_limit=2).
        let limited_body = inline_lib_body(
            "SELECT p.patient_id, o.obs_id FROM pts p INNER JOIN obs o ON p.patient_id = o.patient_id",
            &[("pts", pt_vd), ("obs", obs_vd)],
            "json",
            Some(2),
        );
        let lim1 = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek, wait=5"))
            .json(&limited_body)
            .await;
        let lim2 = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek, wait=5"))
            .json(&limited_body)
            .await;
        lim1.assert_status(StatusCode::OK);
        lim2.assert_status(StatusCode::OK);
        let ld = parse_rfc8941_dict(lim1.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(ld.get("basis").map(String::as_str), Some("cohort"));
        assert_eq!(ld.get("stop").map(String::as_str), Some("rows"));
        assert_eq!(ld.get("rows").map(String::as_str), Some("2"));
        assert_eq!(lim1.text(), lim2.text());
    }

    /// Caller `patient` cohort (`complete=?1`, `_format=fhir` SUBSETTED omitted
    /// when complete and present when incomplete) and caller `group` (empty
    /// Group executes with `Ids([])`, oversized Group truncates to
    /// `sof_peek_max_patients` with `patients=K'`, `stop=scan`, `complete=?0`).
    #[tokio::test]
    async fn library_cohort_caller_patient_empty_group_and_oversized_group() {
        let (server, backend) = create_server_with(|c| {
            c.sof_peek_max_patients = 3;
        })
        .await;
        seed_patients_and_obs(&backend, 6).await;
        let tenant = test_tenant();

        // Empty Group.
        backend
            .create(
                &tenant,
                "Group",
                json!({
                    "resourceType": "Group",
                    "id": "g-empty",
                    "type": "person",
                    "actual": true
                }),
                FhirVersion::R4,
            )
            .await
            .unwrap();

        // Oversized Group with 5 members (> max_patients = 3).
        backend
            .create(
                &tenant,
                "Group",
                json!({
                    "resourceType": "Group",
                    "id": "g-big",
                    "type": "person",
                    "actual": true,
                    "member": [
                        {"entity": {"reference": "Patient/p-0004"}},
                        {"entity": {"reference": "Patient/p-0001"}},
                        {"entity": {"reference": "Patient/p-0003"}},
                        {"entity": {"reference": "Patient/p-0000"}},
                        {"entity": {"reference": "Patient/p-0002"}}
                    ]
                }),
                FhirVersion::R4,
            )
            .await
            .unwrap();

        let pt_vd = titled_patient_view();
        let obs_vd = titled_obs_view();

        // 1. Caller `patient` -> basis=cohort, patients=2, complete=?1, fidelity=exact (B14),
        // returning the exact rows for p-0001 and p-0003 (B11).
        let mut pat_body = inline_lib_body(
            "SELECT p.patient_id, o.obs_id FROM pts p INNER JOIN obs o ON p.patient_id = o.patient_id",
            &[("pts", pt_vd.clone()), ("obs", obs_vd.clone())],
            "fhir",
            Some(10),
        );
        pat_body["parameter"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name": "patient", "valueReference": {"reference": "Patient/p-0001"}}));
        pat_body["parameter"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name": "patient", "valueReference": {"reference": "Patient/p-0003"}}));
        let pat_resp = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek=cohort, wait=5"))
            .json(&pat_body)
            .await;
        pat_resp.assert_status(StatusCode::OK);
        let pd = parse_rfc8941_dict(pat_resp.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(pd.get("basis").map(String::as_str), Some("cohort"));
        assert_eq!(pd.get("patients").map(String::as_str), Some("2"));
        assert_eq!(pd.get("stop").map(String::as_str), Some("end"));
        assert_eq!(pd.get("fidelity").map(String::as_str), Some("exact"));
        assert_eq!(pd.get("complete").map(String::as_str), Some("?1"));
        let pat_fhir: Value = serde_json::from_str(&pat_resp.text()).unwrap();
        assert!(
            pat_fhir.get("meta").is_none(),
            "complete caller cohort must omit SUBSETTED tag: {pat_fhir}"
        );
        let extract_fhir_pairs = |params: &Value| -> Vec<(String, String)> {
            let mut pairs: Vec<(String, String)> = params["parameter"]
                .as_array()
                .expect("Parameters.parameter array")
                .iter()
                .filter(|p| p["name"] == "row")
                .map(|row| {
                    let parts = row["part"].as_array().expect("row.part array");
                    let col = |name: &str| -> String {
                        parts
                            .iter()
                            .find(|p| p["name"] == name)
                            .and_then(|p| {
                                p.as_object().and_then(|obj| {
                                    obj.iter()
                                        .find(|(k, _)| k.starts_with("value"))
                                        .and_then(|(_, v)| v.as_str())
                                })
                            })
                            .unwrap_or_else(|| panic!("missing column '{name}' in {row}"))
                            .to_string()
                    };
                    (col("patient_id"), col("obs_id"))
                })
                .collect();
            pairs.sort();
            pairs
        };
        assert_eq!(
            extract_fhir_pairs(&pat_fhir),
            vec![
                ("p-0001".to_string(), "o-0001".to_string()),
                ("p-0003".to_string(), "o-0003".to_string()),
            ]
        );

        // 2. Empty Group on aggregate still executes and emits empty-input row `[0]`,
        // complete=?1, fidelity=exact (B14).
        let mut empty_grp_body = inline_lib_body(
            "SELECT count(*) AS n FROM obs",
            &[("obs", obs_vd.clone())],
            "json",
            Some(10),
        );
        empty_grp_body["parameter"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name": "group", "valueReference": {"reference": "Group/g-empty"}}));
        let eg_resp = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek=cohort, wait=5"))
            .json(&empty_grp_body)
            .await;
        eg_resp.assert_status(StatusCode::OK);
        let egd = parse_rfc8941_dict(eg_resp.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(egd.get("basis").map(String::as_str), Some("cohort"));
        assert_eq!(egd.get("patients").map(String::as_str), Some("0"));
        assert_eq!(egd.get("stop").map(String::as_str), Some("end"));
        assert_eq!(egd.get("fidelity").map(String::as_str), Some("exact"));
        assert_eq!(egd.get("complete").map(String::as_str), Some("?1"));
        let eg_rows: Vec<Value> = serde_json::from_str(&eg_resp.text()).unwrap();
        assert_eq!(eg_rows, vec![json!({"n": 0})]);

        // 3. Oversized Group (> max_patients=3) -> truncated to first 3 bytewise IDs
        // (`p-0000`, `p-0001`, `p-0002`), patients=3, stop=scan, complete=?0,
        // _format=fhir carries SUBSETTED.
        let mut big_grp_body = inline_lib_body(
            "SELECT p.patient_id, o.obs_id FROM pts p INNER JOIN obs o ON p.patient_id = o.patient_id",
            &[("pts", pt_vd), ("obs", obs_vd)],
            "fhir",
            Some(10),
        );
        big_grp_body["parameter"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name": "group", "valueReference": {"reference": "Group/g-big"}}));
        let bg_resp = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek=cohort, wait=5"))
            .json(&big_grp_body)
            .await;
        bg_resp.assert_status(StatusCode::OK);
        let bgd = parse_rfc8941_dict(bg_resp.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(bgd.get("basis").map(String::as_str), Some("cohort"));
        assert_eq!(bgd.get("patients").map(String::as_str), Some("3"));
        assert_eq!(bgd.get("stop").map(String::as_str), Some("scan"));
        assert_eq!(bgd.get("complete").map(String::as_str), Some("?0"));
        assert_eq!(bgd.get("rows").map(String::as_str), Some("3"));
        let bg_fhir: Value = serde_json::from_str(&bg_resp.text()).unwrap();
        assert!(
            bg_fhir["meta"]["tag"]
                .as_array()
                .expect("SUBSETTED tag on truncated group cohort")
                .iter()
                .any(|t| t["code"] == "SUBSETTED")
        );
        assert_eq!(
            extract_fhir_pairs(&bg_fhir),
            vec![
                ("p-0000".to_string(), "o-0000".to_string()),
                ("p-0001".to_string(), "o-0001".to_string()),
                ("p-0002".to_string(), "o-0002".to_string()),
            ],
            "oversized Group must keep specifically the first 3 members by bytewise id"
        );
    }

    /// Non-compartment-only queries fall back to prefix (422 under strict);
    /// mixed Patient + non-compartment joins under server-picked cohort mark
    /// `joins=unaligned`; capped compartment leaves report `stop=scan`,
    /// `joins=unaligned`, and `fidelity=estimate`; search-offloaded SQLite
    /// runners fall back to prefix (422 under strict).
    #[tokio::test]
    async fn library_cohort_non_compartment_capped_leaf_and_offloaded_strict_422() {
        let (server, backend) = create_server_with(|c| {
            c.sof_peek_max_resources = 2;
        })
        .await;
        let tenant = test_tenant();
        for i in 0..2 {
            backend
                .create(
                    &tenant,
                    "Patient",
                    json!({"resourceType": "Patient", "id": format!("p-{i:02}"), "gender": "female"}),
                    FhirVersion::R4,
                )
                .await
                .unwrap();
        }
        // 4 Observations for p-00 (> max_resources=2 -> compartment leaf capped!).
        for i in 0..4 {
            backend
                .create(
                    &tenant,
                    "Observation",
                    json!({
                        "resourceType": "Observation",
                        "id": format!("o-{i:02}"),
                        "status": "final",
                        "subject": {"reference": "Patient/p-00"},
                        "code": {"coding": [{"system": "http://loinc.org", "code": "8302-2"}]}
                    }),
                    FhirVersion::R4,
                )
                .await
                .unwrap();
        }
        backend
            .create(
                &tenant,
                "Organization",
                json!({"resourceType": "Organization", "id": "org-01", "name": "Acme"}),
                FhirVersion::R4,
            )
            .await
            .unwrap();

        let pt_vd = titled_patient_view();
        let obs_vd = titled_obs_view();
        let org_vd = titled_org_view();

        // 1. Non-compartment-only query -> prefix (lenient) and 422 (strict).
        let org_body = inline_lib_body(
            "SELECT count(*) AS n FROM orgs",
            &[("orgs", org_vd.clone())],
            "json",
            Some(10),
        );
        let org_lenient = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek=cohort, wait=5"))
            .json(&org_body)
            .await;
        org_lenient.assert_status(StatusCode::OK);
        assert_eq!(
            org_lenient.header("preference-applied").to_str().unwrap(),
            "peek=prefix, wait=5"
        );
        let org_strict = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                PREFER,
                HeaderValue::from_static("peek=cohort, handling=strict, wait=5"),
            )
            .json(&org_body)
            .await;
        org_strict.assert_status(StatusCode::UNPROCESSABLE_ENTITY);

        // 2. Mixed Patient + non-compartment Organization under server-picked cohort -> joins=unaligned.
        let mixed_body = inline_lib_body(
            "SELECT p.patient_id, g.org_id FROM pts p CROSS JOIN orgs g",
            &[("pts", pt_vd.clone()), ("orgs", org_vd)],
            "json",
            Some(10),
        );
        let mixed_resp = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek=cohort, wait=5"))
            .json(&mixed_body)
            .await;
        mixed_resp.assert_status(StatusCode::OK);
        let md = parse_rfc8941_dict(mixed_resp.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(md.get("basis").map(String::as_str), Some("cohort"));
        assert_eq!(md.get("joins").map(String::as_str), Some("unaligned"));

        // 3. Capped compartment leaf (`Observation` capped at 2 < 4) -> stop=scan, joins=unaligned, fidelity=estimate.
        let capped_body = inline_lib_body(
            "SELECT p.patient_id, o.obs_id FROM pts p INNER JOIN obs o ON p.patient_id = o.patient_id",
            &[("pts", pt_vd.clone()), ("obs", obs_vd.clone())],
            "json",
            Some(100),
        );
        let capped_resp = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                PREFER,
                HeaderValue::from_static("peek=cohort; patients=2, wait=5"),
            )
            .json(&capped_body)
            .await;
        capped_resp.assert_status(StatusCode::OK);
        let cd = parse_rfc8941_dict(capped_resp.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(cd.get("basis").map(String::as_str), Some("cohort"));
        assert_eq!(cd.get("stop").map(String::as_str), Some("scan"));
        assert_eq!(cd.get("joins").map(String::as_str), Some("unaligned"));
        assert_eq!(cd.get("fidelity").map(String::as_str), Some("estimate"));
        assert_eq!(cd.get("complete").map(String::as_str), Some("?0"));

        // 4. Search-offloaded SQLite runner -> lenient falls back to prefix, strict -> 422.
        let off_backend = SqliteBackend::with_config(
            ":memory:",
            helios_persistence::backends::sqlite::SqliteBackendConfig {
                search_offloaded: true,
                ..Default::default()
            },
        )
        .unwrap();
        off_backend.init_schema().unwrap();
        let off_backend = Arc::new(off_backend);
        let off_runner = off_backend.sof_runner().unwrap();
        let mut off_config = ServerConfig::for_testing();
        off_config.request_timeout = 30;
        let off_state =
            helios_rest::AppState::new(off_backend, off_config).with_sof_runner(off_runner);
        let off_server =
            TestServer::new(helios_rest::routing::fhir_routes::create_routes(off_state)).unwrap();
        let off_lenient = off_server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek=cohort, wait=5"))
            .json(&capped_body)
            .await;
        off_lenient.assert_status(StatusCode::OK);
        assert_eq!(
            off_lenient.header("preference-applied").to_str().unwrap(),
            "peek=prefix, wait=5"
        );
        let off_strict = off_server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                PREFER,
                HeaderValue::from_static("peek=cohort, handling=strict, wait=5"),
            )
            .json(&capped_body)
            .await;
        off_strict.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    }

    /// Server-picked cohort checks Patient scope without auditing a refusal:
    /// - Without `Patient` read grant, bare `peek` / `peek=cohort` falls back
    ///   to prefix and succeeds (`200 OK`, `peek=prefix`), while `handling=strict`
    ///   returns `422`.
    /// - With `Patient` read grant, server-picked cohort runs (`peek=cohort`),
    ///   and the AuditEvent records `Patient` in `resource-type` plus
    ///   `peek-patients-requested`.
    #[tokio::test]
    async fn library_cohort_patient_scope_gate_and_audit_details() {
        let data_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data");
        let backend = SqliteBackend::with_config(
            ":memory:",
            helios_persistence::backends::sqlite::SqliteBackendConfig {
                data_dir: Some(data_dir),
                ..Default::default()
            },
        )
        .unwrap();
        backend.init_schema().unwrap();
        seed_patients_and_obs(&backend, 4).await;
        let sink = CollectorSink::default();
        let auth = Arc::new(AuthMiddlewareState {
            provider: Arc::new(StubProvider),
            config: Arc::new(AuthConfig::default()),
            audit_sink: Arc::new(sink.clone()),
            audit_source_observer: "Device/test".to_string(),
            audit_exclusion_filter: ExclusionFilter::new(vec![]),
            tenant_url_routing: false,
            sessions: None,
            public_base_url: "http://localhost:8080".to_string(),
            trusted_proxies: Default::default(),
        });
        let audit = Arc::new(AuditMiddlewareState {
            sink: Arc::new(sink.clone()),
            config: AuditConfig::default(),
            exclusion_filter: ExclusionFilter::new(Vec::new()),
        });
        let mut config = ServerConfig::for_testing();
        config.request_timeout = 30;
        config.sof_peek_max_patients = 3;
        let app = helios_rest::create_app_with_auth(
            backend,
            config,
            AuthConfig::default(),
            Some(auth),
            Some(audit),
        );
        let server = TestServer::new(app).unwrap();

        let obs_vd = titled_obs_view();
        let obs_agg = inline_lib_body(
            "SELECT count(*) AS n FROM obs",
            &[("obs", obs_vd)],
            "json",
            Some(10),
        );

        // 1. Token with Observation-only scope (no Patient) -> falls back to prefix!
        // B10: `peek-patients-requested` must be absent when cohort is NOT applied.
        let no_pat_lenient = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                AUTHORIZATION,
                HeaderValue::from_static("Bearer system/Observation.rs"),
            )
            .add_header(
                PREFER,
                HeaderValue::from_static("peek=cohort; patients=2, wait=5"),
            )
            .json(&obs_agg)
            .await;
        no_pat_lenient.assert_status(StatusCode::OK);
        assert_eq!(
            no_pat_lenient
                .header("preference-applied")
                .to_str()
                .unwrap(),
            "peek=prefix, wait=5"
        );
        let no_pat_events: Vec<Value> = sink
            .events
            .lock()
            .unwrap()
            .iter()
            .map(|e| serde_json::to_value(e).unwrap())
            .filter(|e| event_details(e, "audit-operation") == ["sql-run"])
            .collect();
        assert_eq!(no_pat_events.len(), 1);
        assert_eq!(
            event_details(&no_pat_events[0], "resource-type"),
            ["Observation"],
            "fallback to prefix must not add Patient to audited resource-type"
        );
        assert!(
            event_details(&no_pat_events[0], "peek-patients-requested").is_empty(),
            "fallback to prefix must omit peek-patients-requested"
        );

        // 2. Token without Patient + `peek=cohort, handling=strict` -> 422.
        let no_pat_strict = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                AUTHORIZATION,
                HeaderValue::from_static("Bearer system/Observation.rs"),
            )
            .add_header(
                PREFER,
                HeaderValue::from_static("peek=cohort, handling=strict, wait=5"),
            )
            .json(&obs_agg)
            .await;
        no_pat_strict.assert_status(StatusCode::UNPROCESSABLE_ENTITY);

        // 3. Token WITH Patient + Observation -> runs server-picked cohort,
        // and AuditEvent carries `Patient` + clamped `peek-patients-requested`
        // (default `PEEK_DEFAULT_PATIENTS = 50` clamped to `sof_peek_max_patients = 3`, B10).
        sink.events.lock().unwrap().clear();
        let with_pat = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                AUTHORIZATION,
                HeaderValue::from_static("Bearer system/Observation.rs system/Patient.rs"),
            )
            .add_header(PREFER, HeaderValue::from_static("peek=cohort, wait=5"))
            .json(&obs_agg)
            .await;
        with_pat.assert_status(StatusCode::OK);
        assert_eq!(
            with_pat.header("preference-applied").to_str().unwrap(),
            "peek=cohort, wait=5"
        );
        let pat_events: Vec<Value> = sink
            .events
            .lock()
            .unwrap()
            .iter()
            .map(|e| serde_json::to_value(e).unwrap())
            .filter(|e| event_details(e, "audit-operation") == ["sql-run"])
            .collect();
        assert_eq!(pat_events.len(), 1);
        assert_eq!(
            event_details(&pat_events[0], "resource-type"),
            ["Observation", "Patient"]
        );
        assert_eq!(
            event_details(&pat_events[0], "peek-patients-requested"),
            ["3"],
            "peek-patients-requested must record the clamped applied K"
        );

        // 4. B10: Explicit prefix mode and caller-picked cohort both omit
        // `peek-patients-requested` even if the Prefer header sent `patients=`.
        sink.events.lock().unwrap().clear();
        let prefix_with_k = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                AUTHORIZATION,
                HeaderValue::from_static("Bearer system/Observation.rs system/Patient.rs"),
            )
            .add_header(
                PREFER,
                HeaderValue::from_static("peek=prefix; patients=2, wait=5"),
            )
            .json(&obs_agg)
            .await;
        prefix_with_k.assert_status(StatusCode::OK);
        let prefix_events: Vec<Value> = sink
            .events
            .lock()
            .unwrap()
            .iter()
            .map(|e| serde_json::to_value(e).unwrap())
            .filter(|e| event_details(e, "audit-operation") == ["sql-run"])
            .collect();
        assert_eq!(prefix_events.len(), 1);
        assert!(event_details(&prefix_events[0], "peek-patients-requested").is_empty());

        sink.events.lock().unwrap().clear();
        let mut caller_with_k_body = obs_agg.clone();
        caller_with_k_body["parameter"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name": "patient", "valueReference": {"reference": "Patient/p-0000"}}));
        let caller_with_k = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                AUTHORIZATION,
                HeaderValue::from_static("Bearer system/Observation.rs system/Patient.rs"),
            )
            .add_header(
                PREFER,
                HeaderValue::from_static("peek=cohort; patients=2, wait=5"),
            )
            .json(&caller_with_k_body)
            .await;
        caller_with_k.assert_status(StatusCode::OK);
        let caller_events: Vec<Value> = sink
            .events
            .lock()
            .unwrap()
            .iter()
            .map(|e| serde_json::to_value(e).unwrap())
            .filter(|e| event_details(e, "audit-operation") == ["sql-run"])
            .collect();
        assert_eq!(caller_events.len(), 1);
        assert!(event_details(&caller_events[0], "peek-patients-requested").is_empty());
    }

    /// If `cohort_resource_ids` times out (`SofError::Timeout`), cohort peek
    /// falls back to OneShot prefix with remaining budget (`basis=prefix` or
    /// `basis=all`, `Preference-Applied: peek=prefix`).
    #[tokio::test]
    async fn library_cohort_id_lookup_timeout_falls_back_to_prefix() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct TimeoutCohortRunner {
            inner: Arc<dyn SofRunner>,
            cohort_calls: Arc<AtomicUsize>,
        }
        #[async_trait]
        impl SofRunner for TimeoutCohortRunner {
            fn runner_name(&self) -> &'static str {
                "timeout-cohort-mock"
            }
            fn with_statement_timeout(&self, budget: Duration) -> Option<Arc<dyn SofRunner>> {
                let inner = self
                    .inner
                    .with_statement_timeout(budget)
                    .unwrap_or_else(|| Arc::clone(&self.inner));
                Some(Arc::new(TimeoutCohortRunner {
                    inner,
                    cohort_calls: Arc::clone(&self.cohort_calls),
                }))
            }
            fn supports_slices(&self) -> bool {
                true
            }
            fn supports_cohort(&self) -> bool {
                true
            }
            async fn load_live_groups(
                &self,
                tenant: &TenantContext,
                stored_version: Option<FhirVersion>,
                group_refs: &[String],
            ) -> Result<Vec<Value>, SofError> {
                self.inner
                    .load_live_groups(tenant, stored_version, group_refs)
                    .await
            }
            async fn peek_page_bound(
                &self,
                tenant: &TenantContext,
                resource_type: &str,
                after: &str,
                max_resources: usize,
            ) -> Result<helios_persistence::core::sof_runner::PageBound, SofError> {
                self.inner
                    .peek_page_bound(tenant, resource_type, after, max_resources)
                    .await
            }
            async fn cohort_resource_ids(
                &self,
                _tenant: &TenantContext,
                _fhir_version: FhirVersion,
                _resource_type: &str,
                _source: helios_persistence::core::sof_runner::CohortSource<'_>,
                _cap: usize,
            ) -> Result<Option<(Vec<String>, bool)>, SofError> {
                self.cohort_calls.fetch_add(1, Ordering::SeqCst);
                Err(SofError::Timeout("simulated cohort lookup timeout".into()))
            }
            fn native_sql_dialect(&self) -> Option<helios_sof::NativeDialect> {
                self.inner.native_sql_dialect()
            }
            async fn run_sql_query(
                &self,
                tenant: &TenantContext,
                query: helios_persistence::core::sof_runner::NativeSqlQuery,
            ) -> Result<helios_sof::QueryResult, helios_sof::sqlquery::SqlQueryError> {
                self.inner.run_sql_query(tenant, query).await
            }
            async fn run_view(
                &self,
                tenant: &TenantContext,
                view_definition: Value,
                filters: ViewFilters,
            ) -> Result<RowStream, SofError> {
                self.inner.run_view(tenant, view_definition, filters).await
            }
        }

        let backend = SqliteBackend::with_config(":memory:", Default::default()).unwrap();
        backend.init_schema().unwrap();
        let backend = Arc::new(backend);
        seed_patients_and_obs(&backend, 10).await;
        let inner = backend.sof_runner().unwrap();
        let cohort_calls = Arc::new(AtomicUsize::new(0));
        let mut config = ServerConfig::for_testing();
        config.request_timeout = 30;
        config.sof_peek_max_resources = 4;
        config.sof_peek_first_page_size = Some(4);
        let state = helios_rest::AppState::new(backend, config).with_sof_runner(Arc::new(
            TimeoutCohortRunner {
                inner,
                cohort_calls: Arc::clone(&cohort_calls),
            },
        ));
        let server =
            TestServer::new(helios_rest::routing::fhir_routes::create_routes(state)).unwrap();

        let body = inline_lib_body(
            "SELECT p.patient_id, o.obs_id FROM pts p INNER JOIN obs o ON p.patient_id = o.patient_id",
            &[("pts", titled_patient_view()), ("obs", titled_obs_view())],
            "json",
            Some(100),
        );
        let resp = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek=cohort, wait=5"))
            .json(&body)
            .await;
        resp.assert_status(StatusCode::OK);
        assert!(
            cohort_calls.load(Ordering::SeqCst) >= 1,
            "TimeoutCohortRunner::cohort_resource_ids must actually be invoked before fallback"
        );
        assert_eq!(
            resp.header("preference-applied").to_str().unwrap(),
            "peek=prefix, wait=5"
        );
        let dict = parse_rfc8941_dict(resp.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(dict.get("basis").map(String::as_str), Some("prefix"));
        assert_eq!(dict.get("stop").map(String::as_str), Some("scan"));
        assert!(!dict.contains_key("patients"));
    }

    /// B1: A deleted caller Group yields empty-group semantics (`patients=0`,
    /// empty-input aggregate row `[0]`, `complete=?1, fidelity=exact`), and
    /// `group=<deleted>` + `patient=<p>` still returns `<p>`'s rows.
    #[tokio::test]
    async fn library_cohort_deleted_group_gives_empty_semantics_and_unions_with_explicit_patient() {
        let (server, backend) = create_server_with(|_| {}).await;
        seed_patients_and_obs(&backend, 4).await;
        let tenant = test_tenant();

        backend
            .create(
                &tenant,
                "Group",
                json!({
                    "resourceType": "Group",
                    "id": "g-del",
                    "type": "person",
                    "actual": true,
                    "member": [{"entity": {"reference": "Patient/p-0001"}}]
                }),
                FhirVersion::R4,
            )
            .await
            .unwrap();
        backend.delete(&tenant, "Group", "g-del").await.unwrap();

        let pt_vd = titled_patient_view();
        let obs_vd = titled_obs_view();

        // 1. Deleted Group alone -> empty-group semantics (`patients=0`, `[0]`, complete=?1, exact).
        let mut del_only = inline_lib_body(
            "SELECT count(*) AS n FROM obs",
            &[("obs", obs_vd.clone())],
            "json",
            Some(10),
        );
        del_only["parameter"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name": "group", "valueReference": {"reference": "Group/g-del"}}));
        let resp_only = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek=cohort, wait=5"))
            .json(&del_only)
            .await;
        resp_only.assert_status(StatusCode::OK);
        let d_only = parse_rfc8941_dict(resp_only.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(d_only.get("basis").map(String::as_str), Some("cohort"));
        assert_eq!(d_only.get("patients").map(String::as_str), Some("0"));
        assert_eq!(d_only.get("complete").map(String::as_str), Some("?1"));
        assert_eq!(d_only.get("fidelity").map(String::as_str), Some("exact"));
        let rows_only: Vec<Value> = serde_json::from_str(&resp_only.text()).unwrap();
        assert_eq!(rows_only, vec![json!({"n": 0})]);

        // 2. Deleted Group + explicit `patient=Patient/p-0002` -> returns p-0002's rows only.
        let mut del_plus_pat = inline_lib_body(
            "SELECT p.patient_id, o.obs_id FROM pts p INNER JOIN obs o ON p.patient_id = o.patient_id",
            &[("pts", pt_vd), ("obs", obs_vd)],
            "json",
            Some(10),
        );
        del_plus_pat["parameter"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name": "group", "valueReference": {"reference": "Group/g-del"}}));
        del_plus_pat["parameter"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name": "patient", "valueReference": {"reference": "Patient/p-0002"}}));
        let resp_union = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek=cohort, wait=5"))
            .json(&del_plus_pat)
            .await;
        resp_union.assert_status(StatusCode::OK);
        let d_union = parse_rfc8941_dict(resp_union.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(d_union.get("basis").map(String::as_str), Some("cohort"));
        assert_eq!(d_union.get("patients").map(String::as_str), Some("1"));
        assert_eq!(d_union.get("complete").map(String::as_str), Some("?1"));
        assert_eq!(d_union.get("fidelity").map(String::as_str), Some("exact"));
        let rows_union: Vec<Value> = serde_json::from_str(&resp_union.text()).unwrap();
        assert_eq!(
            rows_union,
            vec![json!({"patient_id": "p-0002", "obs_id": "o-0002"})]
        );

        // 3. C9: Capped variant of deleted Group + explicit patient (forces
        // the sliced `ViewSlice::Ids` + kept caller filter B4 path):
        // `max_resources = 1` with 2 Observations on p-0002 -> `stop=scan`,
        // `complete=?0`, `fidelity=estimate`, returning only p-0002's capped
        // Observation and never p-0001 from deleted `g-del`.
        let (capped_server, capped_backend) = create_server_with(|c| {
            c.sof_peek_max_resources = 1;
        })
        .await;
        seed_patients_and_obs(&capped_backend, 4).await;
        capped_backend
            .create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": "o-0002-extra",
                    "status": "final",
                    "subject": {"reference": "Patient/p-0002"},
                    "code": {"coding": [{"system": "http://loinc.org", "code": "8302-2"}]}
                }),
                FhirVersion::R4,
            )
            .await
            .unwrap();
        capped_backend
            .create(
                &tenant,
                "Group",
                json!({
                    "resourceType": "Group",
                    "id": "g-del",
                    "type": "person",
                    "actual": true,
                    "member": [{"entity": {"reference": "Patient/p-0001"}}]
                }),
                FhirVersion::R4,
            )
            .await
            .unwrap();
        capped_backend
            .delete(&tenant, "Group", "g-del")
            .await
            .unwrap();

        let resp_capped = capped_server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek=cohort, wait=5"))
            .json(&del_plus_pat)
            .await;
        resp_capped.assert_status(StatusCode::OK);
        let d_cap = parse_rfc8941_dict(resp_capped.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(d_cap.get("basis").map(String::as_str), Some("cohort"));
        assert_eq!(d_cap.get("patients").map(String::as_str), Some("1"));
        assert_eq!(d_cap.get("stop").map(String::as_str), Some("scan"));
        assert_eq!(d_cap.get("complete").map(String::as_str), Some("?0"));
        assert_eq!(d_cap.get("fidelity").map(String::as_str), Some("estimate"));
        let rows_cap: Vec<Value> = serde_json::from_str(&resp_capped.text()).unwrap();
        assert_eq!(
            rows_cap,
            vec![json!({"patient_id": "p-0002", "obs_id": "o-0002"})]
        );
    }

    /// B2: Caller references are normalized once using the exact same rule as
    /// `runtime.rs`. `patient=Patient/Patient/p-0001` must select exactly what
    /// the non-peek run selects — never stripping `Patient/` twice to match
    /// `Patient/p-0001`.
    #[tokio::test]
    async fn library_cohort_caller_reference_normalized_once_matches_non_peek() {
        let (server, backend) = create_server_with(|c| {
            // Keep max_resources small enough that both uncapped AND capped
            // paths exercise `cohort_resource_ids(CohortSource::Patients)`!
            c.sof_peek_max_resources = 1;
        })
        .await;
        seed_patients_and_obs(&backend, 3).await;
        let tenant = test_tenant();
        // Seed two Observations referencing literal `Patient/Patient/p-0001`
        // so single-normalization matches them (and hits leaf_cap = 1 so the
        // sliced path runs `ViewSlice::Ids` from `cohort_resource_ids`), while
        // `o-0001` (referencing `Patient/p-0001`) must NEVER match.
        for oid in ["o-nested-1", "o-nested-2"] {
            backend
                .create(
                    &tenant,
                    "Observation",
                    json!({
                        "resourceType": "Observation",
                        "id": oid,
                        "status": "final",
                        "subject": {"reference": "Patient/Patient/p-0001"},
                        "code": {"coding": [{"system": "http://loinc.org", "code": "8302-2"}]}
                    }),
                    FhirVersion::R4,
                )
                .await
                .unwrap();
        }

        let obs_vd = titled_obs_view();
        let mut body = inline_lib_body(
            "SELECT obs_id FROM obs ORDER BY obs_id",
            &[("obs", obs_vd)],
            "json",
            Some(10),
        );
        body["parameter"].as_array_mut().unwrap().push(
            json!({"name": "patient", "valueReference": {"reference": "Patient/Patient/p-0001"}}),
        );

        let non_peek = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .json(&body)
            .await;
        non_peek.assert_status(StatusCode::OK);
        let non_peek_rows: Vec<Value> = serde_json::from_str(&non_peek.text()).unwrap();
        assert_eq!(
            non_peek_rows,
            vec![
                json!({"obs_id": "o-nested-1"}),
                json!({"obs_id": "o-nested-2"}),
            ]
        );

        // Capped (max_resources=1): cohort_resource_ids must resolve
        // `o-nested-1` (NOT `o-0001` from double-stripping `Patient/`).
        let peek_capped = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek=cohort, wait=5"))
            .json(&body)
            .await;
        peek_capped.assert_status(StatusCode::OK);
        let capped_rows: Vec<Value> = serde_json::from_str(&peek_capped.text()).unwrap();
        assert_eq!(capped_rows, vec![json!({"obs_id": "o-nested-1"})]);

        // Uncapped server: peek rows equal non-peek rows exactly.
        let (server_full, backend_full) = create_server_with(|_| {}).await;
        seed_patients_and_obs(&backend_full, 3).await;
        for oid in ["o-nested-1", "o-nested-2"] {
            backend_full
                .create(
                    &tenant,
                    "Observation",
                    json!({
                        "resourceType": "Observation",
                        "id": oid,
                        "status": "final",
                        "subject": {"reference": "Patient/Patient/p-0001"},
                        "code": {"coding": [{"system": "http://loinc.org", "code": "8302-2"}]}
                    }),
                    FhirVersion::R4,
                )
                .await
                .unwrap();
        }
        let peek_full = server_full
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek=cohort, wait=5"))
            .json(&body)
            .await;
        peek_full.assert_status(StatusCode::OK);
        let peek_full_rows: Vec<Value> = serde_json::from_str(&peek_full.text()).unwrap();
        assert_eq!(peek_full_rows, non_peek_rows);
    }

    /// B9: When `build_plan` times out under `Prefer: peek=cohort, handling=strict`
    /// and the caller lacks a `Patient` read grant (a plan-independent reason
    /// cohort is unavailable), the handler returns `422 Unprocessable Entity`
    /// rather than a `200 stop=time` prefix receipt.
    #[tokio::test]
    async fn library_cohort_strict_build_plan_timeout_returns_422_without_patient_scope() {
        let mock = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(wiremock::ResponseTemplate::new(200).set_delay(Duration::from_secs(5)))
            .mount(&mock)
            .await;

        let backend = SqliteBackend::in_memory().unwrap();
        backend.init_schema().unwrap();
        let sink = CollectorSink::default();
        let auth = Arc::new(AuthMiddlewareState {
            provider: Arc::new(StubProvider),
            config: Arc::new(AuthConfig::default()),
            audit_sink: Arc::new(sink.clone()),
            audit_source_observer: "Device/test".to_string(),
            audit_exclusion_filter: ExclusionFilter::new(vec![]),
            tenant_url_routing: false,
            sessions: None,
            public_base_url: "http://localhost:8080".to_string(),
            trusted_proxies: Default::default(),
        });
        let audit = Arc::new(AuditMiddlewareState {
            sink: Arc::new(sink),
            config: AuditConfig::default(),
            exclusion_filter: ExclusionFilter::new(Vec::new()),
        });
        let mut config = ServerConfig::for_testing();
        config.terminology_server = Some(mock.uri());
        config.request_timeout = 30;
        let app = helios_rest::create_app_with_auth(
            backend,
            config,
            AuthConfig::default(),
            Some(auth),
            Some(audit),
        );
        let server = TestServer::new(app).unwrap();

        let lib = json!({
            "resourceType": "Library",
            "status": "active",
            "type": {"coding": [{"system": LIB_TYPE_SYSTEM, "code": "sql-query"}]},
            "relatedArtifact": [{
                "type": "depends-on",
                "label": "vs",
                "resource": "http://example.org/ValueSet/stalled-vs"
            }],
            "content": [{
                "contentType": "application/sql",
                "data": B64.encode(b"SELECT code FROM vs")
            }]
        });
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "subjectResource", "resource": lib},
                {"name": "_format", "valueCode": "json"},
                {"name": "_limit", "valueInteger": 10}
            ]
        });

        let resp = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                AUTHORIZATION,
                HeaderValue::from_static("Bearer system/Observation.rs system/ValueSet.rs"),
            )
            .add_header(
                PREFER,
                HeaderValue::from_static("peek=cohort, handling=strict, wait=1"),
            )
            .json(&body)
            .await;
        resp.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    }

    /// B11: Server-picked cohort with a capped `Patient` leaf (`patients=5`,
    /// `max_resources=2`) emits `stop=scan`, `fidelity=estimate`, `complete=?0`,
    /// and returns only the 2 capped Patient rows.
    #[tokio::test]
    async fn library_cohort_server_picked_capped_patient_leaf() {
        let (server, backend) = create_server_with(|c| {
            c.sof_peek_max_resources = 2;
        })
        .await;
        seed_patients_and_obs(&backend, 5).await;

        let body = inline_lib_body(
            "SELECT patient_id FROM pts ORDER BY patient_id",
            &[("pts", titled_patient_view())],
            "json",
            Some(100),
        );
        let resp = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                PREFER,
                HeaderValue::from_static("peek=cohort; patients=5, wait=5"),
            )
            .json(&body)
            .await;
        resp.assert_status(StatusCode::OK);
        let dict = parse_rfc8941_dict(resp.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(dict.get("basis").map(String::as_str), Some("cohort"));
        assert_eq!(dict.get("stop").map(String::as_str), Some("scan"));
        assert_eq!(dict.get("fidelity").map(String::as_str), Some("estimate"));
        assert_eq!(dict.get("complete").map(String::as_str), Some("?0"));
        assert_eq!(dict.get("rows").map(String::as_str), Some("2"));
        let rows: Vec<Value> = serde_json::from_str(&resp.text()).unwrap();
        assert_eq!(
            rows,
            vec![
                json!({"patient_id": "p-0000"}),
                json!({"patient_id": "p-0001"}),
            ]
        );
    }

    /// B14: A caller cohort over an aggregate (`SELECT count(*) AS n FROM obs`)
    /// read completely executes the ordinary filtered statement and emits
    /// `complete=?1, fidelity=exact` with rows equal to the non-peek run.
    #[tokio::test]
    async fn library_cohort_caller_aggregate_complete_reports_exact_and_matches_non_peek() {
        let (server, backend) = create_server_with(|_| {}).await;
        seed_patients_and_obs(&backend, 4).await;
        let tenant = test_tenant();
        // Add 2 extra Observations for p-0001 so the aggregate count is 3 (non-trivial).
        for oid in ["o-extra-1", "o-extra-2"] {
            backend
                .create(
                    &tenant,
                    "Observation",
                    json!({
                        "resourceType": "Observation",
                        "id": oid,
                        "status": "final",
                        "subject": {"reference": "Patient/p-0001"},
                        "code": {"coding": [{"system": "http://loinc.org", "code": "8302-2"}]}
                    }),
                    FhirVersion::R4,
                )
                .await
                .unwrap();
        }

        let mut body = inline_lib_body(
            "SELECT count(*) AS n FROM obs",
            &[("obs", titled_obs_view())],
            "json",
            Some(10),
        );
        body["parameter"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name": "patient", "valueReference": {"reference": "Patient/p-0001"}}));

        let non_peek = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .json(&body)
            .await;
        non_peek.assert_status(StatusCode::OK);
        let expected_rows: Vec<Value> = serde_json::from_str(&non_peek.text()).unwrap();
        assert_eq!(expected_rows, vec![json!({"n": 3})]);

        let peek_resp = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek=cohort, wait=5"))
            .json(&body)
            .await;
        peek_resp.assert_status(StatusCode::OK);
        assert_eq!(
            peek_resp.header("preference-applied").to_str().unwrap(),
            "peek=cohort, wait=5"
        );
        let dict = parse_rfc8941_dict(peek_resp.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(dict.get("basis").map(String::as_str), Some("cohort"));
        assert_eq!(dict.get("patients").map(String::as_str), Some("1"));
        assert_eq!(dict.get("stop").map(String::as_str), Some("end"));
        assert_eq!(dict.get("complete").map(String::as_str), Some("?1"));
        assert_eq!(dict.get("fidelity").map(String::as_str), Some("exact"));
        let peek_rows: Vec<Value> = serde_json::from_str(&peek_resp.text()).unwrap();
        assert_eq!(peek_rows, expected_rows);
    }

    /// S6: Stored `subjectReference` lookup runs under the shared `Prefer: peek`
    /// deadline and returns `200 OK` with `stop=time, rows=0` within
    /// `wait + 0.5 s` when storage stalls.
    #[tokio::test]
    async fn stored_subject_reference_lookup_stalling_returns_200_stop_time_within_wait() {
        use axum::{Router, routing::post};
        use helios_persistence::core::search::{SearchProvider, SearchResult};
        use helios_persistence::core::{Backend, BackendCapability, BackendKind};
        use helios_persistence::error::{BackendError, StorageResult};
        use helios_persistence::types::{SearchQuery, StoredResource};

        #[derive(Debug)]
        struct SlowSubjectStorage {
            inner: Arc<SqliteBackend>,
        }
        #[async_trait]
        impl Backend for SlowSubjectStorage {
            type Connection = <SqliteBackend as Backend>::Connection;

            fn kind(&self) -> BackendKind {
                self.inner.kind()
            }
            fn name(&self) -> &'static str {
                "slow-subject-storage"
            }
            fn capabilities(&self) -> Vec<BackendCapability> {
                self.inner.capabilities()
            }
            fn supports(&self, capability: BackendCapability) -> bool {
                self.inner.supports(capability)
            }
            async fn acquire(&self) -> Result<Self::Connection, BackendError> {
                self.inner.acquire().await
            }
            async fn release(&self, conn: Self::Connection) {
                self.inner.release(conn).await
            }
            async fn health_check(&self) -> Result<(), BackendError> {
                self.inner.health_check().await
            }
            async fn initialize(&self) -> Result<(), BackendError> {
                self.inner.initialize().await
            }
            async fn migrate(&self) -> Result<(), BackendError> {
                self.inner.migrate().await
            }
        }
        #[async_trait]
        impl ResourceStorage for SlowSubjectStorage {
            fn backend_name(&self) -> &'static str {
                "slow-subject-storage"
            }
            fn sof_runner(&self) -> Option<Arc<dyn SofRunner>> {
                self.inner.sof_runner()
            }
            async fn create(
                &self,
                tenant: &TenantContext,
                resource_type: &str,
                resource: Value,
                fhir_version: FhirVersion,
            ) -> StorageResult<StoredResource> {
                self.inner
                    .create(tenant, resource_type, resource, fhir_version)
                    .await
            }
            async fn create_or_update(
                &self,
                tenant: &TenantContext,
                resource_type: &str,
                id: &str,
                resource: Value,
                fhir_version: FhirVersion,
            ) -> StorageResult<(StoredResource, bool)> {
                self.inner
                    .create_or_update(tenant, resource_type, id, resource, fhir_version)
                    .await
            }
            async fn read(
                &self,
                tenant: &TenantContext,
                resource_type: &str,
                id: &str,
            ) -> StorageResult<Option<StoredResource>> {
                if resource_type == "Library" {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
                self.inner.read(tenant, resource_type, id).await
            }
            async fn update(
                &self,
                tenant: &TenantContext,
                current: &StoredResource,
                resource: Value,
            ) -> StorageResult<StoredResource> {
                self.inner.update(tenant, current, resource).await
            }
            async fn delete(
                &self,
                tenant: &TenantContext,
                resource_type: &str,
                id: &str,
            ) -> StorageResult<()> {
                self.inner.delete(tenant, resource_type, id).await
            }
            async fn count(
                &self,
                tenant: &TenantContext,
                resource_type: Option<&str>,
            ) -> StorageResult<u64> {
                self.inner.count(tenant, resource_type).await
            }
        }
        #[async_trait]
        impl SearchProvider for SlowSubjectStorage {
            async fn search(
                &self,
                tenant: &TenantContext,
                query: &SearchQuery,
            ) -> StorageResult<SearchResult> {
                self.inner.search(tenant, query).await
            }
            async fn search_count(
                &self,
                tenant: &TenantContext,
                query: &SearchQuery,
            ) -> StorageResult<u64> {
                self.inner.search_count(tenant, query).await
            }
            fn search_param_registry(
                &self,
                tenant: &TenantContext,
            ) -> Arc<parking_lot::RwLock<helios_fhir::search::SearchParameterRegistry>>
            {
                self.inner.search_param_registry(tenant)
            }
        }

        let inner = Arc::new(SqliteBackend::in_memory().unwrap());
        inner.init_schema().unwrap();
        let runner = inner.sof_runner().unwrap();
        let storage = Arc::new(SlowSubjectStorage { inner });
        let mut config = ServerConfig::for_testing();
        config.request_timeout = 30;
        let state = helios_rest::AppState::new(storage, config).with_sof_runner(runner);
        let router = Router::new()
            .route(
                "/$sql-run",
                post(helios_rest::handlers::sof::sql_run_handler::<SlowSubjectStorage>),
            )
            .with_state(state);
        let server = TestServer::new(router).unwrap();

        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "subjectReference", "valueReference": {"reference": "Library/slow-lib"}},
                {"name": "_format", "valueCode": "json"}
            ]
        });
        let started = Instant::now();
        let resp = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek, wait=1"))
            .json(&body)
            .await;
        let elapsed = started.elapsed();

        resp.assert_status(StatusCode::OK);
        assert!(
            elapsed <= Duration::from_millis(1500),
            "stalled stored subject lookup must answer within wait + 0.5 s, took {elapsed:?}"
        );
        let dict = parse_rfc8941_dict(resp.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(dict.get("complete").map(String::as_str), Some("?0"));
        assert_eq!(dict.get("stop").map(String::as_str), Some("time"));
        assert_eq!(dict.get("basis").map(String::as_str), Some("prefix"));
        assert_eq!(dict.get("rows").map(String::as_str), Some("0"));
        assert_eq!(
            resp.header("preference-applied").to_str().unwrap(),
            "peek=prefix, wait=1"
        );
        assert!(
            resp.header("vary")
                .to_str()
                .unwrap()
                .to_ascii_lowercase()
                .contains("prefer")
        );
    }

    /// S7: Cheap request checks (`bind_supplied_params`, `check_max_nodes`, and
    /// scopes for already-known inline `context` ViewDefinitions) run before
    /// `build_plan`, so bad requests get the same 400/403/422 even when graph
    /// resolution would otherwise stall under `Prefer: peek`.
    #[tokio::test]
    async fn library_peek_rejects_bad_params_max_nodes_and_forbidden_context_before_slow_build_plan()
     {
        let mock = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(wiremock::ResponseTemplate::new(200).set_delay(Duration::from_secs(5)))
            .mount(&mock)
            .await;

        let data_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data");
        let backend = SqliteBackend::with_config(
            ":memory:",
            helios_persistence::backends::sqlite::SqliteBackendConfig {
                data_dir: Some(data_dir),
                ..Default::default()
            },
        )
        .unwrap();
        backend.init_schema().unwrap();
        let sink = CollectorSink::default();
        let auth = Arc::new(AuthMiddlewareState {
            provider: Arc::new(StubProvider),
            config: Arc::new(AuthConfig::default()),
            audit_sink: Arc::new(sink.clone()),
            audit_source_observer: "Device/test".to_string(),
            audit_exclusion_filter: ExclusionFilter::new(vec![]),
            tenant_url_routing: false,
            sessions: None,
            public_base_url: "http://localhost:8080".to_string(),
            trusted_proxies: Default::default(),
        });
        let audit = Arc::new(AuditMiddlewareState {
            sink: Arc::new(sink.clone()),
            config: AuditConfig::default(),
            exclusion_filter: ExclusionFilter::new(Vec::new()),
        });
        let mut config = ServerConfig::for_testing();
        config.terminology_server = Some(mock.uri());
        config.request_timeout = 30;
        config.sof_sqlquery_max_vds = 2;
        // Pre-seed a stored Observation ViewDefinition at `shadowed_url` so 3d
        // verifies server-first shadowing on build_plan timeout.
        let shadowed_url = "http://example.org/ViewDefinition/h4b-shadowed-pt";
        backend
            .create(
                &test_tenant(),
                "ViewDefinition",
                json!({
                    "resourceType": "ViewDefinition",
                    "url": shadowed_url,
                    "name": "shadowed_obs",
                    "status": "active",
                    "resource": "Observation",
                    "select": [{
                        "column": [{"name": "obs_id", "path": "id", "type": "id"}]
                    }]
                }),
                FhirVersion::R4,
            )
            .await
            .unwrap();
        let app = helios_rest::create_app_with_auth(
            backend,
            config,
            AuthConfig::default(),
            Some(auth),
            Some(audit),
        );
        let server = TestServer::new(app).unwrap();

        // 1. Missing required Library.parameter -> 400 before stalled terminology fetch.
        let lib_missing_param = json!({
            "resourceType": "Library",
            "status": "active",
            "type": {"coding": [{"system": LIB_TYPE_SYSTEM, "code": "sql-query"}]},
            "parameter": [{"name": "min_age", "use": "in", "min": 1, "max": "1", "type": "integer"}],
            "relatedArtifact": [{
                "type": "depends-on",
                "label": "vs",
                "resource": "http://example.org/ValueSet/stalled-vs"
            }],
            "content": [{"contentType": "application/sql", "data": B64.encode(b"SELECT code FROM vs WHERE :min_age > 0")}]
        });
        let body_missing_param = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "subjectResource", "resource": lib_missing_param},
                {"name": "_format", "valueCode": "json"}
            ]
        });
        let started = Instant::now();
        let resp_param = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                AUTHORIZATION,
                HeaderValue::from_static("Bearer system/*.rs"),
            )
            .add_header(PREFER, HeaderValue::from_static("peek, wait=1"))
            .json(&body_missing_param)
            .await;
        resp_param.assert_status(StatusCode::BAD_REQUEST);
        assert!(started.elapsed() < Duration::from_millis(500));

        // 2. Direct distinct depends-on targets > sof_sqlquery_max_vds (2) -> 422 before stall.
        let lib_too_many = json!({
            "resourceType": "Library",
            "status": "active",
            "type": {"coding": [{"system": LIB_TYPE_SYSTEM, "code": "sql-query"}]},
            "relatedArtifact": [
                {"type": "depends-on", "label": "vs1", "resource": "http://example.org/ValueSet/s1"},
                {"type": "depends-on", "label": "vs2", "resource": "http://example.org/ValueSet/s2"},
                {"type": "depends-on", "label": "vs3", "resource": "http://example.org/ValueSet/s3"}
            ],
            "content": [{"contentType": "application/sql", "data": B64.encode(b"SELECT code FROM vs1")}]
        });
        let body_too_many = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "subjectResource", "resource": lib_too_many},
                {"name": "_format", "valueCode": "json"}
            ]
        });
        let started = Instant::now();
        let resp_many = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                AUTHORIZATION,
                HeaderValue::from_static("Bearer system/*.rs"),
            )
            .add_header(PREFER, HeaderValue::from_static("peek, wait=1"))
            .json(&body_too_many)
            .await;
        resp_many.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        assert!(started.elapsed() < Duration::from_millis(500));

        // 3a. C6: Pre-stall authorization — token lacking ValueSet/ConceptMap
        // scope is refused BEFORE stalling on the 5 s mock (`wait=2`, must
        // fail in < 500 ms so it fails if authorization ran only after timeout).
        let lib_stalled_vs = json!({
            "resourceType": "Library",
            "status": "active",
            "type": {"coding": [{"system": LIB_TYPE_SYSTEM, "code": "sql-query"}]},
            "relatedArtifact": [{
                "type": "depends-on",
                "label": "vs",
                "resource": "http://example.org/ValueSet/stalled-vs"
            }],
            "content": [{"contentType": "application/sql", "data": B64.encode(b"SELECT code FROM vs")}]
        });
        let body_stalled_vs = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "subjectResource", "resource": lib_stalled_vs},
                {"name": "_format", "valueCode": "json"}
            ]
        });
        let started = Instant::now();
        let resp_pre_stall = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                AUTHORIZATION,
                HeaderValue::from_static("Bearer system/Observation.rs"),
            )
            .add_header(PREFER, HeaderValue::from_static("peek, wait=2"))
            .json(&body_stalled_vs)
            .await;
        resp_pre_stall.assert_status(StatusCode::FORBIDDEN);
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "pre-stall authorization must not wait for the 2 s timeout, took {:?}",
            started.elapsed()
        );

        // 3b. C6 (Option 1): Build-timeout branch authorizes ONLY dependency
        // types already resolved and verified before the timeout:
        // - `pts` listed BEFORE stalled `vs` -> `pts` (`Patient`) is verified
        //   before timeout, so timeout branch audits `Patient` and returns 403.
        sink.events.lock().unwrap().clear();
        let pt_vd = titled_patient_view();
        let lib_verified_first = json!({
            "resourceType": "Library",
            "status": "active",
            "type": {"coding": [{"system": LIB_TYPE_SYSTEM, "code": "sql-query"}]},
            "relatedArtifact": [
                {"type": "depends-on", "label": "pts", "resource": pt_vd["url"]},
                {"type": "depends-on", "label": "vs", "resource": "http://example.org/ValueSet/stalled-vs"}
            ],
            "content": [{"contentType": "application/sql", "data": B64.encode(b"SELECT p.patient_id FROM pts p JOIN vs ON p.gender = vs.code")}]
        });
        let body_verified_first = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "subjectResource", "resource": lib_verified_first},
                {"name": "context", "resource": pt_vd.clone()},
                {"name": "_format", "valueCode": "json"}
            ]
        });
        let resp_forb = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                AUTHORIZATION,
                HeaderValue::from_static("Bearer system/ValueSet.rs"),
            )
            .add_header(PREFER, HeaderValue::from_static("peek, wait=1"))
            .json(&body_verified_first)
            .await;
        resp_forb.assert_status(StatusCode::FORBIDDEN);
        let forb_events: Vec<Value> = sink
            .events
            .lock()
            .unwrap()
            .iter()
            .map(|e| serde_json::to_value(e).unwrap())
            .filter(|e| event_details(e, "audit-operation") == ["sql-run"])
            .collect();
        assert_eq!(forb_events.len(), 1);
        assert_eq!(forb_events[0]["outcome"], json!("8"));
        assert_eq!(event_details(&forb_events[0], "resource-type"), ["Patient"]);

        // 3c. C6: When `vs` stalls BEFORE `pts` is resolved, `pts` was NOT
        // verified before timeout, so the timeout branch does NOT infer
        // `Patient` from inline `context`; it returns 200 stop=time with an
        // empty audited `resource-type` list.
        sink.events.lock().unwrap().clear();
        let lib_unverified_second = json!({
            "resourceType": "Library",
            "status": "active",
            "type": {"coding": [{"system": LIB_TYPE_SYSTEM, "code": "sql-query"}]},
            "relatedArtifact": [
                {"type": "depends-on", "label": "vs", "resource": "http://example.org/ValueSet/stalled-vs"},
                {"type": "depends-on", "label": "pts", "resource": pt_vd["url"]}
            ],
            "content": [{"contentType": "application/sql", "data": B64.encode(b"SELECT p.patient_id FROM pts p JOIN vs ON p.gender = vs.code")}]
        });
        let body_unverified_second = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "subjectResource", "resource": lib_unverified_second},
                {"name": "context", "resource": pt_vd.clone()},
                {"name": "_format", "valueCode": "json"}
            ]
        });
        let resp_unverified = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                AUTHORIZATION,
                HeaderValue::from_static("Bearer system/ValueSet.rs"),
            )
            .add_header(PREFER, HeaderValue::from_static("peek, wait=1"))
            .json(&body_unverified_second)
            .await;
        resp_unverified.assert_status(StatusCode::OK);
        let uv_dict = parse_rfc8941_dict(resp_unverified.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(uv_dict.get("stop").map(String::as_str), Some("time"));
        let uv_events: Vec<Value> = sink
            .events
            .lock()
            .unwrap()
            .iter()
            .map(|e| serde_json::to_value(e).unwrap())
            .filter(|e| event_details(e, "audit-operation") == ["sql-run"])
            .collect();
        assert_eq!(uv_events.len(), 1);
        assert_eq!(uv_events[0]["outcome"], json!("0"));
        assert!(event_details(&uv_events[0], "resource-type").is_empty());

        // 3d. C6: Server-first shadowing verified on timeout — the pre-seeded
        // stored Observation ViewDefinition at `shadowed_url` shadows inline
        // Patient `context` at the same URL, so `build_plan` verifies
        // `Observation` (not `Patient`) before `vs` stalls and timeout returns
        // 200 stop=time.
        sink.events.lock().unwrap().clear();
        let mut inline_shadowed_pt = pt_vd.clone();
        inline_shadowed_pt["url"] = json!(shadowed_url);
        let lib_shadowed = json!({
            "resourceType": "Library",
            "status": "active",
            "type": {"coding": [{"system": LIB_TYPE_SYSTEM, "code": "sql-query"}]},
            "relatedArtifact": [
                {"type": "depends-on", "label": "pts", "resource": shadowed_url},
                {"type": "depends-on", "label": "vs", "resource": "http://example.org/ValueSet/stalled-vs"}
            ],
            "content": [{"contentType": "application/sql", "data": B64.encode(b"SELECT p.obs_id FROM pts p JOIN vs ON p.obs_id = vs.code")}]
        });
        let body_shadowed = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "subjectResource", "resource": lib_shadowed},
                {"name": "context", "resource": inline_shadowed_pt},
                {"name": "_format", "valueCode": "json"}
            ]
        });
        let resp_shadowed = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                AUTHORIZATION,
                HeaderValue::from_static("Bearer system/Observation.rs system/ValueSet.rs"),
            )
            .add_header(PREFER, HeaderValue::from_static("peek, wait=1"))
            .json(&body_shadowed)
            .await;
        resp_shadowed.assert_status(StatusCode::OK);
        let sh_events: Vec<Value> = sink
            .events
            .lock()
            .unwrap()
            .iter()
            .map(|e| serde_json::to_value(e).unwrap())
            .filter(|e| event_details(e, "audit-operation") == ["sql-run"])
            .collect();
        assert_eq!(sh_events.len(), 1);
        assert_eq!(
            event_details(&sh_events[0], "resource-type"),
            ["Observation"]
        );
    }

    /// C1 (contract v1.5): Plan-dependent shapes keep `complete=?1, fidelity=exact`
    /// on a whole read (`stop=end`, all input read), and emit `fidelity=estimate`
    /// (never `subset`) on partial reads (`ORDER BY … LIMIT`, `string_agg`,
    /// `row_number() OVER ()`).
    #[tokio::test]
    async fn library_peek_plan_dependent_whole_is_exact_and_partial_is_estimate() {
        // 1. Whole read: `SELECT * FROM pts LIMIT 10` over 4 patients -> complete=?1, exact.
        let (server_whole, backend_whole) = create_server_with(|_| {}).await;
        seed_patients_and_obs(&backend_whole, 4).await;
        let pt_vd = titled_patient_view();

        let whole_limit_body = inline_lib_body(
            "SELECT * FROM pts LIMIT 10",
            &[("pts", pt_vd.clone())],
            "json",
            Some(100),
        );
        let whole_resp = server_whole
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek=prefix, wait=5"))
            .json(&whole_limit_body)
            .await;
        whole_resp.assert_status(StatusCode::OK);
        let wd = parse_rfc8941_dict(whole_resp.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(wd.get("basis").map(String::as_str), Some("all"));
        assert_eq!(wd.get("stop").map(String::as_str), Some("end"));
        assert_eq!(wd.get("complete").map(String::as_str), Some("?1"));
        assert_eq!(wd.get("fidelity").map(String::as_str), Some("exact"));
        let whole_rows: Vec<Value> = serde_json::from_str(&whole_resp.text()).unwrap();
        assert_eq!(whole_rows.len(), 4);
        for row in &whole_rows {
            let pid = row["patient_id"].as_str().expect("patient_id string");
            assert!(
                matches!(pid, "p-0000" | "p-0001" | "p-0002" | "p-0003"),
                "unexpected patient_id {pid}"
            );
        }

        // 2. Partial reads (`max_resources = 2` over 5 patients):
        //    ORDER BY … LIMIT, string_agg, and window function all emit `estimate`.
        let (server_partial, backend_partial) = create_server_with(|c| {
            c.sof_peek_max_resources = 2;
            c.sof_peek_first_page_size = Some(2);
        })
        .await;
        seed_patients_and_obs(&backend_partial, 5).await;

        for (label, sql) in [
            (
                "order-by-limit",
                "SELECT patient_id FROM pts ORDER BY patient_id LIMIT 2",
            ),
            (
                "string-agg",
                "SELECT string_agg(patient_id, ',') AS ids FROM pts",
            ),
            (
                "window",
                "SELECT patient_id, row_number() OVER () AS rn FROM pts",
            ),
        ] {
            let body = inline_lib_body(sql, &[("pts", pt_vd.clone())], "json", Some(10));
            let resp = server_partial
                .post("/$sql-run")
                .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
                .add_header(PREFER, HeaderValue::from_static("peek=prefix, wait=5"))
                .json(&body)
                .await;
            resp.assert_status(StatusCode::OK);
            let d = parse_rfc8941_dict(resp.header("x-hfs-peek").to_str().unwrap());
            assert_eq!(
                d.get("complete").map(String::as_str),
                Some("?0"),
                "{label}: partial plan-dependent read must not claim complete=?1 ({d:?})"
            );
            assert_eq!(
                d.get("fidelity").map(String::as_str),
                Some("estimate"),
                "{label}: partial plan-dependent read must report fidelity=estimate ({d:?})"
            );
        }
    }

    /// C2: With `_format=fhir`, if any output column holds values of more than
    /// one JSON kind among non-nulls (e.g. decimal `2.5` vs integer `1`),
    /// `complete` is withheld (`?0`) while `fidelity` stays unchanged (`exact`),
    /// and `Parameters.meta.tag` carries `SUBSETTED`.
    #[tokio::test]
    async fn library_peek_fhir_format_withholds_complete_on_mixed_json_column_kinds() {
        let (server, backend) = create_server_with(|_| {}).await;
        seed_patients_and_obs(&backend, 1).await;
        let pt_vd = titled_patient_view();

        let sql = "SELECT 2.5 AS v FROM pts UNION ALL SELECT 1 AS v FROM pts";

        // `_format=fhir` -> complete=?0, fidelity=exact, SUBSETTED tag present.
        let fhir_body = inline_lib_body(sql, &[("pts", pt_vd.clone())], "fhir", Some(10));
        let fhir_resp = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek=prefix, wait=5"))
            .json(&fhir_body)
            .await;
        fhir_resp.assert_status(StatusCode::OK);
        let fd = parse_rfc8941_dict(fhir_resp.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(fd.get("basis").map(String::as_str), Some("all"));
        assert_eq!(fd.get("stop").map(String::as_str), Some("end"));
        assert_eq!(fd.get("complete").map(String::as_str), Some("?0"));
        assert_eq!(fd.get("fidelity").map(String::as_str), Some("exact"));
        let fhir_val: Value = serde_json::from_str(&fhir_resp.text()).unwrap();
        assert!(
            fhir_val["meta"]["tag"]
                .as_array()
                .expect("SUBSETTED tag when complete=?0 on fhir output")
                .iter()
                .any(|t| t["code"] == "SUBSETTED")
        );

        // `_format=json` on the same whole read -> complete=?1, fidelity=exact.
        let json_body = inline_lib_body(sql, &[("pts", pt_vd)], "json", Some(10));
        let json_resp = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek=prefix, wait=5"))
            .json(&json_body)
            .await;
        json_resp.assert_status(StatusCode::OK);
        let jd = parse_rfc8941_dict(json_resp.header("x-hfs-peek").to_str().unwrap());
        assert_eq!(jd.get("complete").map(String::as_str), Some("?1"));
        assert_eq!(jd.get("fidelity").map(String::as_str), Some("exact"));
    }

    /// C5: Subject-lookup timeout branch in `run.rs` uses the shared
    /// plan-independent cohort eligibility helper, returning 422 for
    /// `Prefer: peek=cohort, handling=strict` when the subject is a
    /// `ViewDefinition`, when the caller lacks a `Patient` grant (without a
    /// caller filter), or when the runner does not support cohort peeks.
    #[tokio::test]
    async fn stored_subject_lookup_timeout_strict_cohort_uses_shared_eligibility() {
        use axum::{Router, routing::post};
        use helios_persistence::core::search::{SearchProvider, SearchResult};
        use helios_persistence::core::{Backend, BackendCapability, BackendKind};
        use helios_persistence::error::{BackendError, StorageResult};
        use helios_persistence::types::{SearchQuery, StoredResource};

        #[derive(Debug)]
        struct SlowSubjectAuthStorage {
            inner: Arc<SqliteBackend>,
        }
        #[async_trait]
        impl Backend for SlowSubjectAuthStorage {
            type Connection = <SqliteBackend as Backend>::Connection;
            fn kind(&self) -> BackendKind {
                self.inner.kind()
            }
            fn name(&self) -> &'static str {
                "slow-subject-auth-storage"
            }
            fn capabilities(&self) -> Vec<BackendCapability> {
                self.inner.capabilities()
            }
            fn supports(&self, capability: BackendCapability) -> bool {
                self.inner.supports(capability)
            }
            async fn acquire(&self) -> Result<Self::Connection, BackendError> {
                self.inner.acquire().await
            }
            async fn release(&self, conn: Self::Connection) {
                self.inner.release(conn).await
            }
            async fn health_check(&self) -> Result<(), BackendError> {
                self.inner.health_check().await
            }
            async fn initialize(&self) -> Result<(), BackendError> {
                self.inner.initialize().await
            }
            async fn migrate(&self) -> Result<(), BackendError> {
                self.inner.migrate().await
            }
        }
        #[async_trait]
        impl ResourceStorage for SlowSubjectAuthStorage {
            fn backend_name(&self) -> &'static str {
                "slow-subject-auth-storage"
            }
            fn sof_runner(&self) -> Option<Arc<dyn SofRunner>> {
                self.inner.sof_runner()
            }
            async fn create(
                &self,
                tenant: &TenantContext,
                resource_type: &str,
                resource: Value,
                fhir_version: FhirVersion,
            ) -> StorageResult<StoredResource> {
                self.inner
                    .create(tenant, resource_type, resource, fhir_version)
                    .await
            }
            async fn create_or_update(
                &self,
                tenant: &TenantContext,
                resource_type: &str,
                id: &str,
                resource: Value,
                fhir_version: FhirVersion,
            ) -> StorageResult<(StoredResource, bool)> {
                self.inner
                    .create_or_update(tenant, resource_type, id, resource, fhir_version)
                    .await
            }
            async fn read(
                &self,
                tenant: &TenantContext,
                resource_type: &str,
                id: &str,
            ) -> StorageResult<Option<StoredResource>> {
                if matches!(resource_type, "Library" | "ViewDefinition") {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
                self.inner.read(tenant, resource_type, id).await
            }
            async fn update(
                &self,
                tenant: &TenantContext,
                current: &StoredResource,
                resource: Value,
            ) -> StorageResult<StoredResource> {
                self.inner.update(tenant, current, resource).await
            }
            async fn delete(
                &self,
                tenant: &TenantContext,
                resource_type: &str,
                id: &str,
            ) -> StorageResult<()> {
                self.inner.delete(tenant, resource_type, id).await
            }
            async fn count(
                &self,
                tenant: &TenantContext,
                resource_type: Option<&str>,
            ) -> StorageResult<u64> {
                self.inner.count(tenant, resource_type).await
            }
        }
        #[async_trait]
        impl SearchProvider for SlowSubjectAuthStorage {
            async fn search(
                &self,
                tenant: &TenantContext,
                query: &SearchQuery,
            ) -> StorageResult<SearchResult> {
                self.inner.search(tenant, query).await
            }
            async fn search_count(
                &self,
                tenant: &TenantContext,
                query: &SearchQuery,
            ) -> StorageResult<u64> {
                self.inner.search_count(tenant, query).await
            }
            fn search_param_registry(
                &self,
                tenant: &TenantContext,
            ) -> Arc<parking_lot::RwLock<helios_fhir::search::SearchParameterRegistry>>
            {
                self.inner.search_param_registry(tenant)
            }
        }

        let inner = Arc::new(SqliteBackend::in_memory().unwrap());
        inner.init_schema().unwrap();
        let runner = inner.sof_runner().unwrap();
        let storage = Arc::new(SlowSubjectAuthStorage { inner });
        let sink = CollectorSink::default();
        let auth = Arc::new(AuthMiddlewareState {
            provider: Arc::new(StubProvider),
            config: Arc::new(AuthConfig::default()),
            audit_sink: Arc::new(sink.clone()),
            audit_source_observer: "Device/test".to_string(),
            audit_exclusion_filter: ExclusionFilter::new(vec![]),
            tenant_url_routing: false,
            sessions: None,
            public_base_url: "http://localhost:8080".to_string(),
            trusted_proxies: Default::default(),
        });
        let mut config = ServerConfig::for_testing();
        config.request_timeout = 30;
        let state = helios_rest::AppState::with_auth_and_audit(
            storage,
            config,
            AuthConfig::default(),
            Some(Arc::clone(&auth)),
            Some(Arc::new(sink)),
            "Device/test",
        )
        .with_sof_runner(runner);
        let app = Router::new()
            .route(
                "/$sql-run",
                post(helios_rest::handlers::sof::sql_run_handler::<SlowSubjectAuthStorage>),
            )
            .with_state(state)
            .layer(axum::middleware::from_fn_with_state(
                auth,
                helios_rest::middleware::auth::auth_middleware,
            ));
        let server = TestServer::new(app).unwrap();

        // 1. Stalled Library subject lookup without Patient read grant (and no
        // caller filter) + `peek=cohort, handling=strict` -> 422.
        let lib_body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "subjectReference", "valueReference": {"reference": "Library/slow-lib"}},
                {"name": "_format", "valueCode": "json"}
            ]
        });
        let no_pat = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                AUTHORIZATION,
                HeaderValue::from_static("Bearer system/Observation.rs"),
            )
            .add_header(
                PREFER,
                HeaderValue::from_static("peek=cohort, handling=strict, wait=1"),
            )
            .json(&lib_body)
            .await;
        no_pat.assert_status(StatusCode::UNPROCESSABLE_ENTITY);

        // 2. Stalled ViewDefinition subject lookup even WITH Patient read grant
        // + `peek=cohort, handling=strict` -> 422.
        let vd_body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "subjectReference", "valueReference": {"reference": "ViewDefinition/slow-vd"}},
                {"name": "_format", "valueCode": "json"}
            ]
        });
        let vd_resp = server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                AUTHORIZATION,
                HeaderValue::from_static("Bearer system/*.rs"),
            )
            .add_header(
                PREFER,
                HeaderValue::from_static("peek=cohort, handling=strict, wait=1"),
            )
            .json(&vd_body)
            .await;
        vd_resp.assert_status(StatusCode::UNPROCESSABLE_ENTITY);

        // 3. Stalled Library lookup on a search-offloaded runner (`!supports_cohort()`)
        // + `peek=cohort, handling=strict` -> 422.
        let off_inner = Arc::new(
            SqliteBackend::with_config(
                ":memory:",
                helios_persistence::backends::sqlite::SqliteBackendConfig {
                    search_offloaded: true,
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        off_inner.init_schema().unwrap();
        let off_runner = off_inner.sof_runner().unwrap();
        let off_storage = Arc::new(SlowSubjectAuthStorage { inner: off_inner });
        let mut off_cfg = ServerConfig::for_testing();
        off_cfg.request_timeout = 30;
        let off_state =
            helios_rest::AppState::new(off_storage, off_cfg).with_sof_runner(off_runner);
        let off_router = Router::new()
            .route(
                "/$sql-run",
                post(helios_rest::handlers::sof::sql_run_handler::<SlowSubjectAuthStorage>),
            )
            .with_state(off_state);
        let off_server = TestServer::new(off_router).unwrap();
        let off_resp = off_server
            .post("/$sql-run")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(
                PREFER,
                HeaderValue::from_static("peek=cohort, handling=strict, wait=1"),
            )
            .json(&lib_body)
            .await;
        off_resp.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    }
}
