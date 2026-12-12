//! `_list` is judged against the token, as a chain hop is: the List it names
//! is read only when the token may read or search `List`, and under a
//! `patient/` scope only a List in the launch patient's compartment
//! contributes members.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::TestServer;
use helios_audit::ExclusionFilter;
use helios_auth::{AuthConfig, AuthError, AuthProvider, LaunchContext, Principal, ScopeSet};
use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
use helios_rest::{AuthMiddlewareState, ServerConfig};
use serde_json::{Value, json};

/// `system/*.cruds`: seeds the data.
const SYSTEM: &str = "system-token";
/// `system/*.rs`: reads and searches every type.
const SYSTEM_READ: &str = "system-read-token";
/// `system/Patient.s`: searches Patients, no grant on List.
const PATIENT_SEARCH: &str = "patient-search-token";
/// `system/Patient.s system/List.r`: searches Patients, reads Lists.
const PATIENT_SEARCH_LIST_READ: &str = "patient-search-list-read-token";
/// `patient/Patient.rs patient/Observation.rs`, launch patient `p1`: no grant
/// on List.
const P1_NO_LIST: &str = "p1-no-list-token";
/// `patient/*.rs`, launch patient `p1`.
const P1_ALL: &str = "p1-all-token";

struct StubProvider;

