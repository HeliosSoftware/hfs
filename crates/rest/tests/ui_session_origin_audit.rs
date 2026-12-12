//! A request whose web-UI session cookie is refused because of where the
//! request came from is audited as that (#3183): outcome `8` described as a
//! cross-origin refusal, carrying the `Origin` and `Sec-Fetch-Site` the
//! request declared and naming the session's user. It used to be recorded as
//! a missing token, with no user. Which requests are refused does not change.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::extract::ConnectInfo;
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum::routing::get;
use axum::{Extension, Router};
use axum_test::TestServer;
use helios_audit::exclusion::ExclusionRule;
use helios_audit::{AuditSink, ExclusionFilter};
use helios_auth::{
    AuthConfig, AuthError, AuthProvider, LoginConfig, Principal, ScopeSet, Session,
    SessionPrincipal, SessionStore,
};
use helios_fhir::r4::AuditEvent;
use helios_rest::AuthMiddlewareState;
use helios_rest::middleware::auth::auth_middleware;
use serde_json::Value;

const GOOD_TOKEN: &str = "access-token-1";
const ISSUER: &str = "https://idp.example.com";

const COOKIE: HeaderName = HeaderName::from_static("cookie");
const SEC_FETCH_SITE: HeaderName = HeaderName::from_static("sec-fetch-site");
/// The cookie naming the seeded session: the store marks its cookie `Secure`,
/// so it carries the `__Host-` prefix (#3181).
fn session_cookie() -> HeaderValue {
    HeaderValue::from_static("__Host-hfs_session=sess-1")
}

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
    /// Every recorded event as JSON, oldest first.
    fn events(&self) -> Vec<Value> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .map(|e| serde_json::to_value(e).unwrap())
            .collect()
    }
}

/// The values of the entity details named `name`.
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

/// Accepts exactly `Bearer access-token-1`; everything else is invalid.
struct StubProvider;

#[async_trait]
impl AuthProvider for StubProvider {
    async fn authenticate(&self, authorization_header: &str) -> Result<Principal, AuthError> {
        if authorization_header == format!("Bearer {GOOD_TOKEN}") {
            Ok(Principal {
                subject: "demo-sub".to_string(),
                issuer: ISSUER.to_string(),
                scopes: ScopeSet::parse("system/*.cruds"),
                expires_at: chrono::Utc::now() + chrono::Duration::minutes(5),
                ..Default::default()
            })
        } else {
            Err(AuthError::InvalidSignature)
        }
    }

    fn name(&self) -> &str {
        "stub"
    }
}

fn store_with_session() -> Arc<SessionStore> {
    let store = Arc::new(SessionStore::new(LoginConfig {
        client_id: "hfs-web".to_string(),
        client_secret: None,
        redirect_uri: "https://hfs.example.com/ui/callback".to_string(),
        scopes: "openid".to_string(),
        authorization_endpoint: "https://idp.example.com/auth".to_string(),
        token_endpoint: "https://idp.example.com/token".to_string(),
        end_session_endpoint: None,
        cookie_secure: true,
    }));
    store.insert(Session {
        id: "sess-1".to_string(),
        principal: SessionPrincipal {
            subject: "demo-sub".to_string(),
            issuer: ISSUER.to_string(),
            name: None,
            preferred_username: Some("demo".to_string()),
            email: None,
            picture: None,
        },
        access_token: GOOD_TOKEN.to_string(),
        access_expires_at: Instant::now() + Duration::from_secs(300),
        refresh_token: None,
        id_token: None,
        last_seen: Instant::now(),
        created_at: chrono::Utc::now(),
    });
    store
}

/// A one-route API behind the auth middleware, with a seeded session and a
/// sink that keeps what the middleware records.
fn server(exclusions: ExclusionFilter) -> (TestServer, CollectorSink) {
    server_for_peer(exclusions, None)
}

