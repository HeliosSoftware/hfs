//! A read-only system role (`system/*.rs`, the "FHIR system read-only" role of
//! the identity-provider guides) can read and can list tenants, and is refused
//! every destructive or administrative route: `$purge`, `$reindex`,
//! `$bulk-submit`, and the `/admin/tenants` writes. Each refusal is a `403`
//! that names the scope the route demands.
//!
//! Requests go through the real authentication and authorization middleware
//! of the full application, with `$purge`, `$reindex` and `$bulk-submit` wired,
//! so a refusal comes from the scope check and not from an unavailable feature.

use std::sync::Arc;

use async_trait::async_trait;
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::{TestResponse, TestServer};
use helios_audit::ExclusionFilter;
use helios_auth::{AuthConfig, AuthError, AuthProvider, Principal, ScopeSet};
use helios_persistence::backends::local_fs::LocalFsOutputStore;
use helios_persistence::backends::sqlite::SqliteBackend;
use helios_persistence::core::{
    BulkSubmitJobStore, ExportOutputStore, PurgableStorage, SubmitInputFetcher,
};
use helios_persistence::search::ReindexOperation;
use helios_rest::bulk_export_auth::BearerScopeAuth;
use helios_rest::bulk_submit_fetcher::HttpSubmitInputFetcher;
use helios_rest::{AuthMiddlewareState, BulkSubmitBundle, OperationsBundle, ServerConfig};
use serde_json::{Value, json};

/// `system/*.rs`
const READ_ONLY: &str = "read-only-token";
/// `system/*.cruds`
const FULL: &str = "full-token";
/// `openid system/Patient.rs`: read-only on a single resource type.
const PATIENT_READ_ONLY: &str = "patient-read-only-token";

struct StubProvider;

#[async_trait]
impl AuthProvider for StubProvider {
    async fn authenticate(&self, authorization_header: &str) -> Result<Principal, AuthError> {
        let token = authorization_header
            .strip_prefix("Bearer ")
            .ok_or(AuthError::InvalidSignature)?;
        let scopes = match token {
            READ_ONLY => "system/*.rs",
            FULL => "system/*.cruds",
            PATIENT_READ_ONLY => "openid system/Patient.rs",
            _ => return Err(AuthError::InvalidSignature),
        };
        Ok(Principal {
            subject: "backend-client".to_string(),
            issuer: "https://idp.example.com".to_string(),
            tenant_id: None,
            scopes: ScopeSet::parse(scopes),
            jti: None,
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(5),
            custom_claims: serde_json::Map::new(),
            ..Default::default()
        })
    }

    fn name(&self) -> &str {
        "stub"
    }
}

fn backend() -> Arc<SqliteBackend> {
    let backend = SqliteBackend::in_memory().expect("in-memory sqlite");
    backend.init_schema().expect("init schema");
    Arc::new(backend)
}

fn auth_state() -> Arc<AuthMiddlewareState> {
    Arc::new(AuthMiddlewareState {
        provider: Arc::new(StubProvider),
        config: Arc::new(AuthConfig::default()),
        audit_sink: Arc::new(helios_audit::sinks::NullSink),
        audit_source_observer: "Device/test".to_string(),
        audit_exclusion_filter: ExclusionFilter::new(vec![]),
        tenant_url_routing: false,
        sessions: None,
        public_base_url: "http://localhost:8080".to_string(),
        trusted_proxies: Default::default(),
    })
}

/// The full application with `$purge`, `$reindex` and `$bulk-submit` wired.
/// The directory holds the bulk-submit output store and must outlive the server.
fn server() -> (TestServer, tempfile::TempDir) {
    let backend = backend();
    let output_dir = tempfile::tempdir().expect("temp dir");
    let reindex = Arc::new(ReindexOperation::new(
        backend.clone(),
        backend.tenant_registries().clone(),
    ));
    let bulk_submit = BulkSubmitBundle {
        jobs: backend.clone() as Arc<dyn BulkSubmitJobStore>,
        fetcher: Some(
            Arc::new(HttpSubmitInputFetcher::new(None, "system/*.rs".to_string()))
                as Arc<dyn SubmitInputFetcher>,
        ),
        output: Arc::new(LocalFsOutputStore::new(
            output_dir.path(),
            "http://localhost:8080",
        )) as Arc<dyn ExportOutputStore>,
        file_auth: Arc::new(BearerScopeAuth),
    };
    let app = helios_rest::create_app_with_auth_bulk_settings_and_ops(
        backend.clone(),
        ServerConfig::for_testing(),
        AuthConfig::default(),
        Some(auth_state()),
        None,
        None,
        Some(bulk_submit),
        None,
        OperationsBundle {
            purge: Some(backend as Arc<dyn PurgableStorage>),
            reindex: Some(reindex),
            observability: None,
        },
    );
    (TestServer::new(app).expect("test server"), output_dir)
}

