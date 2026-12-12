//! A scope refusal by an operation that is authorized only in its handler
//! leaves exactly one denial AuditEvent (#3500): outcome `8`, naming the
//! caller and the handler's reason. `POST /$reindex` and `POST /$bulk-submit`
//! are recorded by the authorization middleware, which names the method and
//! path; `GET /$export`, `DELETE /Patient/{id}/$purge` and the `$reindex-status`
//! routes by the audit middleware, whose event carries the reason as its
//! description. Both layers record to one sink here, so a refusal recorded
//! twice would show.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::TestServer;
use helios_audit::exclusion::ExclusionRule;
use helios_audit::{AuditConfig, AuditMiddlewareState, AuditSink, ExclusionFilter};
use helios_auth::{AuthConfig, AuthError, AuthProvider, Principal, ScopeSet};
use helios_fhir::r4::AuditEvent;
use helios_persistence::backends::local_fs::LocalFsOutputStore;
use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
use helios_persistence::core::{
    BulkExportJobStore, BulkSubmitJobStore, ExportOutputStore, RemoteManifest, SubmitInputFetcher,
};
use helios_persistence::error::StorageResult;
use helios_rest::bulk_export_auth::BearerScopeAuth;
use helios_rest::{AuthMiddlewareState, BulkExportBundle, BulkSubmitBundle, ServerConfig};
use serde_json::{Value, json};

/// `system/*.cruds`: seeds the data.
const SYSTEM: &str = "system-token";
/// `system/Patient.cud`: writes Patients and holds no operation scope.
const WRITE: &str = "write-token";

const AUTHORIZATION: HeaderName = HeaderName::from_static("authorization");
const PREFER: HeaderName = HeaderName::from_static("prefer");

#[derive(Clone, Default)]
struct CollectorSink {
    events: Arc<Mutex<Vec<AuditEvent>>>,
}

#[async_trait]
impl AuditSink for CollectorSink {
    async fn record(&self, event: AuditEvent) {
        self.events.lock().expect("collector poisoned").push(event);
    }
    async fn flush(&self) {}
    fn name(&self) -> &str {
        "collector"
    }
}

impl CollectorSink {
    /// Every event as JSON, oldest first.
    fn all(&self) -> Vec<Value> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .map(|e| serde_json::to_value(e).unwrap())
            .collect()
    }

    /// The events with outcome `8`, oldest first.
    fn denials(&self) -> Vec<Value> {
        self.all()
            .into_iter()
            .filter(|e| e["outcome"] == "8")
            .collect()
    }

    fn clear(&self) {
        self.events.lock().unwrap().clear();
    }
}

struct StubProvider;

