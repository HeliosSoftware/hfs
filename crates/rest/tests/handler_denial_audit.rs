//! A `403` a handler decides after the authorization middleware granted the
//! request leaves a denial AuditEvent (#3038): outcome `8`, naming the caller,
//! the resource type and the handler's reason, recorded after the grant. A
//! granted request that succeeds leaves the grant alone, and a refused Bundle
//! entry is recorded by the batch handler's own per-entry event.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::TestServer;
use helios_audit::{AuditConfig, AuditMiddlewareState, AuditSink, ExclusionFilter};
use helios_auth::{AuthConfig, AuthError, AuthProvider, LaunchContext, Principal, ScopeSet};
use helios_fhir::r4::AuditEvent;
use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
use helios_rest::{AuthMiddlewareState, ServerConfig};
use serde_json::{Value, json};

/// `system/*.cruds`: seeds the data.
const SYSTEM: &str = "system-token";
/// `system/Patient.cud`: writes Patients and may not search them.
const WRITE: &str = "write-token";
/// `patient/Patient.cruds` with `patient = p1`.
const P1: &str = "p1-token";

const AUTHORIZATION: HeaderName = HeaderName::from_static("authorization");
const IF_NONE_EXIST: HeaderName = HeaderName::from_static("if-none-exist");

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

    /// The scope decisions: the events whose `outcomeDesc` starts with
    /// `Granted:` or `Forbidden:`, oldest first.
    fn decisions(&self) -> Vec<Value> {
        self.all()
            .into_iter()
            .filter(|e| {
                e["outcomeDesc"]
                    .as_str()
                    .is_some_and(|d| d.starts_with("Granted:") || d.starts_with("Forbidden:"))
            })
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
        let (scopes, patient) = match token {
            SYSTEM => ("system/*.cruds", None),
            WRITE => ("system/Patient.cud", None),
            P1 => ("patient/Patient.cruds", Some("p1")),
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

fn bearer(token: &str) -> HeaderValue {
    HeaderValue::from_str(&format!("Bearer {token}")).unwrap()
}

fn patient() -> Value {
    json!({
        "resourceType": "Patient",
        "identifier": [{"system": "https://example.org/mrn", "value": "11111"}],
        "name": [{"family": "Doe"}]
    })
}

/// The server with `Patient/p1` and `Patient/p2` stored, the sink the
/// authorization middleware records to, and the sink the audit middleware and
/// the handlers record to. Both sinks are empty when this returns.
async fn server() -> (TestServer, CollectorSink, CollectorSink) {
    let backend = SqliteBackend::with_config(
        ":memory:",
        SqliteBackendConfig {
            data_dir: Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data")),
            ..Default::default()
        },
    )
    .expect("in-memory sqlite");
    backend.init_schema().expect("init schema");
    let authz_sink = CollectorSink::default();
    let handler_sink = CollectorSink::default();
    let auth = Arc::new(AuthMiddlewareState {
        provider: Arc::new(StubProvider),
        config: Arc::new(AuthConfig::default()),
        audit_sink: Arc::new(authz_sink.clone()),
        audit_source_observer: "Device/test".to_string(),
        audit_exclusion_filter: ExclusionFilter::new(vec![]),
        tenant_url_routing: false,
        sessions: None,
        public_base_url: "http://localhost:8080".to_string(),
        trusted_proxies: Default::default(),
    });
    let audit = Arc::new(AuditMiddlewareState {
        sink: Arc::new(handler_sink.clone()),
        config: AuditConfig::default(),
        exclusion_filter: ExclusionFilter::new(Vec::new()),
    });
    let app = helios_rest::create_app_with_auth(
        backend,
        ServerConfig::for_testing(),
        AuthConfig::default(),
        Some(auth),
        Some(audit),
    );
    let server = TestServer::new(app).expect("test server");

    for id in ["p1", "p2"] {
        let mut seed = patient();
        seed["id"] = json!(id);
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
    authz_sink.clear();
    handler_sink.clear();
    (server, authz_sink, handler_sink)
}

/// Checks `decisions` to be a grant followed by one denial of `operation` on
/// Patient for the caller holding `token`, and returns the denial's
/// description.
fn grant_then_denial(decisions: &[Value], operation: &str, token: &str) -> String {
    assert_eq!(decisions.len(), 2, "a grant and a denial: {decisions:#?}");
    let (grant, denial) = (&decisions[0], &decisions[1]);
    assert_eq!(grant["outcome"], "0", "{grant}");
    assert_eq!(
        grant["outcomeDesc"],
        format!("Granted: {operation} on Patient"),
        "{grant}"
    );
    assert_eq!(denial["outcome"], "8", "{denial}");
    assert_eq!(denial["action"], "E", "{denial}");
    assert_eq!(
        denial["agent"][0]["who"]["identifier"]["value"],
        format!("sub-{token}"),
        "{denial}"
    );
    let desc = denial["outcomeDesc"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        desc.starts_with(&format!("Forbidden: {operation} on Patient: ")),
        "{desc}"
    );
    desc
}

#[tokio::test]
async fn a_conditional_create_refused_for_lack_of_search_leaves_a_denial() {
    let (server, authz_sink, _handler_sink) = server().await;

    let response = server
        .post("/Patient")
        .add_header(AUTHORIZATION, bearer(WRITE))
        .add_header(
            IF_NONE_EXIST,
            HeaderValue::from_static("identifier=https://example.org/mrn|11111"),
        )
        .json(&patient())
        .await;
    assert_eq!(
        response.status_code(),
        StatusCode::FORBIDDEN,
        "{}",
        response.text()
    );

    let desc = grant_then_denial(&authz_sink.decisions(), "create", WRITE);
    assert!(desc.contains("search on Patient"), "{desc}");
}

#[tokio::test]
async fn a_compartment_refusal_in_a_handler_leaves_a_denial() {
    let (server, authz_sink, _handler_sink) = server().await;

    let response = server
        .get("/Patient/p2")
        .add_header(AUTHORIZATION, bearer(P1))
        .await;
    assert_eq!(
        response.status_code(),
        StatusCode::FORBIDDEN,
        "{}",
        response.text()
    );

    grant_then_denial(&authz_sink.decisions(), "read", P1);
}

#[tokio::test]
async fn a_granted_request_that_succeeds_leaves_no_denial() {
    let (server, authz_sink, _handler_sink) = server().await;

    let response = server
        .get("/Patient/p1")
        .add_header(AUTHORIZATION, bearer(P1))
        .await;
    assert_eq!(
        response.status_code(),
        StatusCode::OK,
        "{}",
        response.text()
    );

    let decisions = authz_sink.decisions();
    assert_eq!(decisions.len(), 1, "{decisions:#?}");
    assert_eq!(decisions[0]["outcome"], "0", "{decisions:#?}");
    assert!(authz_sink.denials().is_empty(), "{:#?}", authz_sink.all());
}

#[tokio::test]
async fn a_refusal_by_the_middleware_is_recorded_once() {
    let (server, authz_sink, _handler_sink) = server().await;

    let response = server
        .get("/Patient")
        .add_header(AUTHORIZATION, bearer(WRITE))
        .await;
    assert_eq!(
        response.status_code(),
        StatusCode::FORBIDDEN,
        "{}",
        response.text()
    );

    let denials = authz_sink.denials();
    assert_eq!(denials.len(), 1, "{denials:#?}");
    assert_eq!(
        denials[0]["outcomeDesc"], "Forbidden: search on Patient",
        "{denials:#?}"
    );
}

#[tokio::test]
async fn a_refused_batch_entry_leaves_a_denial() {
    let (server, _authz_sink, handler_sink) = server().await;

    let bundle = json!({"resourceType": "Bundle", "type": "batch", "entry": [{
        "request": {
            "method": "POST",
            "url": "Patient",
            "ifNoneExist": "identifier=https://example.org/mrn|11111"
        },
        "resource": patient()
    }]});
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
        if !handler_sink.denials().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let denials = handler_sink.denials();
    assert_eq!(denials.len(), 1, "{:#?}", handler_sink.all());
}