#[async_trait]
impl AuthProvider for StubProvider {
    async fn authenticate(&self, authorization_header: &str) -> Result<Principal, AuthError> {
        let token = authorization_header
            .strip_prefix("Bearer ")
            .ok_or(AuthError::InvalidSignature)?;
        let (scopes, patient) = match token {
            SYSTEM => ("system/*.cruds", None),
            SYSTEM_READ => ("system/*.rs", None),
            PATIENT_SEARCH => ("system/Patient.s", None),
            PATIENT_SEARCH_LIST_READ => ("system/Patient.s system/List.r", None),
            P1_NO_LIST => ("patient/Patient.rs patient/Observation.rs", Some("p1")),
            P1_ALL => ("patient/*.rs", Some("p1")),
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

fn bearer(token: &str) -> HeaderValue {
    HeaderValue::from_str(&format!("Bearer {token}")).unwrap()
}

fn server() -> TestServer {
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
    let app = helios_rest::create_app_with_auth(
        backend,
        ServerConfig::for_testing(),
        AuthConfig::default(),
        Some(auth),
        None,
    );
    TestServer::new(app).expect("test server")
}

async fn put(server: &TestServer, path: &str, body: Value) {
    let response = server
        .put(path)
        .add_header(AUTHORIZATION, bearer(SYSTEM))
        .json(&body)
        .await;
    assert!(
        response.status_code().is_success(),
        "seed {path}: {}",
        response.text()
    );
}

async fn get(server: &TestServer, token: &str, path: &str) -> axum_test::TestResponse {
    server
        .get(path)
        .add_header(AUTHORIZATION, bearer(token))
        .await
}

fn list(id: &str, subject: Option<&str>, items: &[&str]) -> Value {
    let mut list = json!({
        "resourceType": "List",
        "id": id,
        "status": "current",
        "mode": "working",
        "entry": items
            .iter()
            .map(|item| json!({"item": {"reference": item}}))
            .collect::<Vec<_>>()
    });
    if let Some(subject) = subject {
        list["subject"] = json!({"reference": subject});
    }
    list
}

/// Patients `p1` and `p2`; Observation `o1` of `p1`. Lists of `Patient/p1`:
/// `l1` (no subject), `l-p1` (subject `p1`), `l-p2` (subject `p2`). List
/// `lo-p2` (subject `p2`) holds `Observation/o1`.
async fn seeded() -> TestServer {
    let server = server();
    for id in ["p1", "p2"] {
        put(
            &server,
            &format!("/Patient/{id}"),
            json!({"resourceType": "Patient", "id": id}),
        )
        .await;
    }
    put(
        &server,
        "/Observation/o1",
        json!({
            "resourceType": "Observation",
            "id": "o1",
            "status": "final",
            "code": {"coding": [{"system": "http://loinc.org", "code": "8867-4"}]},
            "subject": {"reference": "Patient/p1"}
        }),
    )
    .await;
    put(&server, "/List/l1", list("l1", None, &["Patient/p1"])).await;
    put(
        &server,
        "/List/l-p1",
        list("l-p1", Some("Patient/p1"), &["Patient/p1"]),
    )
    .await;
    put(
        &server,
        "/List/l-p2",
        list("l-p2", Some("Patient/p2"), &["Patient/p1"]),
    )
    .await;
    put(
        &server,
        "/List/lo-p2",
        list("lo-p2", Some("Patient/p2"), &["Observation/o1"]),
    )
    .await;
    server
}

fn ids(bundle: &Value) -> Vec<String> {
    let mut ids: Vec<String> = bundle["entry"]
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .filter_map(|e| e["resource"]["id"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    ids.sort();
    ids
}

fn assert_forbidden(response: &axum_test::TestResponse, context: &str) {
    assert_eq!(
        response.status_code(),
        StatusCode::FORBIDDEN,
        "{context}: {}",
        response.text()
    );
    let outcome: Value = response.json();
    assert_eq!(outcome["resourceType"], "OperationOutcome", "{context}");
}

async fn assert_ids(server: &TestServer, token: &str, path: &str, expected: &[&str]) {
    let response = get(server, token, path).await;
    assert_eq!(
        response.status_code(),
        StatusCode::OK,
        "{token} {path}: {}",
        response.text()
    );
    assert_eq!(
        ids(&response.json()),
        expected,
        "{token} {path}: {}",
        response.text()
    );
}

#[tokio::test]
async fn a_token_without_a_list_grant_is_refused() {
    let server = seeded().await;

    for token in [PATIENT_SEARCH, P1_NO_LIST] {
        for path in ["/Patient?_list=l1", "/Patient?_list=no-such-list"] {
            assert_forbidden(&get(&server, token, path).await, &format!("{token} {path}"));
        }
    }
    assert_ids(&server, PATIENT_SEARCH, "/Patient", &["p1", "p2"]).await;
    assert_ids(&server, P1_NO_LIST, "/Patient", &["p1"]).await;
}

#[tokio::test]
async fn a_read_or_search_grant_on_list_keeps_the_answer() {
    let server = seeded().await;

    for token in [SYSTEM, SYSTEM_READ, PATIENT_SEARCH_LIST_READ] {
        assert_ids(&server, token, "/Patient?_list=l1", &["p1"]).await;
        assert_ids(&server, token, "/Patient?_list=no-such-list", &[]).await;
    }
    assert_ids(&server, SYSTEM_READ, "/Observation?_list=lo-p2", &["o1"]).await;
}

#[tokio::test]
async fn a_patient_scope_sees_only_the_members_of_its_own_lists() {
    let server = seeded().await;

    assert_ids(&server, P1_ALL, "/Patient?_list=l-p1", &["p1"]).await;
    for path in [
        "/Patient?_list=l1",
        "/Patient?_list=l-p2",
        "/Observation?_list=lo-p2",
        "/Patient/p1/Observation?_list=lo-p2",
    ] {
        assert_ids(&server, P1_ALL, path, &[]).await;
    }
    assert_ids(&server, P1_ALL, "/Observation", &["o1"]).await;
}

#[tokio::test]
async fn the_compartment_search_and_a_bundle_entry_are_judged_the_same_way() {
    let server = seeded().await;

    let path = "/Patient/p1/Observation?_list=lo-p2";
    assert_forbidden(&get(&server, P1_NO_LIST, path).await, path);
    assert_ids(&server, SYSTEM_READ, path, &["o1"]).await;

    let batch = server
        .post("/")
        .add_header(AUTHORIZATION, bearer(PATIENT_SEARCH))
        .json(&json!({
            "resourceType": "Bundle",
            "type": "batch",
            "entry": [{"request": {"method": "GET", "url": "Patient?_list=l1"}}]
        }))
        .await;
    assert_eq!(batch.status_code(), StatusCode::OK, "{}", batch.text());
    let body = batch.json::<Value>();
    let status = body["entry"][0]["response"]["status"]
        .as_str()
        .unwrap_or_default();
    assert!(status.starts_with("403"), "{body}");
    assert!(body["entry"][0]["resource"]["entry"].is_null(), "{body}");
}
