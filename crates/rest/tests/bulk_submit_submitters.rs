//! `HFS_BULK_SUBMIT_SUBMITTERS` binds submitter Identifiers to authenticated
//! clients (#2701). With a mapping, a `$bulk-submit` kick-off or
//! `$bulk-submit-status` kick-off naming a submitter the client is not mapped
//! to is refused with `403` before any submission is looked up or created, so
//! another client of the tenant cannot claim a Data Provider's key first.
//! Without one, any `system/bulk-submit` client may name any submitter.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::TestServer;
use helios_audit::ExclusionFilter;
use helios_auth::{AuthConfig, AuthError, AuthProvider, Principal, ScopeSet};
use helios_persistence::backends::local_fs::LocalFsOutputStore;
use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
use helios_persistence::core::{
    BulkSubmitJobStore, ExportOutputStore, RemoteManifest, SubmitInputFetcher,
};
use helios_persistence::error::StorageResult;
use helios_rest::bulk_export_auth::BearerScopeAuth;
use helios_rest::config::BulkSubmitConfig;
use helios_rest::{AuthMiddlewareState, ServerConfig};
use serde_json::{Value, json};

/// `system/bulk-submit`, subject `sub-provider-a`: mapped to `http://ehr|ehr-1`.
const PROVIDER_A: &str = "provider-a-token";
/// `system/bulk-submit`, subject `sub-provider-b`: mapped to `http://lab|lab-1`.
const PROVIDER_B: &str = "provider-b-token";
/// `system/bulk-submit`, subject `sub-provider-c`: mapped to nothing.
const PROVIDER_C: &str = "provider-c-token";

fn submitters() -> Vec<String> {
    vec![
        "sub-provider-a=http://ehr|ehr-1".to_string(),
        "sub-provider-b=http://lab|lab-1".to_string(),
    ]
}

struct StubProvider;

