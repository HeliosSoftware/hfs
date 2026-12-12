//! A patch is authorized as an update, and an update grant is not a grant to
//! read: the patched resource is returned only to a token that also holds
//! `read` on the type, and a patch that tests stored content (a JSON Patch
//! `test` operation, a FHIRPath `where()` predicate) or relocates it (a JSON
//! Patch `copy` or `move` operation, #3485) is refused without it, on
//! `PATCH [type]/[id]`, `PATCH [type]?criteria` and Bundle entries alike.
//! A validation failure of the patched resource is answered to such a token
//! without the text of its issues, which can quote stored content (#3743).

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use axum::http::{HeaderName, HeaderValue, StatusCode, header};
use axum_test::{TestResponse, TestServer};
use helios_audit::ExclusionFilter;
use helios_auth::{AuthConfig, AuthError, AuthProvider, LaunchContext, Principal, ScopeSet};
use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
use helios_rest::config::ValidationConfig;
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
    server_with(ServerConfig::for_testing()).await
}

/// [`server`] with write-path validation enforced.
async fn enforcing_server() -> TestServer {
    server_with(ServerConfig {
        validation: ValidationConfig {
            mode: "enforce".to_string(),
            ..Default::default()
        },
        ..ServerConfig::for_testing()
    })
    .await
}

async fn server_with(config: ServerConfig) -> TestServer {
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
        trusted_proxies: Default::default(),
    });
    let app =
        helios_rest::create_app_with_auth(backend, config, AuthConfig::default(), Some(auth), None);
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

