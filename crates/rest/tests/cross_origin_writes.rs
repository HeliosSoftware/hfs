//! With authentication off, a state-changing request a browser marks as
//! coming from another origin is refused with `403`, through the full
//! middleware stack assembled in `create_app_with_config`:
//!
//! - a `POST` with no `Content-Type` (sent without a preflight) and a
//!   preflighted `DELETE` / `PUT` from another origin store nothing;
//! - a `GET` that changes state (`$export` kick-off, `$get-ws-binding-token`)
//!   from another origin is refused too;
//! - an origin listed in `HFS_CORS_ORIGINS` may write, `*` lists none;
//! - requests without browser provenance headers, same-origin requests,
//!   reads and search by `POST` are not affected;
//! - with authentication on the rule is not mounted.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Bytes;
use axum::http::StatusCode;
use axum_test::TestServer;
use helios_audit::ExclusionFilter;
use helios_audit::exclusion::ExclusionRule;
use helios_auth::{AuthConfig, AuthError, AuthProvider, Principal};
use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
use helios_rest::{AuthMiddlewareState, ServerConfig};
use serde_json::{Value, json};

const TENANT: &str = "test-tenant";
const EVIL_ORIGIN: &str = "http://evil.test:18200";
const APP_ORIGIN: &str = "https://app.example";

/// An in-memory SQLite backend with the spec SearchParameters loaded.
fn backend() -> SqliteBackend {
    let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .map(|p| p.join("data"))
        .unwrap_or_else(|| PathBuf::from("data"));
    let backend_config = SqliteBackendConfig {
        data_dir: Some(data_dir),
        ..Default::default()
    };
    let backend = SqliteBackend::with_config(":memory:", backend_config)
        .expect("Failed to create SQLite backend");
    backend.init_schema().expect("Failed to init schema");
    backend
}

/// CORS on, as in the default configuration, with the given origins.
fn config(cors_origins: &str) -> ServerConfig {
    ServerConfig {
        default_tenant: TENANT.to_string(),
        enable_cors: true,
        cors_origins: cors_origins.to_string(),
        ..ServerConfig::for_testing()
    }
}

fn server(cors_origins: &str) -> TestServer {
    let app = helios_rest::create_app_with_config(backend(), config(cors_origins));
    TestServer::new(app).expect("test server")
}

fn patient(family: &str) -> Value {
    json!({
        "resourceType": "Patient",
        "name": [{"family": family}]
    })
}

async fn put_patient(server: &TestServer, id: &str) {
    let mut body = patient("Stored");
    body["id"] = json!(id);
    let response = server
        .put(&format!("/Patient/{id}"))
        .add_header("x-tenant-id", TENANT)
        .content_type("application/fhir+json")
        .json(&body)
        .await;
    assert_eq!(response.status_code(), StatusCode::CREATED);
}

async fn read_status(server: &TestServer, id: &str) -> StatusCode {
    server
        .get(&format!("/Patient/{id}"))
        .add_header("x-tenant-id", TENANT)
        .await
        .status_code()
}

fn assert_refused(response: &axum_test::TestResponse) {
    assert_eq!(response.status_code(), StatusCode::FORBIDDEN);
    let outcome: Value = response.json();
    assert_eq!(outcome["resourceType"], "OperationOutcome");
    assert_eq!(outcome["issue"][0]["code"], "forbidden");
}

#[tokio::test]
async fn an_untyped_cross_site_post_creates_nothing() {
    let server = server("*");
    let body = Bytes::from(patient("ChromiumNoCors").to_string());

    let response = server
        .post("/Patient")
        .add_header("x-tenant-id", TENANT)
        .add_header("origin", EVIL_ORIGIN)
        .add_header("sec-fetch-site", "cross-site")
        .bytes(body.clone())
        .await;
    assert_refused(&response);

    let search = server
        .get("/Patient")
        .add_header("x-tenant-id", TENANT)
        .await;
    assert_eq!(search.status_code(), StatusCode::OK);
    let bundle: Value = search.json();
    assert!(
        bundle["entry"].as_array().is_none_or(|e| e.is_empty()),
        "the refused create was stored: {bundle}"
    );

    let direct = server
        .post("/Patient")
        .add_header("x-tenant-id", TENANT)
        .bytes(body)
        .await;
    assert_eq!(direct.status_code(), StatusCode::CREATED);
}