#[async_trait]
impl AuthProvider for StubProvider {
    async fn authenticate(&self, authorization_header: &str) -> Result<Principal, AuthError> {
        let token = authorization_header
            .strip_prefix("Bearer ")
            .ok_or(AuthError::InvalidSignature)?;
        let scopes = match token {
            SYSTEM => "system/*.cruds",
            WRITE => "system/Patient.cud",
            _ => return Err(AuthError::InvalidSignature),
        };
        Ok(Principal {
            subject: format!("sub-{token}"),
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

/// No worker runs in these tests; the fetcher is never reached.
struct NoFetcher;

#[async_trait]
impl SubmitInputFetcher for NoFetcher {
    async fn fetch_manifest(
        &self,
        _tenant: &helios_persistence::TenantId,
        _owner: Option<&str>,
        _url: &str,
        _headers: &[(String, String)],
        _oauth: &[String],
        _encryption_key: Option<&Value>,
    ) -> StorageResult<RemoteManifest> {
        unimplemented!("no fetcher in this test")
    }

    async fn open_file_stream(
        &self,
        _tenant: &helios_persistence::TenantId,
        _owner: Option<&str>,
        _url: &str,
        _headers: &[(String, String)],
        _requires_access_token: bool,
        _oauth: &[String],
        _encryption_key: Option<&Value>,
    ) -> StorageResult<(Box<dyn tokio::io::AsyncBufRead + Send + Unpin>, Option<u64>)> {
        unimplemented!("no fetcher in this test")
    }
}

fn bearer(token: &str) -> HeaderValue {
    HeaderValue::from_str(&format!("Bearer {token}")).unwrap()
}

/// The server with `$export` and `$bulk-submit` wired and `Patient/p1`
/// stored, and the one sink both the authorization middleware and the audit
/// middleware record to, empty when this returns. `excluded` lists the paths
/// both layers leave out of the trail.
async fn server_excluding(excluded: &[&str]) -> (TestServer, CollectorSink) {
    let backend = Arc::new(
        SqliteBackend::with_config(
            ":memory:",
            SqliteBackendConfig {
                data_dir: Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data")),
                ..Default::default()
            },
        )
        .expect("in-memory sqlite"),
    );
    backend.init_schema().expect("init schema");
    let tmp = tempfile::tempdir().expect("tempdir");
    let export_output = Arc::new(LocalFsOutputStore::new(
        tmp.path().join("export"),
        "http://localhost:8080",
    ));
    let submit_output = Arc::new(LocalFsOutputStore::new(
        tmp.path().join("submit"),
        "http://localhost:8080",
    ));
    // The directory lives as long as the process; the tests are short.
    std::mem::forget(tmp);

    let exclusions = || {
        ExclusionFilter::new(
            excluded
                .iter()
                .map(|path| ExclusionRule {
                    path: (*path).to_string(),
                    method: None,
                })
                .collect(),
        )
    };
    let sink = CollectorSink::default();
    let auth = Arc::new(AuthMiddlewareState {
        provider: Arc::new(StubProvider),
        config: Arc::new(AuthConfig::default()),
        audit_sink: Arc::new(sink.clone()),
        audit_source_observer: "Device/test".to_string(),
        audit_exclusion_filter: exclusions(),
        tenant_url_routing: false,
        sessions: None,
        public_base_url: "http://localhost:8080".to_string(),
        trusted_proxies: Default::default(),
    });
    let audit = Arc::new(AuditMiddlewareState {
        sink: Arc::new(sink.clone()),
        config: AuditConfig::default(),
        exclusion_filter: exclusions(),
    });
    let app = helios_rest::create_app_with_auth_and_bulk(
        Arc::clone(&backend),
        ServerConfig::for_testing(),
        AuthConfig::default(),
        Some(auth),
        Some(audit),
        Some(BulkExportBundle {
            jobs: backend.clone() as Arc<dyn BulkExportJobStore>,
            output: export_output as Arc<dyn ExportOutputStore>,
            file_auth: Arc::new(BearerScopeAuth),
        }),
        Some(BulkSubmitBundle {
            jobs: backend as Arc<dyn BulkSubmitJobStore>,
            fetcher: Some(Arc::new(NoFetcher) as Arc<dyn SubmitInputFetcher>),
            output: submit_output as Arc<dyn ExportOutputStore>,
            file_auth: Arc::new(BearerScopeAuth),
        }),
    );
    let server = TestServer::new(app).expect("test server");

    let response = server
        .put("/Patient/p1")
        .add_header(AUTHORIZATION, bearer(SYSTEM))
        .json(&json!({"resourceType": "Patient", "id": "p1", "name": [{"family": "Doe"}]}))
        .await;
    assert!(
        response.status_code().is_success(),
        "seed Patient/p1: {}",
        response.text()
    );
    sink.clear();
    (server, sink)
}

async fn server() -> (TestServer, CollectorSink) {
    server_excluding(&[]).await
}

/// Checks the sink to hold the authentication success and one denial naming
/// the caller that holds [`WRITE`], and returns the denial's description.
fn one_denial(sink: &CollectorSink) -> String {
    let all = sink.all();
    assert_eq!(all.len(), 2, "an authentication and a denial: {all:#?}");
    assert_eq!(all[0]["outcome"], "0", "{all:#?}");
    let denials = sink.denials();
    assert_eq!(denials.len(), 1, "{all:#?}");
    let denial = &denials[0];
    assert_eq!(
        denial["agent"][0]["who"]["identifier"]["value"],
        format!("sub-{WRITE}"),
        "{denial}"
    );
    denial["outcomeDesc"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// Checks `desc` to be the reason the `403` response `body` gives, and
/// nothing else.
fn is_the_reason(desc: &str, body: &str) {
    assert!(!desc.is_empty(), "the denial carries no description");
    assert!(!desc.starts_with("Forbidden:"), "{desc}");
    assert!(body.contains(desc), "{desc:?} is not in {body}");
}

fn transaction(urls: &[&str]) -> Value {
    let entries: Vec<Value> = urls
        .iter()
        .map(|url| json!({"request": {"method": "GET", "url": url}}))
        .collect();
    json!({"resourceType": "Bundle", "type": "transaction", "entry": entries})
}

#[tokio::test]
async fn a_reindex_refused_on_scope_leaves_one_denial() {
    let (server, sink) = server().await;

    let response = server
        .post("/$reindex")
        .add_header(AUTHORIZATION, bearer(WRITE))
        .await;
    assert_eq!(
        response.status_code(),
        StatusCode::FORBIDDEN,
        "{}",
        response.text()
    );

    let desc = one_denial(&sink);
    let reason = desc
        .strip_prefix("Forbidden: POST /$reindex: ")
        .unwrap_or_else(|| panic!("{desc}"));
    assert!(reason.contains("system/reindex"), "{desc}");
}

#[tokio::test]
async fn a_bulk_submit_refused_on_scope_leaves_one_denial() {
    let (server, sink) = server().await;

    let response = server
        .post("/$bulk-submit")
        .add_header(AUTHORIZATION, bearer(WRITE))
        .json(&json!({"resourceType": "Parameters", "parameter": []}))
        .await;
    assert_eq!(
        response.status_code(),
        StatusCode::FORBIDDEN,
        "{}",
        response.text()
    );

    let desc = one_denial(&sink);
    let reason = desc
        .strip_prefix("Forbidden: POST /$bulk-submit: ")
        .unwrap_or_else(|| panic!("{desc}"));
    assert!(reason.contains("system/bulk-submit"), "{desc}");
}

#[tokio::test]
async fn a_system_export_refused_on_scope_leaves_one_denial_with_the_reason() {
    let (server, sink) = server().await;

    let response = server
        .get("/$export")
        .add_header(AUTHORIZATION, bearer(WRITE))
        .add_header(PREFER, HeaderValue::from_static("respond-async"))
        .await;
    assert_eq!(
        response.status_code(),
        StatusCode::FORBIDDEN,
        "{}",
        response.text()
    );

    is_the_reason(&one_denial(&sink), &response.text());
}

#[tokio::test]
async fn a_purge_refused_on_scope_leaves_one_denial_with_the_reason() {
    let (server, sink) = server().await;

    let response = server
        .delete("/Patient/p1/$purge")
        .add_header(AUTHORIZATION, bearer(WRITE))
        .await;
    assert_eq!(
        response.status_code(),
        StatusCode::FORBIDDEN,
        "{}",
        response.text()
    );

    let desc = one_denial(&sink);
    is_the_reason(&desc, &response.text());
    assert!(desc.contains("system/purge"), "{desc}");
}

#[tokio::test]
async fn a_reindex_status_poll_and_cancel_refused_on_scope_leave_one_denial_each() {
    let (server, sink) = server().await;

    let poll = server
        .get("/$reindex-status/job-1")
        .add_header(AUTHORIZATION, bearer(WRITE))
        .await;
    assert_eq!(poll.status_code(), StatusCode::FORBIDDEN, "{}", poll.text());
    is_the_reason(&one_denial(&sink), &poll.text());

    sink.clear();
    let cancel = server
        .delete("/$reindex-status/job-1")
        .add_header(AUTHORIZATION, bearer(WRITE))
        .await;
    assert_eq!(
        cancel.status_code(),
        StatusCode::FORBIDDEN,
        "{}",
        cancel.text()
    );
    is_the_reason(&one_denial(&sink), &cancel.text());
}

#[tokio::test]
async fn an_excluded_path_records_no_denial() {
    let (server, sink) = server_excluding(&["/$reindex"]).await;

    let response = server
        .post("/$reindex")
        .add_header(AUTHORIZATION, bearer(WRITE))
        .await;
    assert_eq!(
        response.status_code(),
        StatusCode::FORBIDDEN,
        "{}",
        response.text()
    );

    assert!(sink.all().is_empty(), "{:#?}", sink.all());
}

#[tokio::test]
async fn a_transaction_that_succeeds_leaves_no_denial() {
    let (server, sink) = server().await;

    let response = server
        .post("/")
        .add_header(AUTHORIZATION, bearer(SYSTEM))
        .json(&transaction(&["Patient/p1"]))
        .await;
    assert_eq!(
        response.status_code(),
        StatusCode::OK,
        "{}",
        response.text()
    );

    // The entry's own event is recorded off the request path.
    for _ in 0..100 {
        if sink.all().len() > 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(sink.denials().is_empty(), "{:#?}", sink.all());
}

#[tokio::test]
async fn a_transaction_refused_whole_on_scope_leaves_one_denial() {
    let (server, sink) = server().await;

    let response = server
        .post("/")
        .add_header(AUTHORIZATION, bearer(WRITE))
        .json(&transaction(&["Observation/o1"]))
        .await;
    assert_eq!(
        response.status_code(),
        StatusCode::FORBIDDEN,
        "{}",
        response.text()
    );

    // Nothing else is recorded for the Bundle; give a stray event time to land.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let desc = one_denial(&sink);
    let reason = desc
        .strip_prefix("Forbidden: POST /: ")
        .unwrap_or_else(|| panic!("{desc}"));
    assert!(reason.contains("Observation"), "{desc}");
}

#[tokio::test]
async fn a_batch_with_a_refused_entry_leaves_the_entry_denial_only() {
    let (server, sink) = server().await;

    let bundle = json!({"resourceType": "Bundle", "type": "batch", "entry": [
        {"request": {"method": "GET", "url": "Observation/o1"}}
    ]});
    let response = server
        .post("/")
        .add_header(AUTHORIZATION, bearer(WRITE))
        .json(&bundle)
        .await;
    assert_eq!(
        response.status_code(),
        StatusCode::OK,
        "{}",
        response.text()
    );
    let body: Value = response.json();
    assert!(
        body["entry"][0]["response"]["status"]
            .as_str()
            .unwrap_or_default()
            .starts_with("403"),
        "{body}"
    );

    for _ in 0..100 {
        if !sink.denials().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let denials = sink.denials();
    assert_eq!(denials.len(), 1, "{:#?}", sink.all());
}