/// [`server`], with every request arriving from `peer` when one is given.
fn server_for_peer(exclusions: ExclusionFilter, peer: Option<&str>) -> (TestServer, CollectorSink) {
    let sink = CollectorSink::default();
    let auth = Arc::new(AuthMiddlewareState {
        provider: Arc::new(StubProvider),
        config: Arc::new(AuthConfig::default()),
        audit_sink: Arc::new(sink.clone()),
        audit_source_observer: "Device/test".to_string(),
        audit_exclusion_filter: exclusions,
        tenant_url_routing: false,
        sessions: Some(store_with_session()),
        public_base_url: "https://hfs.example.com".to_string(),
        trusted_proxies: Default::default(),
    });
    let app = Router::new()
        .route(
            "/Patient",
            get(|Extension(principal): Extension<Principal>| async move {
                principal.subject().to_string()
            })
            .post(|Extension(principal): Extension<Principal>| async move {
                principal.subject().to_string()
            }),
        )
        .layer(axum::middleware::from_fn_with_state(auth, auth_middleware));
    let app = match peer {
        Some(peer) => {
            let peer: SocketAddr = peer.parse().expect("peer address");
            app.layer(Extension(ConnectInfo(peer)))
        }
        None => app,
    };
    (TestServer::new(app).expect("test server"), sink)
}

fn refused_text() -> String {
    AuthError::CrossOriginRefused.to_string()
}

#[tokio::test]
async fn a_cross_site_request_with_a_session_is_audited_as_refused_for_its_origin() {
    let (server, sink) = server(ExclusionFilter::new(vec![]));
    let response = server
        .get("/Patient")
        .add_header(COOKIE, session_cookie())
        .add_header(SEC_FETCH_SITE, HeaderValue::from_static("cross-site"))
        .await;
    response.assert_status(StatusCode::UNAUTHORIZED);
    let body: Value = response.json();
    assert_eq!(body["resourceType"], "OperationOutcome");
    assert_eq!(body["issue"][0]["details"]["text"], refused_text());

    let events = sink.events();
    assert_eq!(events.len(), 1, "exactly one event: {events:?}");
    let event = &events[0];
    assert_eq!(event["outcome"], "8");
    assert_eq!(event["outcomeDesc"], refused_text());
    assert_eq!(details(event, "sec-fetch-site"), ["cross-site"]);
    assert!(details(event, "origin").is_empty());
    let who = &event["agent"][0]["who"];
    assert_eq!(who["identifier"]["value"], "demo-sub");
    assert_eq!(who["identifier"]["system"], ISSUER);
    assert_eq!(who["display"], "demo");
}

#[tokio::test]
async fn a_write_from_another_origin_records_the_origin_it_named() {
    let (server, sink) = server(ExclusionFilter::new(vec![]));
    let response = server
        .post("/Patient")
        .add_header(COOKIE, session_cookie())
        .add_header(
            axum::http::header::ORIGIN,
            HeaderValue::from_static("https://evil.example"),
        )
        .add_header(
            axum::http::header::HOST,
            HeaderValue::from_static("hfs.example.com"),
        )
        .await;
    response.assert_status(StatusCode::UNAUTHORIZED);

    let events = sink.events();
    assert_eq!(events.len(), 1, "exactly one event: {events:?}");
    let event = &events[0];
    assert_eq!(event["outcomeDesc"], refused_text());
    assert_eq!(details(event, "origin"), ["https://evil.example"]);
    assert!(details(event, "sec-fetch-site").is_empty());
    assert_eq!(event["agent"][0]["who"]["identifier"]["value"], "demo-sub");
}

#[tokio::test]
async fn a_refused_request_with_an_unknown_session_cookie_names_no_user() {
    let (server, sink) = server(ExclusionFilter::new(vec![]));
    let response = server
        .get("/Patient")
        .add_header(COOKIE, HeaderValue::from_static("__Host-hfs_session=nope"))
        .add_header(SEC_FETCH_SITE, HeaderValue::from_static("cross-site"))
        .await;
    response.assert_status(StatusCode::UNAUTHORIZED);
    let body: Value = response.json();
    assert_eq!(
        body["issue"][0]["details"]["text"],
        refused_text(),
        "the answer does not depend on whether the cookie names a session"
    );

    let events = sink.events();
    assert_eq!(events.len(), 1, "exactly one event: {events:?}");
    assert_eq!(events[0]["outcomeDesc"], refused_text());
    assert!(events[0]["agent"][0]["who"].is_null());
}

