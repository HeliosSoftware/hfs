//! History under SMART scopes (#2980), as SMART App Launch 2.2 assigns it:
//! instance history and vread need `read` (`r`) on the type; type history
//! needs `search` (`s`) on the type, and system history `search` on every type
//! (a wildcard). A batch or transaction `GET` entry is judged as the direct
//! request is.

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

const INSTANCE_HISTORY: &str = "Patient/p1/_history";
const VREAD: &str = "Patient/p1/_history/1";
const TYPE_HISTORY: &str = "Patient/_history";
const SYSTEM_HISTORY: &str = "_history";

/// The URLs every token is tried on, in this order.
const URLS: [&str; 4] = [INSTANCE_HISTORY, VREAD, TYPE_HISTORY, SYSTEM_HISTORY];

/// Each token's scopes, `patient` launch claim, and the status it gets on
/// [`URLS`].
const CASES: &[(&str, Option<&str>, [u16; 4])] = &[
    ("system/Patient.r", None, [200, 200, 403, 403]),
    ("system/Patient.s", None, [403, 403, 200, 403]),
    ("system/Patient.rs", None, [200, 200, 200, 403]),
    ("system/*.r", None, [200, 200, 403, 403]),
    ("system/*.s", None, [403, 403, 200, 200]),
    ("system/*.rs", None, [200, 200, 200, 200]),
    // A `patient/` grant reaches the launch patient's own history; type and
    // system history cannot be confined to the compartment, so even `.rs` is
    // refused them.
    ("patient/Patient.r", Some("p1"), [200, 200, 403, 403]),
    ("patient/Patient.rs", Some("p1"), [200, 200, 403, 403]),
];

struct StubProvider;

#[async_trait]
impl AuthProvider for StubProvider {
    async fn authenticate(&self, authorization_header: &str) -> Result<Principal, AuthError> {
        let token = authorization_header
            .strip_prefix("Bearer ")
            .ok_or(AuthError::InvalidSignature)?;
        let (scopes, patient) = if token == SYSTEM {
            ("system/*.cruds", None)
        } else {
            CASES
                .iter()
                .find(|(scopes, _, _)| *scopes == token)
                .map(|(scopes, patient, _)| (*scopes, *patient))
                .ok_or(AuthError::InvalidSignature)?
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

/// The stub provider takes the scope string itself as the bearer token.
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

/// Two versions of `Patient/p1` and one of `Patient/p2`.
async fn seeded() -> TestServer {
    let server = server();
    for (id, family) in [("p1", "Doe"), ("p1", "Roe"), ("p2", "Poe")] {
        let response = server
            .put(&format!("/Patient/{id}"))
            .add_header(AUTHORIZATION, bearer(SYSTEM))
            .json(&json!({"resourceType": "Patient", "id": id, "name": [{"family": family}]}))
            .await;
        assert!(response.status_code().is_success(), "{}", response.text());
    }
    server
}

fn bundle(kind: &str, url: &str) -> Value {
    json!({
        "resourceType": "Bundle",
        "type": kind,
        "entry": [{"request": {"method": "GET", "url": url}}]
    })
}

/// Status of the single entry of a Bundle response, as a number.
fn entry_status(body: &Value) -> u16 {
    body["entry"][0]["response"]["status"]
        .as_str()
        .and_then(|status| status.get(..3))
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("entry without a status: {body}"))
}

#[tokio::test]
async fn direct_history_requests_need_read_on_the_instance_and_search_on_the_type() {
    let server = seeded().await;
    for (token, _, expected) in CASES {
        for (url, expected) in URLS.iter().zip(expected) {
            let response = server
                .get(&format!("/{url}"))
                .add_header(AUTHORIZATION, bearer(token))
                .await;
            assert_eq!(
                response.status_code().as_u16(),
                *expected,
                "{token} GET /{url}: {}",
                response.text()
            );
        }
    }
}

#[tokio::test]
async fn batch_history_entries_are_judged_like_the_direct_requests() {
    let server = seeded().await;
    for (token, _, expected) in CASES {
        for (url, expected) in URLS.iter().zip(expected) {
            let response = server
                .post("/")
                .add_header(AUTHORIZATION, bearer(token))
                .json(&bundle("batch", url))
                .await;
            assert_eq!(
                response.status_code(),
                StatusCode::OK,
                "{}",
                response.text()
            );
            let body = response.json::<Value>();
            assert_eq!(
                entry_status(&body),
                *expected,
                "{token} batch {url}: {body}"
            );
            if *expected == 403 {
                assert_eq!(
                    body["entry"][0]["response"]["outcome"]["issue"][0]["code"], "forbidden",
                    "{token} batch {url}: {body}"
                );
            }
        }
    }
}

#[tokio::test]
async fn transaction_history_entries_are_judged_like_the_direct_requests() {
    let server = seeded().await;
    for (token, _, expected) in CASES {
        for (url, expected) in URLS.iter().zip(expected) {
            let response = server
                .post("/")
                .add_header(AUTHORIZATION, bearer(token))
                .json(&bundle("transaction", url))
                .await;
            if *expected == 403 {
                // A refused entry refuses the whole transaction.
                assert_eq!(
                    response.status_code(),
                    StatusCode::FORBIDDEN,
                    "{token} transaction {url}: {}",
                    response.text()
                );
            } else {
                assert_eq!(
                    response.status_code(),
                    StatusCode::OK,
                    "{token} transaction {url}: {}",
                    response.text()
                );
                let body = response.json::<Value>();
                assert_eq!(
                    entry_status(&body),
                    *expected,
                    "{token} transaction {url}: {body}"
                );
            }
        }
    }
}

#[tokio::test]
async fn a_read_only_grant_does_not_list_the_type_through_its_history() {
    let server = seeded().await;
    // The search is refused...
    let search = server
        .get("/Patient")
        .add_header(AUTHORIZATION, bearer("system/Patient.r"))
        .await;
    assert_eq!(search.status_code(), StatusCode::FORBIDDEN);
    // ...and so is the type history that would list the same resources.
    let history = server
        .get("/Patient/_history")
        .add_header(AUTHORIZATION, bearer("system/Patient.r"))
        .await;
    assert_eq!(history.status_code(), StatusCode::FORBIDDEN);

    // A search grant sees every Patient in the type history.
    let history = server
        .get("/Patient/_history")
        .add_header(AUTHORIZATION, bearer("system/Patient.s"))
        .await;
    assert_eq!(history.status_code(), StatusCode::OK, "{}", history.text());
    let body = history.json::<Value>();
    assert_eq!(body["type"], "history", "{body}");
    let mut ids: Vec<&str> = body["entry"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["resource"]["id"].as_str())
        .collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids, ["p1", "p2"], "{body}");
}