const AUTHORIZATION: HeaderName = HeaderName::from_static("authorization");

fn bearer(token: &str) -> HeaderValue {
    HeaderValue::from_str(&format!("Bearer {token}")).unwrap()
}

/// Asserts a `403` whose OperationOutcome is coded `forbidden` and whose
/// `details.text` names `needed`.
fn assert_forbidden_naming(response: &TestResponse, needed: &str) {
    assert_eq!(
        response.status_code(),
        StatusCode::FORBIDDEN,
        "{}",
        response.text()
    );
    let outcome = response.json::<Value>();
    assert_eq!(outcome["resourceType"], "OperationOutcome", "{outcome}");
    assert_eq!(outcome["issue"][0]["code"], "forbidden", "{outcome}");
    let text = outcome["issue"][0]["details"]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(
        text.contains(needed),
        "expected the refusal to name {needed}: {outcome}"
    );
}

fn assert_admitted(response: &TestResponse) {
    let status = response.status_code();
    assert!(
        status != StatusCode::FORBIDDEN
            && status != StatusCode::UNAUTHORIZED
            && status != StatusCode::NOT_IMPLEMENTED,
        "expected the scope check to admit the request, got {status}: {}",
        response.text()
    );
}

async fn create_patient(server: &TestServer) -> String {
    let created = server
        .post("/Patient")
        .add_header(AUTHORIZATION, bearer(FULL))
        .json(&json!({ "resourceType": "Patient", "name": [{ "family": "Probe" }] }))
        .await;
    assert_eq!(
        created.status_code(),
        StatusCode::CREATED,
        "{}",
        created.text()
    );
    created.json::<Value>()["id"]
        .as_str()
        .expect("created Patient has an id")
        .to_string()
}

#[tokio::test]
async fn the_read_only_role_reads_and_lists_tenants() {
    let (server, _output_dir) = server();
    let id = create_patient(&server).await;

    for path in ["/Patient".to_string(), format!("/Patient/{id}")] {
        let response = server
            .get(&path)
            .add_header(AUTHORIZATION, bearer(READ_ONLY))
            .await;
        assert_eq!(
            response.status_code(),
            StatusCode::OK,
            "{path}: {}",
            response.text()
        );
    }

    let tenants = server
        .get("/admin/tenants")
        .add_header(AUTHORIZATION, bearer(READ_ONLY))
        .await;
    assert_eq!(tenants.status_code(), StatusCode::OK, "{}", tenants.text());

    let create = server
        .post("/Patient")
        .add_header(AUTHORIZATION, bearer(READ_ONLY))
        .json(&json!({ "resourceType": "Patient" }))
        .await;
    assert_eq!(
        create.status_code(),
        StatusCode::FORBIDDEN,
        "{}",
        create.text()
    );
}

#[tokio::test]
async fn the_read_only_role_is_refused_purge() {
    let (server, _output_dir) = server();
    let id = create_patient(&server).await;

    let type_purge = server
        .post("/Patient/$purge")
        .add_header(AUTHORIZATION, bearer(READ_ONLY))
        .await;
    assert_forbidden_naming(&type_purge, "system/purge");

    let instance_purge = server
        .delete(&format!("/Patient/{id}/$purge"))
        .add_header(AUTHORIZATION, bearer(READ_ONLY))
        .await;
    assert_forbidden_naming(&instance_purge, "system/purge");

    let read = server
        .get(&format!("/Patient/{id}"))
        .add_header(AUTHORIZATION, bearer(READ_ONLY))
        .await;
    assert_eq!(
        read.status_code(),
        StatusCode::OK,
        "a refused purge must leave the resource intact: {}",
        read.text()
    );

    let admitted = server
        .delete(&format!("/Patient/{id}/$purge"))
        .add_header(AUTHORIZATION, bearer(FULL))
        .await;
    assert_admitted(&admitted);
}