#[tokio::test]
async fn a_cross_site_delete_and_update_change_nothing() {
    let server = server("*");
    put_patient(&server, "xo1").await;

    let delete = server
        .delete("/Patient/xo1")
        .add_header("x-tenant-id", TENANT)
        .add_header("origin", EVIL_ORIGIN)
        .add_header("sec-fetch-site", "cross-site")
        .await;
    assert_refused(&delete);
    assert_eq!(read_status(&server, "xo1").await, StatusCode::OK);

    let mut body = patient("Overwritten");
    body["id"] = json!("xo2");
    let update = server
        .put("/Patient/xo2")
        .add_header("x-tenant-id", TENANT)
        .add_header("origin", EVIL_ORIGIN)
        .add_header("sec-fetch-site", "same-site")
        .content_type("application/fhir+json")
        .json(&body)
        .await;
    assert_refused(&update);
    assert_eq!(read_status(&server, "xo2").await, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn without_sec_fetch_site_the_origin_has_to_name_the_host() {
    let server = server("*");
    put_patient(&server, "h1").await;

    let foreign = server
        .delete("/Patient/h1")
        .add_header("x-tenant-id", TENANT)
        .add_header("origin", EVIL_ORIGIN)
        .add_header("host", "hfs.example:8080")
        .await;
    assert_refused(&foreign);
    assert_eq!(read_status(&server, "h1").await, StatusCode::OK);

    let same = server
        .delete("/Patient/h1")
        .add_header("x-tenant-id", TENANT)
        .add_header("origin", "http://hfs.example:8080")
        .add_header("host", "hfs.example:8080")
        .await;
    assert_ne!(same.status_code(), StatusCode::FORBIDDEN);
    assert!(same.status_code().is_success(), "{}", same.status_code());
}

#[tokio::test]
async fn same_origin_and_non_browser_writes_are_not_affected() {
    let server = server("*");
    put_patient(&server, "s1").await;

    let same_origin = server
        .delete("/Patient/s1")
        .add_header("x-tenant-id", TENANT)
        .add_header("sec-fetch-site", "same-origin")
        .await;
    assert!(
        same_origin.status_code().is_success(),
        "{}",
        same_origin.status_code()
    );
}

#[tokio::test]
async fn a_listed_origin_may_write() {
    let server = server(APP_ORIGIN);

    let listed = server
        .post("/Patient")
        .add_header("x-tenant-id", TENANT)
        .add_header("origin", APP_ORIGIN)
        .add_header("sec-fetch-site", "cross-site")
        .content_type("application/fhir+json")
        .json(&patient("Listed"))
        .await;
    assert_eq!(listed.status_code(), StatusCode::CREATED);

    let unlisted = server
        .post("/Patient")
        .add_header("x-tenant-id", TENANT)
        .add_header("origin", EVIL_ORIGIN)
        .add_header("sec-fetch-site", "cross-site")
        .content_type("application/fhir+json")
        .json(&patient("Unlisted"))
        .await;
    assert_refused(&unlisted);
}

#[tokio::test]
async fn cross_site_reads_and_search_by_post_are_not_refused() {
    let server = server("*");
    put_patient(&server, "r1").await;

    let read = server
        .get("/Patient/r1")
        .add_header("x-tenant-id", TENANT)
        .add_header("origin", EVIL_ORIGIN)
        .add_header("sec-fetch-site", "cross-site")
        .await;
    assert_eq!(read.status_code(), StatusCode::OK);

    let search = server
        .post("/Patient/_search")
        .add_header("x-tenant-id", TENANT)
        .add_header("origin", EVIL_ORIGIN)
        .add_header("sec-fetch-site", "cross-site")
        .content_type("application/x-www-form-urlencoded")
        .bytes(Bytes::from_static(b"_id=r1"))
        .await;
    assert_eq!(search.status_code(), StatusCode::OK);
}

/// The `GET` routes that change state, as a browser on another origin sends
/// them once the default CORS configuration has answered its preflight.
#[tokio::test]
async fn a_cross_site_get_that_changes_state_is_refused() {
    let server = server("*");

    for path in ["/$export", "/Patient/$export", "/Group/g1/$export"] {
        let kick_off = server
            .get(path)
            .add_header("x-tenant-id", TENANT)
            .add_header("prefer", "respond-async")
            .add_header("origin", EVIL_ORIGIN)
            .add_header("sec-fetch-site", "cross-site")
            .await;
        assert_refused(&kick_off);

        let direct = server
            .get(path)
            .add_header("x-tenant-id", TENANT)
            .add_header("prefer", "respond-async")
            .await;
        assert_ne!(direct.status_code(), StatusCode::FORBIDDEN, "{path}");
    }

    let token = server
        .get("/Subscription/s1/$get-ws-binding-token")
        .add_header("x-tenant-id", TENANT)
        .add_header("origin", EVIL_ORIGIN)
        .add_header("sec-fetch-site", "cross-site")
        .await;
    assert_refused(&token);

    let same_origin = server
        .get("/Subscription/s1/$get-ws-binding-token")
        .add_header("x-tenant-id", TENANT)
        .add_header("sec-fetch-site", "same-origin")
        .await;
    assert_ne!(same_origin.status_code(), StatusCode::FORBIDDEN);
}

/// A listed origin may send them, as it may write.
#[tokio::test]
async fn a_listed_origin_may_send_a_get_that_changes_state() {
    let server = server(APP_ORIGIN);

    let listed = server
        .get("/$export")
        .add_header("x-tenant-id", TENANT)
        .add_header("prefer", "respond-async")
        .add_header("origin", APP_ORIGIN)
        .add_header("sec-fetch-site", "cross-site")
        .await;
    assert_ne!(listed.status_code(), StatusCode::FORBIDDEN);
}

/// Rejects every bearer.
struct RejectingProvider;

#[async_trait]
impl AuthProvider for RejectingProvider {
    async fn authenticate(&self, _authorization_header: &str) -> Result<Principal, AuthError> {
        Err(AuthError::InvalidSignature)
    }

    fn name(&self) -> &str {
        "rejecting"
    }
}

#[tokio::test]
async fn with_authentication_on_the_bearer_decides_not_the_origin() {
    let auth = Arc::new(AuthMiddlewareState {
        provider: Arc::new(RejectingProvider),
        config: Arc::new(AuthConfig::default()),
        audit_sink: Arc::new(helios_audit::sinks::NullSink),
        audit_source_observer: "Device/test".to_string(),
        audit_exclusion_filter: ExclusionFilter::new(vec![]),
        tenant_url_routing: false,
        sessions: None,
        public_base_url: "http://localhost:8080".to_string(),
        trusted_proxies: Default::default(),
    });
    let app = helios_rest::create_app_with_auth(
        backend(),
        config("*"),
        AuthConfig::default(),
        Some(auth),
        None,
    );
    let server = TestServer::new(app).expect("test server");

    let response = server
        .delete("/Patient/a1")
        .add_header("origin", EVIL_ORIGIN)
        .add_header("sec-fetch-site", "cross-site")
        .await;
    assert_eq!(response.status_code(), StatusCode::UNAUTHORIZED);
}

#[derive(Clone, Default)]
struct CollectorSink {
    events: Arc<std::sync::Mutex<Vec<helios_fhir::r4::AuditEvent>>>,
}

#[async_trait]
impl helios_audit::AuditSink for CollectorSink {
    async fn record(&self, event: helios_fhir::r4::AuditEvent) {
        self.events.lock().expect("collector poisoned").push(event);
    }
    async fn flush(&self) {}
    fn name(&self) -> &str {
        "collector"
    }
}

impl CollectorSink {
    fn events(&self) -> Vec<Value> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .map(|e| serde_json::to_value(e).unwrap())
            .collect()
    }
}

fn details(event: &Value, name: &str) -> Vec<String> {
    event["entity"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|entity| entity["detail"].as_array().into_iter().flatten())
        .filter(|d| d["type"] == name)
        .filter_map(|d| d["valueString"].as_str().map(str::to_string))
        .collect()
}

fn audited_server(sink: &CollectorSink, excluded: Vec<ExclusionRule>) -> TestServer {
    let audit = Arc::new(helios_audit::AuditMiddlewareState {
        sink: Arc::new(sink.clone()),
        config: helios_audit::AuditConfig::default(),
        exclusion_filter: ExclusionFilter::new(excluded),
    });
    let app = helios_rest::create_app_with_auth(
        backend(),
        config("*"),
        AuthConfig::default(),
        None,
        Some(audit),
    );
    TestServer::new(app).expect("test server")
}

/// The refusal used to leave no AuditEvent (#3476).
#[tokio::test]
async fn a_refused_write_is_audited_with_the_origin_it_declared() {
    let sink = CollectorSink::default();
    let server = audited_server(&sink, Vec::new());

    let response = server
        .delete("/Patient/au1")
        .add_header("x-tenant-id", TENANT)
        .add_header("origin", EVIL_ORIGIN)
        .add_header("sec-fetch-site", "cross-site")
        .await;
    assert_refused(&response);

    let events = sink.events();
    assert_eq!(events.len(), 1, "one event for the refusal: {events:?}");
    let event = &events[0];
    assert_eq!(event["outcome"], "8");
    assert_eq!(
        event["outcomeDesc"],
        AuthError::CrossOriginRefused.to_string()
    );
    assert_eq!(details(event, "origin"), [EVIL_ORIGIN]);
    assert_eq!(details(event, "sec-fetch-site"), ["cross-site"]);
}

#[tokio::test]
async fn a_refused_write_on_an_excluded_path_is_not_audited() {
    let sink = CollectorSink::default();
    let server = audited_server(
        &sink,
        vec![ExclusionRule {
            path: "/Patient/au1".to_string(),
            method: None,
        }],
    );

    let response = server
        .delete("/Patient/au1")
        .add_header("x-tenant-id", TENANT)
        .add_header("origin", EVIL_ORIGIN)
        .add_header("sec-fetch-site", "cross-site")
        .await;
    assert_refused(&response);
    assert!(sink.events().is_empty(), "{:?}", sink.events());
}