#[tokio::test]
async fn a_request_without_a_session_cookie_is_still_a_missing_token() {
    let (server, sink) = server(ExclusionFilter::new(vec![]));
    let response = server
        .get("/Patient")
        .add_header(SEC_FETCH_SITE, HeaderValue::from_static("cross-site"))
        .await;
    response.assert_status(StatusCode::UNAUTHORIZED);
    let body: Value = response.json();
    assert_eq!(
        body["issue"][0]["details"]["text"],
        "Missing Authorization header"
    );

    let events = sink.events();
    assert_eq!(events.len(), 1, "exactly one event: {events:?}");
    assert_eq!(
        events[0]["outcomeDesc"],
        AuthError::MissingToken.to_string()
    );
    assert!(details(&events[0], "sec-fetch-site").is_empty());
}

#[tokio::test]
async fn a_same_origin_request_with_a_session_records_no_refusal() {
    let (server, sink) = server(ExclusionFilter::new(vec![]));
    let response = server
        .post("/Patient")
        .add_header(COOKIE, session_cookie())
        .add_header(SEC_FETCH_SITE, HeaderValue::from_static("same-origin"))
        .await;
    response.assert_status(StatusCode::OK);
    assert_eq!(response.text(), "demo-sub");

    let events = sink.events();
    assert_eq!(events.len(), 1, "exactly one event: {events:?}");
    assert_eq!(events[0]["outcome"], "0");
}

#[tokio::test]
async fn an_excluded_path_records_no_refusal_event() {
    let exclusions = ExclusionFilter::new(vec![ExclusionRule {
        path: "/Patient".to_string(),
        method: Some("GET".to_string()),
    }]);
    let (server, sink) = server(exclusions);
    server
        .get("/Patient")
        .add_header(COOKIE, session_cookie())
        .add_header(SEC_FETCH_SITE, HeaderValue::from_static("cross-site"))
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    assert!(sink.events().is_empty());
}

/// A request needs no credential to be refused this way, so the refusals
/// draw on the peer's failed-authentication budget (#2715): the first ten in
/// a window are recorded, the rest are answered without a sink write, but for
/// the one event saying that counting has started (#3501).
#[tokio::test]
async fn a_flood_of_refused_requests_writes_a_bounded_number_of_events() {
    let (server, sink) = server_for_peer(ExclusionFilter::new(vec![]), Some("203.0.113.40:40000"));
    for i in 0..200 {
        let cookie = HeaderValue::from_str(&format!("__Host-hfs_session=made-up-{i}")).unwrap();
        let response = server
            .get("/Patient")
            .add_header(COOKIE, cookie)
            .add_header(SEC_FETCH_SITE, HeaderValue::from_static("cross-site"))
            .await;
        response.assert_status(StatusCode::UNAUTHORIZED);
        let body: Value = response.json();
        assert_eq!(body["issue"][0]["details"]["text"], refused_text());
    }

    let events = sink.events();
    assert_eq!(
        events.len(),
        11,
        "ten events and the counting notice, not one per request"
    );
    assert!(
        events[..10]
            .iter()
            .all(|e| e["outcomeDesc"] == refused_text())
    );
    assert!(
        events[10]["outcomeDesc"]
            .as_str()
            .is_some_and(|desc| desc.contains("are counted, not recorded individually")),
        "{}",
        events[10]
    );
}

/// The budget is the one a missing or bad bearer draws on, not a second one.
#[tokio::test]
async fn refused_requests_and_missing_tokens_from_one_peer_share_a_budget() {
    let (server, sink) = server_for_peer(ExclusionFilter::new(vec![]), Some("203.0.113.41:40000"));
    for i in 0..100 {
        let request = server
            .get("/Patient")
            .add_header(SEC_FETCH_SITE, HeaderValue::from_static("cross-site"));
        let response = if i % 2 == 0 {
            request.add_header(COOKIE, session_cookie()).await
        } else {
            request.await
        };
        response.assert_status(StatusCode::UNAUTHORIZED);
    }
    assert_eq!(sink.events().len(), 11);
}
