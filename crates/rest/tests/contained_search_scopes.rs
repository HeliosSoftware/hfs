//! A `_contained` search with `_containedType=container` (the default)
//! returns the resources that *contain* a match, and those can be of any
//! type and belong to any patient. Each one is judged against the token, as
//! an included resource is: its type must be one the token may search, and
//! under a `patient/` scope it must be in the launch patient's compartment
//! (GHSA-hjqv-wmqg-j54h).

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

/// `system/*.cruds`: seeds the data, and may read every container.
const SYSTEM: &str = "system-token";
/// `system/Observation.rs`: no grant on DiagnosticReport.
const OBSERVATION: &str = "observation-token";
/// `system/Observation.rs system/DiagnosticReport.r`: may read a
/// DiagnosticReport by id, but not search the type.
const OBSERVATION_REPORT_READ: &str = "observation-report-read-token";
/// `system/Observation.rs system/DiagnosticReport.rs`.
const OBSERVATION_REPORT: &str = "observation-report-token";
/// `patient/Observation.rs`, launch patient `p1`.
const P1_OBSERVATION: &str = "p1-observation-token";
/// `patient/*.rs`, launch patient `p1`.
const P1_ALL: &str = "p1-all-token";
/// `system/Observation.rs patient/DiagnosticReport.rs`, launch patient `p1`:
/// the searched type is unconfined, the container type is not.
const OBSERVATION_P1_REPORT: &str = "observation-p1-report-token";
/// `patient/Patient.rs`, launch patient `p1`.
const P1_PATIENT: &str = "p1-patient-token";

struct StubProvider;