/// A JSON Patch whose one operation (`copy` or `move`) puts the stored
/// family name under `path`.
fn relocate_family(op: &str, path: &str) -> Value {
    json!([{"op": op, "from": "/name/0/family", "path": path}])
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
async fn a_json_patch_copy_or_move_needs_read() {
    for op in ["copy", "move"] {
        let server = server().await;
        let before = stored(&server, "p1").await;

        let refused = patch(
            &server,
            UPDATE,
            "/Patient/p1",
            JSON_PATCH,
            Some("return=minimal"),
            relocate_family(op, "/name/0/text"),
        )
        .await;
        assert_read_refused(&refused);
        assert!(refused.text().contains("relocates"), "{}", refused.text());
        assert_eq!(stored(&server, "p1").await, before, "{op}");

        let processed = patch(
            &server,
            UPDATE_READ,
            "/Patient/p1",
            JSON_PATCH,
            None,
            relocate_family(op, "/name/0/text"),
        )
        .await;
        assert_eq!(
            processed.status_code(),
            StatusCode::OK,
            "{op}: {}",
            processed.text()
        );
        let body: Value = processed.json();
        assert_eq!(body["name"][0]["text"], "Doe", "{op}: {body}");
        assert_eq!(
            body["name"][0].get("family").is_some(),
            op == "copy",
            "{op}: {body}"
        );
    }
}

#[tokio::test]
async fn a_relocated_value_is_not_quoted_by_validation_without_read() {
    for op in ["copy", "move"] {
        let server = enforcing_server().await;
        let before = stored(&server, "p1").await;

        let refused = patch(
            &server,
            UPDATE,
            "/Patient/p1",
            JSON_PATCH,
            None,
            relocate_family(op, "/birthDate"),
        )
        .await;
        assert_read_refused(&refused);
        assert_eq!(stored(&server, "p1").await, before, "{op}");

        let invalid = patch(
            &server,
            UPDATE_READ,
            "/Patient/p1",
            JSON_PATCH,
            None,
            relocate_family(op, "/birthDate"),
        )
        .await;
        assert_eq!(
            invalid.status_code(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{op}: {}",
            invalid.text()
        );
        assert_eq!(stored(&server, "p1").await, before, "{op}");
    }
}

#[tokio::test]
async fn a_fhirpath_move_reorders_without_read() {
    let server = server().await;
    let second_name = patch(
        &server,
        UPDATE,
        "/Patient/p1",
        JSON_PATCH,
        None,
        json!([{"op": "add", "path": "/name/-", "value": {"family": "Poe"}}]),
    )
    .await;
    assert_no_body(&second_name);

    let moved = patch(
        &server,
        UPDATE,
        "/Patient/p1",
        FHIRPATH_PATCH,
        None,
        fhirpath(vec![json!({"name": "operation", "part": [
            {"name": "type", "valueCode": "move"},
            {"name": "path", "valueString": "Patient.name"},
            {"name": "source", "valueInteger": 1},
            {"name": "destination", "valueInteger": 0}
        ]})]),
    )
    .await;
    assert_no_body(&moved);
    assert_eq!(
        stored(&server, "p1").await["name"],
        json!([{"family": "Poe"}, {"family": "Doe"}])
    );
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

    for op in ["copy", "move"] {
        let refused = patch(
            &server,
            UPDATE_SEARCH,
            &url,
            JSON_PATCH,
            Some("return=minimal"),
            relocate_family(op, "/name/0/text"),
        )
        .await;
        assert_read_refused(&refused);
        assert!(stored(&server, "p1").await["name"][0].get("text").is_none());
    }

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

    let copied = patch(
        &server,
        UPDATE_READ_P2,
        "/Patient/p1",
        JSON_PATCH,
        Some("return=minimal"),
        relocate_family("copy", "/name/0/text"),
    )
    .await;
    assert_eq!(
        copied.status_code(),
        StatusCode::FORBIDDEN,
        "{}",
        copied.text()
    );
    assert!(
        copied.text().contains("patient/ scope"),
        "{}",
        copied.text()
    );
    assert!(stored(&server, "p1").await["name"][0].get("text").is_none());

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

    let own_copy = patch(
        &server,
        UPDATE_READ_P2,
        "/Patient/p2",
        JSON_PATCH,
        None,
        relocate_family("copy", "/name/0/text"),
    )
    .await;
    assert_eq!(
        own_copy.status_code(),
        StatusCode::OK,
        "{}",
        own_copy.text()
    );
    assert_eq!(own_copy.json::<Value>()["name"][0]["text"], "Roe");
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

/// The name of the Organization contained in a resource stored by
/// [`seed_container`]. No request of these tests sends it after the seed.
const CONTAINED_NAME: &str = "Zebrafinch Clinic";

/// Stores `Patient/{id}` with a contained Organization named
/// [`CONTAINED_NAME`].
async fn seed_container(server: &TestServer, id: &str, mrn: &str) {
    let response = server
        .put(&format!("/Patient/{id}"))
        .add_header(AUTHORIZATION, bearer(SYSTEM))
        .json(&json!({
            "resourceType": "Patient",
            "id": id,
            "identifier": [{"system": "https://example.org/mrn", "value": mrn}],
            "contained": [{
                "resourceType": "Organization",
                "id": "org",
                "name": CONTAINED_NAME
            }],
            "managingOrganization": {"reference": "#org"}
        }))
        .await;
    assert!(
        response.status_code().is_success(),
        "seed Patient/{id}: {}",
        response.text()
    );
}

/// A JSON Patch that re-types the contained Organization: its `name`, a
/// string, is then read as a Practitioner's list of names.
fn retype_contained() -> Value {
    json!([{"op": "replace", "path": "/contained/0/resourceType", "value": "Practitioner"}])
}

/// [`retype_contained`] as a FHIRPath Patch operation.
fn fhirpath_retype_contained() -> Value {
    json!({"name": "operation", "part": [
        {"name": "type", "valueCode": "replace"},
        {"name": "path", "valueString": "Patient.contained[0].resourceType"},
        {"name": "value", "valueString": "Practitioner"}
    ]})
}

/// The issues of `outcome` keep what locates and classifies them, and carry
/// the fixed sentence in place of their text.
fn assert_issue_text_withheld(outcome: &Value) {
    assert_eq!(outcome["resourceType"], "OperationOutcome", "{outcome}");
    let issues = outcome["issue"].as_array().expect("issues");
    assert!(!issues.is_empty(), "{outcome}");
    for issue in issues {
        assert!(issue["severity"].is_string(), "{issue}");
        assert!(issue["code"].is_string(), "{issue}");
        assert!(issue.get("diagnostics").is_none(), "{issue}");
        let text = issue["details"]["text"].as_str().unwrap_or_default();
        assert!(text.contains("is withheld"), "{issue}");
    }
    assert!(
        issues.iter().any(|issue| issue["expression"].is_array()),
        "{outcome}"
    );
    assert!(!outcome.to_string().contains(CONTAINED_NAME), "{outcome}");
}

/// The issues of `outcome` are answered as the validator wrote them, the
/// quoted stored value included.
fn assert_issue_text_kept(outcome: &Value) {
    let text = outcome.to_string();
    assert!(text.contains(CONTAINED_NAME), "{text}");
    assert!(!text.contains("is withheld"), "{text}");
}

fn assert_unprocessable(response: &TestResponse) {
    assert_eq!(
        response.status_code(),
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        response.text()
    );
}

#[tokio::test]
async fn a_validation_failure_quotes_no_stored_value_without_read() {
    let server = enforcing_server().await;
    seed_container(&server, "c1", "33333").await;
    let before = stored(&server, "c1").await;

    for (content_type, document) in [
        (JSON_PATCH, retype_contained()),
        (FHIRPATH_PATCH, fhirpath(vec![fhirpath_retype_contained()])),
    ] {
        for prefer in [None, Some("return=OperationOutcome")] {
            let invalid = patch(
                &server,
                UPDATE,
                "/Patient/c1",
                content_type,
                prefer,
                document.clone(),
            )
            .await;
            assert_unprocessable(&invalid);
            assert!(
                !invalid.text().contains(CONTAINED_NAME),
                "{content_type}: {}",
                invalid.text()
            );
            assert_issue_text_withheld(&invalid.json());
        }
    }
    assert_eq!(stored(&server, "c1").await, before);
}

#[tokio::test]
async fn a_validation_failure_keeps_its_text_for_a_token_that_may_read() {
    let server = enforcing_server().await;
    seed_container(&server, "c1", "33333").await;
    let before = stored(&server, "c1").await;

    for (content_type, document) in [
        (JSON_PATCH, retype_contained()),
        (FHIRPATH_PATCH, fhirpath(vec![fhirpath_retype_contained()])),
    ] {
        let invalid = patch(
            &server,
            UPDATE_READ,
            "/Patient/c1",
            content_type,
            None,
            document,
        )
        .await;
        assert_unprocessable(&invalid);
        assert_issue_text_kept(&invalid.json());
    }
    assert_eq!(stored(&server, "c1").await, before);
}

#[tokio::test]
async fn a_conditional_patch_validation_failure_is_judged_the_same_way() {
    let server = enforcing_server().await;
    seed_container(&server, "c1", "33333").await;
    let url = "/Patient?identifier=https://example.org/mrn|33333";

    let withheld = patch(
        &server,
        UPDATE_SEARCH,
        url,
        JSON_PATCH,
        None,
        retype_contained(),
    )
    .await;
    assert_unprocessable(&withheld);
    assert_issue_text_withheld(&withheld.json());

    let kept = patch(
        &server,
        UPDATE_READ,
        url,
        JSON_PATCH,
        None,
        retype_contained(),
    )
    .await;
    assert_unprocessable(&kept);
    assert_issue_text_kept(&kept.json());
}

#[tokio::test]
async fn a_bundle_patch_validation_failure_is_judged_the_same_way() {
    let server = enforcing_server().await;
    seed_container(&server, "c1", "33333").await;
    let before = stored(&server, "c1").await;
    let entry = || {
        json!({
            "request": {"method": "PATCH", "url": "Patient/c1"},
            "resource": fhirpath(vec![fhirpath_retype_contained()])
        })
    };
    // A batch answers per entry; a transaction fails whole, with the entry's
    // status and outcome.
    let outcome_of = |kind: &str, response: &TestResponse| -> Value {
        let body: Value = response.json();
        if kind == "batch" {
            assert_eq!(
                response.status_code(),
                StatusCode::OK,
                "{}",
                response.text()
            );
            assert!(entry_status(&body).starts_with("422"), "{body}");
            assert!(body["entry"][0].get("resource").is_none(), "{body}");
            body["entry"][0]["response"]["outcome"].clone()
        } else {
            assert_unprocessable(response);
            body
        }
    };

    for kind in ["batch", "transaction"] {
        let withheld = post_bundle(&server, UPDATE, kind, entry()).await;
        assert!(
            !withheld.text().contains(CONTAINED_NAME),
            "{kind}: {}",
            withheld.text()
        );
        assert_issue_text_withheld(&outcome_of(kind, &withheld));

        let kept = post_bundle(&server, UPDATE_READ, kind, entry()).await;
        assert_issue_text_kept(&outcome_of(kind, &kept));
    }
    assert_eq!(stored(&server, "c1").await, before);
}

#[tokio::test]
async fn a_patient_read_scope_keeps_the_text_for_the_launch_patient_only() {
    let server = enforcing_server().await;
    seed_container(&server, "c1", "33333").await;
    seed_container(&server, "p2", "22222").await;

    let other = patch(
        &server,
        UPDATE_READ_P2,
        "/Patient/c1",
        JSON_PATCH,
        None,
        retype_contained(),
    )
    .await;
    assert_unprocessable(&other);
    assert_issue_text_withheld(&other.json());

    let own = patch(
        &server,
        UPDATE_READ_P2,
        "/Patient/p2",
        JSON_PATCH,
        None,
        retype_contained(),
    )
    .await;
    assert_unprocessable(&own);
    assert_issue_text_kept(&own.json());
}

#[cfg(feature = "R5")]
const R5_JSON: &str = "application/fhir+json; fhirVersion=5.0";

/// Stores `Patient/p5` (family `Doe`) as R5: a Bundle carries a JSON Patch
/// as a `Binary` from R5 on.
#[cfg(feature = "R5")]
async fn seed_r5_patient(server: &TestServer) {
    let response = server
        .put("/Patient/p5")
        .add_header(AUTHORIZATION, bearer(SYSTEM))
        .add_header(header::CONTENT_TYPE, HeaderValue::from_static(R5_JSON))
        .bytes(patient("p5", "55555", "Doe").to_string().into())
        .await;
    assert!(
        response.status_code().is_success(),
        "seed Patient/p5: {}",
        response.text()
    );
}

#[cfg(feature = "R5")]
async fn post_r5_json_patch_entry(
    server: &TestServer,
    token: &str,
    kind: &str,
    document: Value,
) -> TestResponse {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let bundle = json!({"resourceType": "Bundle", "type": kind, "entry": [{
        "request": {"method": "PATCH", "url": "Patient/p5"},
        "resource": {
            "resourceType": "Binary",
            "contentType": "application/json-patch+json",
            "data": STANDARD.encode(document.to_string())
        }
    }]});
    server
        .post("/")
        .add_header(AUTHORIZATION, bearer(token))
        .add_header(header::CONTENT_TYPE, HeaderValue::from_static(R5_JSON))
        .bytes(bundle.to_string().into())
        .await
}

#[cfg(feature = "R5")]
#[tokio::test]
async fn a_bundle_json_patch_copy_or_move_needs_read() {
    for kind in ["batch", "transaction"] {
        for op in ["copy", "move"] {
            let server = server().await;
            seed_r5_patient(&server).await;
            let before = stored(&server, "p5").await;

            let refused = post_r5_json_patch_entry(
                &server,
                UPDATE,
                kind,
                relocate_family(op, "/name/0/text"),
            )
            .await;
            if kind == "batch" {
                assert_eq!(refused.status_code(), StatusCode::OK, "{}", refused.text());
                let body: Value = refused.json();
                assert!(
                    entry_status(&body).starts_with("403"),
                    "{kind} {op}: {body}"
                );
                let outcome = body["entry"][0]["response"]["outcome"].to_string();
                assert!(outcome.contains("read on Patient"), "{outcome}");
                assert!(outcome.contains("relocates"), "{outcome}");
                assert!(!body.to_string().contains("Doe"), "{body}");
            } else {
                assert_read_refused(&refused);
                assert!(refused.text().contains("relocates"), "{}", refused.text());
            }
            assert_eq!(stored(&server, "p5").await, before, "{kind} {op}");

            let processed = post_r5_json_patch_entry(
                &server,
                UPDATE_READ,
                kind,
                relocate_family(op, "/name/0/text"),
            )
            .await;
            assert_eq!(
                processed.status_code(),
                StatusCode::OK,
                "{kind} {op}: {}",
                processed.text()
            );
            let body: Value = processed.json();
            assert!(
                entry_status(&body).starts_with("200"),
                "{kind} {op}: {body}"
            );
            assert_eq!(
                body["entry"][0]["resource"]["name"][0]["text"], "Doe",
                "{kind} {op}: {body}"
            );
        }
    }
}

/// Stores a Patient profile that fixes `name.family` to `family`, and returns
/// its canonical URL.
async fn seed_family_profile(server: &TestServer, id: &str, family: &str) -> String {
    let url = format!("http://example.org/fhir/StructureDefinition/{id}");
    let response = server
        .put(&format!("/StructureDefinition/{id}"))
        .add_header(AUTHORIZATION, bearer(SYSTEM))
        .json(&json!({
            "resourceType": "StructureDefinition",
            "id": id,
            "url": url,
            "name": id.replace('-', ""),
            "status": "active",
            "kind": "resource",
            "abstract": false,
            "type": "Patient",
            "baseDefinition": "http://hl7.org/fhir/StructureDefinition/Patient",
            "derivation": "constraint",
            "differential": {"element": [{
                "id": "Patient.name.family",
                "path": "Patient.name.family",
                "fixedString": family
            }]}
        }))
        .await;
    assert!(
        response.status_code().is_success(),
        "seed StructureDefinition/{id}: {}",
        response.text()
    );
    url
}

async fn meta_add_profile(
    server: &TestServer,
    token: &str,
    id: &str,
    profile: &str,
) -> TestResponse {
    server
        .post(&format!("/Patient/{id}/$meta-add"))
        .add_header(AUTHORIZATION, bearer(token))
        .json(&json!({
            "resourceType": "Parameters",
            "parameter": [{"name": "meta", "valueMeta": {"profile": [profile]}}]
        }))
        .await
}

/// `$meta-add` validates the stored resource with the claimed profile, so its
/// `422` is judged like a PATCH's (#3883): `Patient/p1` stores family `Doe`,
/// and the profile fixes it to another value.
#[tokio::test]
async fn a_meta_add_validation_failure_quotes_no_stored_value_without_read() {
    let server = enforcing_server().await;
    let profile = seed_family_profile(&server, "family-fixed", "Zzz").await;
    let before = stored(&server, "p1").await;

    let withheld = meta_add_profile(&server, UPDATE, "p1", &profile).await;
    assert_unprocessable(&withheld);
    let outcome: Value = withheld.json();
    assert!(!withheld.text().contains("Doe"), "{outcome}");
    let issues = outcome["issue"].as_array().expect("issues");
    assert!(!issues.is_empty(), "{outcome}");
    for issue in issues {
        assert!(issue["code"].is_string(), "{issue}");
        assert!(issue.get("diagnostics").is_none(), "{issue}");
        let text = issue["details"]["text"].as_str().unwrap_or_default();
        assert!(text.contains("is withheld"), "{issue}");
    }
    assert!(
        issues.iter().any(|issue| issue["expression"].is_array()),
        "{outcome}"
    );

    let kept = meta_add_profile(&server, UPDATE_READ, "p1", &profile).await;
    assert_unprocessable(&kept);
    assert!(kept.text().contains("Doe"), "{}", kept.text());
    assert!(!kept.text().contains("is withheld"), "{}", kept.text());

    // A `patient/` read grant keeps the text for the launch patient only.
    let other = meta_add_profile(&server, UPDATE_READ_P2, "p1", &profile).await;
    assert_unprocessable(&other);
    assert!(other.text().contains("is withheld"), "{}", other.text());
    let own = meta_add_profile(&server, UPDATE_READ_P2, "p2", &profile).await;
    assert_unprocessable(&own);
    assert!(own.text().contains("Roe"), "{}", own.text());

    assert_eq!(stored(&server, "p1").await, before);
}
