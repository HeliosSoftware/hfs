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
        let backend = SqliteBackend::with_config(":memory:", Default::default())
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
        }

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

        // Library subject ignores peek in H3.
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
            "id": "lib-peek-ignore",
            "url": "http://example.org/Library/peek-ignore",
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
            .get("/$sql-run?subjectReference=Library/lib-peek-ignore&_format=json")
            .add_header(X_TENANT_ID, HeaderValue::from_static("test-tenant"))
            .add_header(PREFER, HeaderValue::from_static("peek"))
            .await;
        lib_resp.assert_status(StatusCode::OK);
        assert!(lib_resp.maybe_header("preference-applied").is_none());
        assert!(lib_resp.maybe_header("x-hfs-peek").is_none());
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
}