#[async_trait]
impl AuthProvider for StubProvider {
    async fn authenticate(&self, authorization_header: &str) -> Result<Principal, AuthError> {
        let token = authorization_header
            .strip_prefix("Bearer ")
            .ok_or(AuthError::InvalidSignature)?;
        let (scopes, patient) = match token {
            SYSTEM => ("system/*.cruds", None),
            OBSERVATION => ("system/Observation.rs", None),
            OBSERVATION_REPORT_READ => ("system/Observation.rs system/DiagnosticReport.r", None),
            OBSERVATION_REPORT => ("system/Observation.rs system/DiagnosticReport.rs", None),
            P1_OBSERVATION => ("patient/Observation.rs", Some("p1")),
            P1_ALL => ("patient/*.rs", Some("p1")),
            OBSERVATION_P1_REPORT => (
                "system/Observation.rs patient/DiagnosticReport.rs",
                Some("p1"),
            ),
            P1_PATIENT => ("patient/Patient.rs", Some("p1")),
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

/// A contained Observation about `patient`, matched by `code=inner`.
fn inner(local_id: &str, patient: &str) -> Value {
    json!({
        "resourceType": "Observation",
        "id": local_id,
        "status": "final",
        "code": {"coding": [{"system": "http://example.org/codes", "code": "inner"}]},
        "subject": {"reference": format!("Patient/{patient}")}
    })
}

/// Four containers, each holding one contained Observation about `p1`:
///
/// - `Observation/own-observation` and `DiagnosticReport/own-report` are
///   `p1`'s;
/// - `Observation/other-observation` and `DiagnosticReport/other-report` are
///   `p2`'s.
async fn seed(server: &TestServer) {
    for patient in ["p1", "p2"] {
        put(
            server,
            &format!("/Patient/{patient}"),
            json!({"resourceType": "Patient", "id": patient}),
        )
        .await;
    }
    for (id, patient) in [("own-observation", "p1"), ("other-observation", "p2")] {
        put(
            server,
            &format!("/Observation/{id}"),
            json!({
                "resourceType": "Observation",
                "id": id,
                "status": "final",
                "code": {"coding": [{"system": "http://example.org/codes", "code": "outer"}]},
                "subject": {"reference": format!("Patient/{patient}")},
                "contained": [inner("c1", "p1")],
                "hasMember": [{"reference": "#c1"}]
            }),
        )
        .await;
    }
    for (id, patient) in [("own-report", "p1"), ("other-report", "p2")] {
        put(
            server,
            &format!("/DiagnosticReport/{id}"),
            json!({
                "resourceType": "DiagnosticReport",
                "id": id,
                "status": "final",
                "code": {"text": "panel"},
                "subject": {"reference": format!("Patient/{patient}")},
                "contained": [inner("c1", "p1")],
                "result": [{"reference": "#c1"}]
            }),
        )
        .await;
    }
}

/// The `Type/id` of every entry, sorted.
fn entries(body: &Value) -> Vec<String> {
    let mut found: Vec<String> = body["entry"]
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .map(|e| {
                    format!(
                        "{}/{}",
                        e["resource"]["resourceType"].as_str().unwrap_or("?"),
                        e["resource"]["id"].as_str().unwrap_or("?")
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    found.sort();
    found
}

async fn search(server: &TestServer, token: &str, path: &str) -> Value {
    let response = get(server, token, path).await;
    assert_eq!(
        response.status_code(),
        StatusCode::OK,
        "{path}: {}",
        response.text()
    );
    response.json()
}

const ALL: [&str; 4] = [
    "DiagnosticReport/other-report",
    "DiagnosticReport/own-report",
    "Observation/other-observation",
    "Observation/own-observation",
];

#[tokio::test]
async fn a_token_that_may_search_every_type_gets_every_container() {
    let server = server();
    seed(&server).await;
    for path in [
        "/Observation?_contained=true&code=inner",
        "/Observation?_contained=true&_containedType=container&code=inner",
    ] {
        let body = search(&server, SYSTEM, path).await;
        assert_eq!(entries(&body), ALL, "{path}");
    }
    let body = search(
        &server,
        SYSTEM,
        "/Observation?_contained=true&code=inner&_total=accurate",
    )
    .await;
    assert_eq!(body["total"], 4, "{body}");
}

#[tokio::test]
async fn containers_of_a_type_the_token_may_not_search_are_withheld() {
    let server = server();
    seed(&server).await;
    for token in [OBSERVATION, OBSERVATION_REPORT_READ] {
        for path in [
            "/Observation?_contained=true&code=inner",
            "/Observation?_contained=true&_containedType=container&code=inner",
            "/Observation?_contained=both&code=inner",
        ] {
            let body = search(&server, token, path).await;
            assert_eq!(
                entries(&body),
                [
                    "Observation/other-observation",
                    "Observation/own-observation"
                ],
                "{token} {path}"
            );
        }
    }
    let body = search(
        &server,
        OBSERVATION_REPORT,
        "/Observation?_contained=true&code=inner",
    )
    .await;
    assert_eq!(entries(&body), ALL);
}

/// The backend's total counts every container, the withheld ones too.
#[tokio::test]
async fn no_total_is_given_when_containers_can_be_withheld() {
    let server = server();
    seed(&server).await;
    for token in [OBSERVATION, P1_ALL] {
        for path in [
            "/Observation?_contained=true&code=inner&_total=accurate",
            "/Observation?_contained=true&code=inner&_summary=count",
        ] {
            let body = search(&server, token, path).await;
            assert!(body.get("total").is_none(), "{token} {path}: {body}");
        }
    }
    // The contained resources themselves are of the searched type.
    let body = search(
        &server,
        OBSERVATION,
        "/Observation?_contained=true&_containedType=contained&code=inner&_total=accurate",
    )
    .await;
    assert_eq!(body["total"], 4, "{body}");
}

#[tokio::test]
async fn a_patient_scope_gets_only_the_launch_patients_containers() {
    let server = server();
    seed(&server).await;
    for path in [
        "/Observation?_contained=true&code=inner",
        "/Patient/p1/Observation?_contained=true&code=inner",
    ] {
        let body = search(&server, P1_OBSERVATION, path).await;
        assert_eq!(entries(&body), ["Observation/own-observation"], "{path}");

        let body = search(&server, P1_ALL, path).await;
        assert_eq!(
            entries(&body),
            ["DiagnosticReport/own-report", "Observation/own-observation"],
            "{path}"
        );
    }
}

/// The searched type is granted by a `system/` scope, the container type only
/// by a `patient/` scope: each container is judged by its own type's grant.
#[tokio::test]
async fn a_container_type_granted_by_a_patient_scope_is_confined() {
    let server = server();
    seed(&server).await;
    let body = search(
        &server,
        OBSERVATION_P1_REPORT,
        "/Observation?_contained=true&code=inner",
    )
    .await;
    assert_eq!(
        entries(&body),
        [
            "DiagnosticReport/own-report",
            "Observation/other-observation",
            "Observation/own-observation"
        ]
    );
}

#[tokio::test]
async fn a_compartment_search_withholds_containers_too() {
    let server = server();
    seed(&server).await;
    let body = search(
        &server,
        OBSERVATION,
        "/Patient/p1/Observation?_contained=true&code=inner",
    )
    .await;
    assert_eq!(
        entries(&body),
        [
            "Observation/other-observation",
            "Observation/own-observation"
        ]
    );

    // Every member type is searched; each returns its containers.
    let body = search(&server, P1_ALL, "/Patient/p1/*?_contained=true&code=inner").await;
    let mut found = entries(&body);
    found.dedup();
    assert_eq!(
        found,
        ["DiagnosticReport/own-report", "Observation/own-observation"]
    );
}

/// Under `_contained`, `_id` names a contained resource by its local id, so
/// pinning a Patient search to the launch patient's id would select whichever
/// contained Patient happens to carry it.
#[tokio::test]
async fn a_patient_scope_may_not_search_contained_patients() {
    let server = server();
    put(
        &server,
        "/Patient/p1",
        json!({"resourceType": "Patient", "id": "p1"}),
    )
    .await;
    put(
        &server,
        "/Observation/o1",
        json!({
            "resourceType": "Observation",
            "id": "o1",
            "status": "final",
            "code": {"text": "x"},
            "subject": {"reference": "#p1"},
            "contained": [{"resourceType": "Patient", "id": "p1", "name": [{"family": "Other"}]}]
        }),
    )
    .await;
    for path in [
        "/Patient?_contained=true",
        "/Patient?_contained=true&_containedType=contained",
        "/Patient?_contained=both&_containedType=contained",
        "/Patient/p1/Patient?_contained=true&_containedType=contained",
    ] {
        let response = get(&server, P1_PATIENT, path).await;
        assert_eq!(
            response.status_code(),
            StatusCode::FORBIDDEN,
            "{path}: {}",
            response.text()
        );
    }
    let body = search(&server, P1_PATIENT, "/Patient").await;
    assert_eq!(entries(&body), ["Patient/p1"]);
}