#[async_trait]
impl AuthProvider for StubProvider {
    async fn authenticate(&self, authorization_header: &str) -> Result<Principal, AuthError> {
        let token = authorization_header
            .strip_prefix("Bearer ")
            .ok_or(AuthError::InvalidSignature)?;
        if !matches!(token, PROVIDER_A | PROVIDER_B | PROVIDER_C) {
            return Err(AuthError::InvalidSignature);
        }
        Ok(Principal {
            subject: format!("sub-{}", token.trim_end_matches("-token")),
            issuer: "https://idp.example.com".to_string(),
            scopes: ScopeSet::parse("system/bulk-submit"),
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

const AUTHORIZATION: HeaderName = HeaderName::from_static("authorization");

fn bearer(token: &str) -> HeaderValue {
    HeaderValue::from_str(&format!("Bearer {token}")).unwrap()
}

fn server(submitters: Vec<String>) -> (TestServer, tempfile::TempDir) {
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
    let output = Arc::new(LocalFsOutputStore::new(
        tmp.path(),
        "https://wrong-internal.example",
    ));
    let mut config = ServerConfig::for_testing();
    config.bulk_submit = BulkSubmitConfig {
        submitters,
        ..BulkSubmitConfig::default()
    };
    let state = helios_rest::AppState::new(Arc::clone(&backend), config).with_bulk_submit(
        backend as Arc<dyn BulkSubmitJobStore>,
        Arc::new(NoFetcher) as Arc<dyn SubmitInputFetcher>,
        output as Arc<dyn ExportOutputStore>,
        Arc::new(BearerScopeAuth),
    );
    let routes = helios_rest::routing::fhir_routes::create_routes(state);
    let auth = Arc::new(AuthMiddlewareState {
        provider: Arc::new(StubProvider),
        config: Arc::new(AuthConfig::default()),
        audit_sink: Arc::new(helios_audit::sinks::NullSink),
        audit_source_observer: "Device/test".to_string(),
        audit_exclusion_filter: ExclusionFilter::new(vec![]),
        tenant_url_routing: false,
        sessions: None,
        public_base_url: "http://localhost:8080".to_string(),
        trusted_proxies: Default::default(),
    });
    let app = routes
        .layer(axum::middleware::from_fn_with_state(
            auth.clone(),
            helios_rest::middleware::auth::authz_middleware,
        ))
        .layer(axum::middleware::from_fn_with_state(
            auth,
            helios_rest::middleware::auth::auth_middleware,
        ));
    (TestServer::new(app).expect("test server"), tmp)
}

fn identity() -> Vec<Value> {
    vec![
        json!({"name": "submitter", "valueIdentifier": {"system": "http://ehr", "value": "ehr-1"}}),
        json!({"name": "submissionId", "valueString": "it-1"}),
    ]
}

fn parameters(extra: Vec<Value>) -> Value {
    let mut parameter = identity();
    parameter.extend(extra);
    json!({"resourceType": "Parameters", "parameter": parameter})
}

fn manifest_kickoff() -> Value {
    parameters(vec![
        json!({"name": "manifestUrl", "valueUrl": "https://provider/manifest-a.json"}),
        json!({"name": "fhirBaseUrl", "valueUrl": "https://provider/fhir"}),
    ])
}

async fn kickoff(server: &TestServer, token: &str) -> axum_test::TestResponse {
    server
        .post("/$bulk-submit")
        .add_header(AUTHORIZATION, bearer(token))
        .json(&manifest_kickoff())
        .await
}

async fn status_kickoff(server: &TestServer, token: &str) -> axum_test::TestResponse {
    server
        .post("/$bulk-submit-status")
        .add_header(AUTHORIZATION, bearer(token))
        .json(&parameters(vec![]))
        .await
}

/// A `403` whose OperationOutcome names the client and the setting.
fn assert_refused(response: &axum_test::TestResponse, client: &str) {
    assert_eq!(
        response.status_code(),
        StatusCode::FORBIDDEN,
        "{}",
        response.text()
    );
    let outcome: Value = response.json();
    assert_eq!(outcome["resourceType"], "OperationOutcome", "{outcome}");
    let text = outcome.to_string();
    assert!(text.contains(client), "{text}");
    assert!(text.contains("HFS_BULK_SUBMIT_SUBMITTERS"), "{text}");
}

#[tokio::test]
async fn a_mapped_client_may_use_its_submitter() {
    let (server, _tmp) = server(submitters());

    let created = kickoff(&server, PROVIDER_A).await;
    assert_eq!(created.status_code(), StatusCode::OK, "{}", created.text());
    let status = status_kickoff(&server, PROVIDER_A).await;
    assert_eq!(
        status.status_code(),
        StatusCode::ACCEPTED,
        "{}",
        status.text()
    );
}

#[tokio::test]
async fn an_unmapped_client_is_refused() {
    let (server, _tmp) = server(submitters());

    assert_refused(&kickoff(&server, PROVIDER_C).await, "sub-provider-c");
    assert_refused(&status_kickoff(&server, PROVIDER_C).await, "sub-provider-c");
}

#[tokio::test]
async fn a_client_mapped_to_another_submitter_cannot_claim_the_key() {
    let (server, _tmp) = server(submitters());

    // Before the submission exists: refused, and nothing is created.
    assert_refused(&kickoff(&server, PROVIDER_B).await, "sub-provider-b");
    assert_refused(&status_kickoff(&server, PROVIDER_B).await, "sub-provider-b");

    // The provider the submitter belongs to still creates it.
    let created = kickoff(&server, PROVIDER_A).await;
    assert_eq!(created.status_code(), StatusCode::OK, "{}", created.text());

    // After it exists: the same answer, so it reveals nothing.
    assert_refused(&kickoff(&server, PROVIDER_B).await, "sub-provider-b");
    assert_refused(&status_kickoff(&server, PROVIDER_B).await, "sub-provider-b");
}

#[tokio::test]
async fn without_a_mapping_any_client_may_name_any_submitter() {
    let (server, _tmp) = server(Vec::new());

    let created = kickoff(&server, PROVIDER_B).await;
    assert_eq!(created.status_code(), StatusCode::OK, "{}", created.text());
    let status = status_kickoff(&server, PROVIDER_B).await;
    assert_eq!(
        status.status_code(),
        StatusCode::ACCEPTED,
        "{}",
        status.text()
    );
}
