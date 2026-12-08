//! A patch is authorized as an update, and an update grant is not a grant to
//! read: the patched resource is returned only to a token that also holds
//! `read` on the type, and a patch that tests stored content (a JSON Patch
//! `test` operation, a FHIRPath `where()` predicate) is refused without it,
//! on `PATCH [type]/[id]`, `PATCH [type]?criteria` and Bundle entries alike.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use axum::http::{HeaderName, HeaderValue, StatusCode, header};
use axum_test::{TestResponse, TestServer};
use helios_audit::ExclusionFilter;
use helios_auth::{AuthConfig, AuthError, AuthProvider, LaunchContext, Principal, ScopeSet};
use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
use helios_rest::{AuthMiddlewareState, ServerConfig};
use serde_json::{Value, json};

/// `system/*.cruds`: seeds and inspects the data.
const SYSTEM: &str = "system-token";
/// `system/Patient.u`: patches Patients and may not read them.
const UPDATE: &str = "update-token";
/// `system/Patient.us`: patches and searches Patients, and may not read them.
const UPDATE_SEARCH: &str = "update-search-token";
/// `system/Patient.rus`: patches, searches and reads Patients.
const UPDATE_READ: &str = "update-read-token";
/// `user/Patient.u patient/Patient.r` with `patient = p2`: patches any
/// Patient and reads the launch patient only.
const UPDATE_READ_P2: &str = "update-read-p2-token";

const MRN: &str = "https://example.org/mrn|11111";

struct StubProvider;

