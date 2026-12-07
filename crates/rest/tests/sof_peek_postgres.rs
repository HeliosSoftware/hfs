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
}