#[tokio::test]
async fn the_read_only_role_is_refused_reindex() {
    let (server, _output_dir) = server();

    let system = server
        .post("/$reindex")
        .add_header(AUTHORIZATION, bearer(READ_ONLY))
        .await;
    assert_forbidden_naming(&system, "system/reindex");

    let by_type = server
        .post("/Patient/$reindex")
        .add_header(AUTHORIZATION, bearer(READ_ONLY))
        .await;
    assert_forbidden_naming(&by_type, "system/reindex");

    let status = server
        .get("/$reindex-status/any")
        .add_header(AUTHORIZATION, bearer(READ_ONLY))
        .await;
    assert_forbidden_naming(&status, "system/reindex");

    let cancel = server
        .delete("/$reindex-status/any")
        .add_header(AUTHORIZATION, bearer(READ_ONLY))
        .await;
    assert_forbidden_naming(&cancel, "system/reindex");

    let admitted = server
        .post("/$reindex")
        .add_header(AUTHORIZATION, bearer(FULL))
        .await;
    assert_admitted(&admitted);
}

#[tokio::test]
async fn the_read_only_role_is_refused_bulk_submit() {
    let (server, _output_dir) = server();

    let refused = server
        .post("/$bulk-submit")
        .add_header(AUTHORIZATION, bearer(READ_ONLY))
        .json(&json!({ "resourceType": "Parameters" }))
        .await;
    assert_forbidden_naming(&refused, "system/bulk-submit");

    let admitted = server
        .post("/$bulk-submit")
        .add_header(AUTHORIZATION, bearer(FULL))
        .json(&json!({ "resourceType": "Parameters" }))
        .await;
    assert_admitted(&admitted);
}

/// Where Bulk Data Submit is not served, the kick-off answers `501` before it
/// looks at the scope: the read-only role is still not admitted.
#[tokio::test]
async fn bulk_submit_answers_501_to_the_read_only_role_where_it_is_not_served() {
    let app = helios_rest::create_app_with_auth_bulk_settings_and_ops(
        backend(),
        ServerConfig::for_testing(),
        AuthConfig::default(),
        Some(auth_state()),
        None,
        None,
        None,
        None,
        OperationsBundle::default(),
    );
    let server = TestServer::new(app).expect("test server");

    let response = server
        .post("/$bulk-submit")
        .add_header(AUTHORIZATION, bearer(READ_ONLY))
        .json(&json!({ "resourceType": "Parameters" }))
        .await;
    assert_eq!(
        response.status_code(),
        StatusCode::NOT_IMPLEMENTED,
        "{}",
        response.text()
    );
}

#[tokio::test]
async fn the_read_only_role_is_refused_the_tenant_writes() {
    let (server, _output_dir) = server();

    let register = server
        .post("/admin/tenants")
        .add_header(AUTHORIZATION, bearer(READ_ONLY))
        .json(&json!({ "id": "probe" }))
        .await;
    assert_forbidden_naming(&register, "system/*.c");

    let purge = server
        .delete("/admin/tenants/probe?purge=true")
        .add_header(AUTHORIZATION, bearer(READ_ONLY))
        .await;
    assert_forbidden_naming(&purge, "system/*.d");

    let tenants = server
        .get("/admin/tenants")
        .add_header(AUTHORIZATION, bearer(FULL))
        .await
        .json::<Value>();
    let rows = tenants["tenants"].as_array().expect("tenants array");
    assert!(rows.iter().all(|row| row["id"] != "probe"), "{tenants}");
}

/// A read-only scope on one resource type is refused the same routes, and
/// cannot list tenants either: the admin tier takes only a `system/*` scope.
#[tokio::test]
async fn a_single_type_read_only_scope_is_refused_the_same_routes() {
    let (server, _output_dir) = server();

    let patients = server
        .get("/Patient")
        .add_header(AUTHORIZATION, bearer(PATIENT_READ_ONLY))
        .await;
    assert_eq!(
        patients.status_code(),
        StatusCode::OK,
        "{}",
        patients.text()
    );

    for (path, needed) in [
        ("/Patient/$purge", "system/purge"),
        ("/$reindex", "system/reindex"),
        ("/$bulk-submit", "system/bulk-submit"),
        ("/admin/tenants", "system/*.c"),
    ] {
        let response = server
            .post(path)
            .add_header(AUTHORIZATION, bearer(PATIENT_READ_ONLY))
            .json(&json!({ "resourceType": "Parameters" }))
            .await;
        assert_forbidden_naming(&response, needed);
    }

    let purge = server
        .delete("/admin/tenants/probe?purge=true")
        .add_header(AUTHORIZATION, bearer(PATIENT_READ_ONLY))
        .await;
    assert_forbidden_naming(&purge, "system/*.d");

    let list = server
        .get("/admin/tenants")
        .add_header(AUTHORIZATION, bearer(PATIENT_READ_ONLY))
        .await;
    assert_forbidden_naming(&list, "system/*.r");
}