#[async_trait]
impl AuthProvider for StubProvider {
    async fn authenticate(&self, authorization_header: &str) -> Result<Principal, AuthError> {
        let token = authorization_header
            .strip_prefix("Bearer ")
            .ok_or(AuthError::InvalidSignature)?;
        let (scopes, patient) = match token {
            SYSTEM => ("system/*.cruds", None),
            UPDATE => ("system/Patient.u", None),
            UPDATE_SEARCH => ("system/Patient.us", None),
            UPDATE_READ => ("system/Patient.rus", None),
            UPDATE_READ_P2 => ("user/Patient.u patient/Patient.r", Some("p2")),
            _ => return Err(AuthError::InvalidSignature),
        };
        Ok(Principal {
            subject: format!("sub-{token}"),
            issuer: "https://idp.example.com".to_string(),
            scopes: ScopeSet::parse(scopes),
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(5),
            launch_context: patient.map(|p| LaunchContext {
                patient: Some(p.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    fn name(&self) -> &str {
        "stub"
    }
}

const AUTHORIZATION: HeaderName = HeaderName::from_static("authorization");
const PREFER: HeaderName = HeaderName::from_static("prefer");

const JSON_PATCH: &str = "application/json-patch+json";
const FHIRPATH_PATCH: &str = "application/fhir+json";

fn bearer(token: &str) -> HeaderValue {
    HeaderValue::from_str(&format!("Bearer {token}")).unwrap()
}

fn patient(id: &str, mrn: &str, family: &str) -> Value {
    json!({
        "resourceType": "Patient",
        "id": id,
        "identifier": [{"system": "https://example.org/mrn", "value": mrn}],
        "name": [{"family": family}]
    })
}

/// A server holding `Patient/p1` (family `Doe`) and `Patient/p2` (family
/// `Roe`).
async fn server() -> TestServer {
    let backend = SqliteBackend::with_config(
        ":memory:",
        SqliteBackendConfig {
            data_dir: Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data")),
            ..Default::default()
        },
    )
    .expect("in-memory sqlite");
    backend.init_schema().expect("init schema");
    let auth = Arc::new(AuthMiddlewareState {
        provider: Arc::new(StubProvider),
        config: Arc::new(AuthConfig::default()),
        audit_sink: Arc::new(helios_audit::sinks::NullSink),
        audit_source_observer: "Device/test".to_string(),
        audit_exclusion_filter: ExclusionFilter::new(vec![]),
        tenant_url_routing: false,
        sessions: None,
        public_base_url: "http://localhost:8080".to_string(),
    });
    let app = helios_rest::create_app_with_auth(
        backend,
        ServerConfig::for_testing(),
        AuthConfig::default(),
        Some(auth),
        None,
    );
    let server = TestServer::new(app).expect("test server");

    for seed in [patient("p1", "11111", "Doe"), patient("p2", "22222", "Roe")] {
        let id = seed["id"].as_str().unwrap().to_string();
        let response = server
            .put(&format!("/Patient/{id}"))
            .add_header(AUTHORIZATION, bearer(SYSTEM))
            .json(&seed)
            .await;
        assert!(
            response.status_code().is_success(),
            "seed Patient/{id}: {}",
            response.text()
        );
    }
    server
}

async fn patch(
    server: &TestServer,
    token: &str,
    url: &str,
    content_type: &'static str,
    prefer: Option<&'static str>,
    document: Value,
) -> TestResponse {
    let mut request = server
        .patch(url)
        .add_header(AUTHORIZATION, bearer(token))
        .add_header(header::CONTENT_TYPE, HeaderValue::from_static(content_type))
        .bytes(document.to_string().into());
    if let Some(prefer) = prefer {
        request = request.add_header(PREFER, HeaderValue::from_static(prefer));
    }
    request.await
}

async fn stored(server: &TestServer, id: &str) -> Value {
    let response = server
        .get(&format!("/Patient/{id}"))
        .add_header(AUTHORIZATION, bearer(SYSTEM))
        .await;
    assert_eq!(
        response.status_code(),
        StatusCode::OK,
        "{}",
        response.text()
    );
    response.json()
}

fn set_active() -> Value {
    json!([{"op": "add", "path": "/active", "value": true}])
}

fn test_family(family: &str) -> Value {
    json!([
        {"op": "test", "path": "/name/0/family", "value": family},
        {"op": "add", "path": "/active", "value": true}
    ])
}

fn fhirpath(operations: Vec<Value>) -> Value {
    json!({"resourceType": "Parameters", "parameter": operations})
}

fn fhirpath_set_active() -> Value {
    json!({"name": "operation", "part": [
        {"name": "type", "valueCode": "add"},
        {"name": "path", "valueString": "Patient"},
        {"name": "name", "valueString": "active"},
        {"name": "value", "valueBoolean": true}
    ]})
}

fn fhirpath_where_family(family: &str) -> Value {
    json!({"name": "operation", "part": [
        {"name": "type", "valueCode": "replace"},
        {"name": "path", "valueString": format!("Patient.name.where(family = '{family}').family")},
        {"name": "value", "valueString": family}
    ]})
}

fn assert_no_body(response: &TestResponse) {
    assert_eq!(
        response.status_code(),
        StatusCode::OK,
        "{}",
        response.text()
    );
    assert!(response.text().is_empty(), "{}", response.text());
}

fn assert_read_refused(response: &TestResponse) {
    assert_eq!(
        response.status_code(),
        StatusCode::FORBIDDEN,
        "{}",
        response.text()
    );
    let text = response.text();
    assert!(text.contains("read on Patient"), "{text}");
    assert!(!text.contains("Doe"), "{text}");
}

#[tokio::test]
async fn an_update_only_token_gets_no_patched_resource() {
    let server = server().await;

    let read = server
        .get("/Patient/p1")
        .add_header(AUTHORIZATION, bearer(UPDATE))
        .await;
    assert_eq!(read.status_code(), StatusCode::FORBIDDEN, "{}", read.text());

    let patched = patch(
        &server,
        UPDATE,
        "/Patient/p1",
        JSON_PATCH,
        None,
        set_active(),
    )
    .await;
    assert_no_body(&patched);
    assert_eq!(stored(&server, "p1").await["active"], true);

    let representation = patch(
        &server,
        UPDATE,
        "/Patient/p1",
        JSON_PATCH,
        Some("return=representation"),
        json!([{"op": "replace", "path": "/active", "value": false}]),
    )
    .await;
    assert_no_body(&representation);
    assert_eq!(stored(&server, "p1").await["active"], false);

    let outcome = patch(
        &server,
        UPDATE,
        "/Patient/p1",
        JSON_PATCH,
        Some("return=OperationOutcome"),
        json!([{"op": "replace", "path": "/active", "value": true}]),
    )
    .await;
    assert_eq!(outcome.status_code(), StatusCode::OK, "{}", outcome.text());
    let body: Value = outcome.json();
    assert_eq!(body["resourceType"], "OperationOutcome", "{body}");
    assert!(!body.to_string().contains("Doe"), "{body}");
}

#[tokio::test]
async fn a_token_that_may_read_gets_the_patched_resource() {
    let server = server().await;
    let patched = patch(
        &server,
        UPDATE_READ,
        "/Patient/p1",
        JSON_PATCH,
        None,
        set_active(),
    )
    .await;
    assert_eq!(patched.status_code(), StatusCode::OK, "{}", patched.text());
    let body: Value = patched.json();
    assert_eq!(body["active"], true, "{body}");
    assert_eq!(body["name"][0]["family"], "Doe", "{body}");
}

#[tokio::test]
async fn a_json_patch_test_operation_needs_read() {
    let server = server().await;

    for family in ["Doe", "Roe"] {
        let refused = patch(
            &server,
            UPDATE,
            "/Patient/p1",
            JSON_PATCH,
            Some("return=minimal"),
            test_family(family),
        )
        .await;
        assert_read_refused(&refused);
    }
    assert!(stored(&server, "p1").await.get("active").is_none());

    let mismatch = patch(
        &server,
        UPDATE_READ,
        "/Patient/p1",
        JSON_PATCH,
        None,
        test_family("Roe"),
    )
    .await;
    assert_eq!(
        mismatch.status_code(),
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        mismatch.text()
    );
    let matched = patch(
        &server,
        UPDATE_READ,
        "/Patient/p1",
        JSON_PATCH,
        None,
        test_family("Doe"),
    )
    .await;
    assert_eq!(matched.status_code(), StatusCode::OK, "{}", matched.text());
    assert_eq!(matched.json::<Value>()["active"], true);
}

#[tokio::test]
async fn a_fhirpath_where_predicate_needs_read() {
    let server = server().await;

    for family in ["Doe", "Roe"] {
        let refused = patch(
            &server,
            UPDATE,
            "/Patient/p1",
            FHIRPATH_PATCH,
            Some("return=minimal"),
            fhirpath(vec![fhirpath_where_family(family)]),
        )
        .await;
        assert_read_refused(&refused);
    }

    let plain = patch(
        &server,
        UPDATE,
        "/Patient/p1",
        FHIRPATH_PATCH,
        None,
        fhirpath(vec![fhirpath_set_active()]),
    )
    .await;
    assert_no_body(&plain);
    assert_eq!(stored(&server, "p1").await["active"], true);

    let matched = patch(
        &server,
        UPDATE_READ,
        "/Patient/p1",
        FHIRPATH_PATCH,
        None,
        fhirpath(vec![fhirpath_where_family("Doe")]),
    )
    .await;
    assert_eq!(matched.status_code(), StatusCode::OK, "{}", matched.text());
    assert_eq!(matched.json::<Value>()["name"][0]["family"], "Doe");
}

#[tokio::test]
async fn a_conditional_patch_is_judged_the_same_way() {
    let server = server().await;
    let url = format!("/Patient?identifier={MRN}");

    let refused = patch(
        &server,
        UPDATE_SEARCH,
        &url,
        JSON_PATCH,
        Some("return=minimal"),
        test_family("Doe"),
    )
    .await;
    assert_read_refused(&refused);
    assert!(stored(&server, "p1").await.get("active").is_none());

    let patched = patch(&server, UPDATE_SEARCH, &url, JSON_PATCH, None, set_active()).await;
    assert_no_body(&patched);
    assert_eq!(stored(&server, "p1").await["active"], true);

    let returned = patch(
        &server,
        UPDATE_READ,
        &url,
        JSON_PATCH,
        None,
        test_family("Doe"),
    )
    .await;
    assert_eq!(
        returned.status_code(),
        StatusCode::OK,
        "{}",
        returned.text()
    );
    assert_eq!(returned.json::<Value>()["name"][0]["family"], "Doe");
}

#[tokio::test]
async fn a_patient_read_scope_covers_the_launch_patient_only() {
    let server = server().await;

    let other = patch(
        &server,
        UPDATE_READ_P2,
        "/Patient/p1",
        JSON_PATCH,
        None,
        set_active(),
    )
    .await;
    assert_no_body(&other);
    assert_eq!(stored(&server, "p1").await["active"], true);

    let tested = patch(
        &server,
        UPDATE_READ_P2,
        "/Patient/p1",
        JSON_PATCH,
        Some("return=minimal"),
        json!([{"op": "test", "path": "/name/0/family", "value": "Doe"}]),
    )
    .await;
    assert_eq!(
        tested.status_code(),
        StatusCode::FORBIDDEN,
        "{}",
        tested.text()
    );
    assert!(
        tested.text().contains("patient/ scope"),
        "{}",
        tested.text()
    );

    let own = patch(
        &server,
        UPDATE_READ_P2,
        "/Patient/p2",
        JSON_PATCH,
        None,
        test_family("Roe"),
    )
    .await;
    assert_eq!(own.status_code(), StatusCode::OK, "{}", own.text());
    let body: Value = own.json();
    assert_eq!(body["active"], true, "{body}");
    assert_eq!(body["name"][0]["family"], "Roe", "{body}");
}

fn patch_entry(operation: Value) -> Value {
    json!({
        "request": {"method": "PATCH", "url": "Patient/p1"},
        "resource": fhirpath(vec![operation])
    })
}

async fn post_bundle(server: &TestServer, token: &str, kind: &str, entry: Value) -> TestResponse {
    server
        .post("/")
        .add_header(AUTHORIZATION, bearer(token))
        .json(&json!({"resourceType": "Bundle", "type": kind, "entry": [entry]}))
        .await
}

fn entry_status(body: &Value) -> &str {
    body["entry"][0]["response"]["status"]
        .as_str()
        .unwrap_or_default()
}

#[tokio::test]
async fn a_batch_patch_entry_is_judged_the_same_way() {
    let server = server().await;

    let refused = post_bundle(
        &server,
        UPDATE,
        "batch",
        patch_entry(fhirpath_where_family("Doe")),
    )
    .await;
    assert_eq!(refused.status_code(), StatusCode::OK, "{}", refused.text());
    let body: Value = refused.json();
    assert!(entry_status(&body).starts_with("403"), "{body}");
    let outcome = body["entry"][0]["response"]["outcome"].to_string();
    assert!(outcome.contains("read on Patient"), "{outcome}");
    assert!(!body.to_string().contains("Doe"), "{body}");

    let patched = post_bundle(&server, UPDATE, "batch", patch_entry(fhirpath_set_active())).await;
    assert_eq!(patched.status_code(), StatusCode::OK, "{}", patched.text());
    let body: Value = patched.json();
    assert!(entry_status(&body).starts_with("200"), "{body}");
    assert!(body["entry"][0].get("resource").is_none(), "{body}");
    assert!(!body.to_string().contains("Doe"), "{body}");
    assert_eq!(stored(&server, "p1").await["active"], true);

    let returned = post_bundle(
        &server,
        UPDATE_READ,
        "batch",
        patch_entry(fhirpath_where_family("Doe")),
    )
    .await;
    assert_eq!(
        returned.status_code(),
        StatusCode::OK,
        "{}",
        returned.text()
    );
    let body: Value = returned.json();
    assert!(entry_status(&body).starts_with("200"), "{body}");
    assert_eq!(
        body["entry"][0]["resource"]["name"][0]["family"], "Doe",
        "{body}"
    );
}

#[tokio::test]
async fn a_transaction_patch_entry_is_judged_the_same_way() {
    let server = server().await;

    let refused = post_bundle(
        &server,
        UPDATE,
        "transaction",
        patch_entry(fhirpath_where_family("Doe")),
    )
    .await;
    assert_read_refused(&refused);

    let patched = post_bundle(
        &server,
        UPDATE,
        "transaction",
        patch_entry(fhirpath_set_active()),
    )
    .await;
    assert_eq!(patched.status_code(), StatusCode::OK, "{}", patched.text());
    let body: Value = patched.json();
    assert!(entry_status(&body).starts_with("200"), "{body}");
    assert!(body["entry"][0].get("resource").is_none(), "{body}");
    assert!(!body.to_string().contains("Doe"), "{body}");
    assert_eq!(stored(&server, "p1").await["active"], true);

    let returned = post_bundle(
        &server,
        UPDATE_READ,
        "transaction",
        patch_entry(fhirpath_where_family("Doe")),
    )
    .await;
    assert_eq!(
        returned.status_code(),
        StatusCode::OK,
        "{}",
        returned.text()
    );
    let body: Value = returned.json();
    assert!(entry_status(&body).starts_with("200"), "{body}");
    assert_eq!(
        body["entry"][0]["resource"]["name"][0]["family"], "Doe",
        "{body}"
    );
}
