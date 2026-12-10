//! A flood of failed authentications from one peer writes a bounded number of
//! AuditEvents (#2715): the first few are recorded in full, the rest are
//! answered `401` without a sink write. Another peer keeps its own budget, and
//! a successful request from the flooding peer is still audited. The first
//! failure past the budget writes one more event, saying that counting has
//! started (#3501).
//!
//! Behind a reverse proxy listed in `HFS_TRUSTED_PROXIES` the budget belongs
//! to the client address the proxy reports in `X-Forwarded-For`, not to the
//! proxy (#3774).

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::extract::ConnectInfo;
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::TestServer;
use helios_audit::{AuditSink, ExclusionFilter};
use helios_auth::{AuthConfig, AuthError, AuthProvider, Principal, ScopeSet};
use helios_fhir::r4::AuditEvent;
use helios_persistence::backends::sqlite::SqliteBackend;
use helios_rest::extractors::TrustedProxies;
use helios_rest::{AuthMiddlewareState, ServerConfig};

const GOOD_TOKEN: &str = "good-token";

/// Failures from one peer recorded in full per window; the middleware's
/// `FAILED_AUTH_REPORTED_PER_WINDOW`.
const REPORTED_PER_WINDOW: usize = 10;

/// Events a flood from one peer writes in a window: the ones recorded in
/// full, and the one saying that further failures are counted.
const FLOOD_EVENTS: usize = REPORTED_PER_WINDOW + 1;

const AUTHORIZATION: HeaderName = HeaderName::from_static("authorization");
const X_FORWARDED_FOR: HeaderName = HeaderName::from_static("x-forwarded-for");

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
    /// How many recorded events carry `outcome`.
    fn with_outcome(&self, outcome: &str) -> usize {
        self.events
            .lock()
            .unwrap()
            .iter()
            .map(|e| serde_json::to_value(e).unwrap())
            .filter(|e| e["outcome"] == outcome)
            .count()
    }

    /// How many recorded events say that further failures are counted.
    fn counting_notices(&self) -> usize {
        self.counting_notice_descriptions().len()
    }

    /// The description of every recorded event that says further failures
    /// are counted.
    fn counting_notice_descriptions(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .map(|e| serde_json::to_value(e).unwrap())
            .filter_map(|e| e["outcomeDesc"].as_str().map(str::to_string))
            .filter(|desc| desc.contains("are counted, not recorded individually"))
            .collect()
    }
}

/// Accepts one bearer and refuses every other.
struct StubProvider;

#[async_trait]
impl AuthProvider for StubProvider {
    async fn authenticate(&self, authorization_header: &str) -> Result<Principal, AuthError> {
        if authorization_header != format!("Bearer {GOOD_TOKEN}") {
            return Err(AuthError::InvalidSignature);
        }
        Ok(Principal {
            subject: "demo-sub".to_string(),
            issuer: "https://idp.example.com".to_string(),
            scopes: ScopeSet::parse("user/*.cruds"),
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(5),
            ..Default::default()
        })
    }

    fn name(&self) -> &str {
        "stub"
    }
}

/// A server whose every request arrives from `peer`, and its collecting sink.
fn server(peer: &str) -> (TestServer, CollectorSink) {
    server_trusting(peer, "")
}

/// A server whose every request arrives from `peer` and which trusts the
/// proxies in `trusted_proxies`, and its collecting sink.
fn server_trusting(peer: &str, trusted_proxies: &str) -> (TestServer, CollectorSink) {
    let trusted_proxies: TrustedProxies = trusted_proxies.parse().expect("proxy list");
    let backend = SqliteBackend::in_memory().expect("in-memory sqlite");
    backend.init_schema().expect("init schema");
    let sink = CollectorSink::default();
    let auth = Arc::new(AuthMiddlewareState {
        provider: Arc::new(StubProvider),
        config: Arc::new(AuthConfig::default()),
        audit_sink: Arc::new(sink.clone()),
        audit_source_observer: "Device/test".to_string(),
        audit_exclusion_filter: ExclusionFilter::new(vec![]),
        tenant_url_routing: false,
        sessions: None,
        public_base_url: "http://localhost:8080".to_string(),
        trusted_proxies: trusted_proxies.clone(),
    });
    let peer: SocketAddr = peer.parse().expect("peer address");
    let app = helios_rest::create_app_with_auth(
        backend,
        ServerConfig {
            trusted_proxies,
            ..ServerConfig::for_testing()
        },
        AuthConfig::default(),
        Some(auth),
        None,
    )
    .layer(axum::Extension(ConnectInfo(peer)));
    (TestServer::new(app).expect("test server"), sink)
}

fn bearer(token: &str) -> HeaderValue {
    HeaderValue::from_str(&format!("Bearer {token}")).unwrap()
}

#[tokio::test]
async fn a_flood_of_bad_bearers_writes_a_bounded_number_of_audit_events() {
    let (server, sink) = server("203.0.113.10:40000");

    for i in 0..300 {
        let response = server
            .get("/Patient")
            .add_header(AUTHORIZATION, bearer(&format!("garbage-{i}")))
            .await;
        assert_eq!(response.status_code(), StatusCode::UNAUTHORIZED);
    }

    assert_eq!(sink.with_outcome("8"), FLOOD_EVENTS);
}

#[tokio::test]
async fn a_flood_without_a_bearer_writes_a_bounded_number_of_audit_events() {
    let (server, sink) = server("203.0.113.11:40000");

    for _ in 0..300 {
        let response = server.get("/Patient").await;
        assert_eq!(response.status_code(), StatusCode::UNAUTHORIZED);
    }

    assert_eq!(sink.with_outcome("8"), FLOOD_EVENTS);
}

#[tokio::test]
async fn bad_and_missing_bearers_from_one_peer_share_a_budget() {
    let (server, sink) = server("203.0.113.12:40000");

    for i in 0..100 {
        let request = server.get("/Patient");
        let response = if i % 2 == 0 {
            request.add_header(AUTHORIZATION, bearer("garbage")).await
        } else {
            request.await
        };
        assert_eq!(response.status_code(), StatusCode::UNAUTHORIZED);
    }

    assert_eq!(sink.with_outcome("8"), FLOOD_EVENTS);
}

#[tokio::test]
async fn the_start_of_counting_is_audited_once_per_window() {
    let (server, sink) = server("203.0.113.17:40000");

    for _ in 0..REPORTED_PER_WINDOW {
        let response = server
            .get("/Patient")
            .add_header(AUTHORIZATION, bearer("garbage"))
            .await;
        assert_eq!(response.status_code(), StatusCode::UNAUTHORIZED);
    }
    assert_eq!(sink.counting_notices(), 0);

    for _ in 0..290 {
        let response = server
            .get("/Patient")
            .add_header(AUTHORIZATION, bearer("garbage"))
            .await;
        assert_eq!(response.status_code(), StatusCode::UNAUTHORIZED);
    }
    assert_eq!(sink.counting_notices(), 1);
    assert_eq!(sink.with_outcome("8"), FLOOD_EVENTS);

    let events = sink.events.lock().unwrap();
    let notice = serde_json::to_value(&events[REPORTED_PER_WINDOW]).unwrap();
    assert_eq!(notice["outcome"], "8");
    assert_eq!(notice["action"], "E");
    assert!(
        notice["outcomeDesc"]
            .as_str()
            .is_some_and(|desc| desc.contains("203.0.113.17")),
        "{notice}"
    );
}

#[tokio::test]
async fn a_few_failures_are_each_audited() {
    let (server, sink) = server("203.0.113.13:40000");

    for _ in 0..3 {
        let response = server
            .get("/Patient")
            .add_header(AUTHORIZATION, bearer("garbage"))
            .await;
        assert_eq!(response.status_code(), StatusCode::UNAUTHORIZED);
    }

    assert_eq!(sink.with_outcome("8"), 3);
}

#[tokio::test]
async fn another_peer_keeps_its_own_budget() {
    let (flooding, flooding_sink) = server("203.0.113.14:40000");
    for _ in 0..100 {
        let response = flooding
            .get("/Patient")
            .add_header(AUTHORIZATION, bearer("garbage"))
            .await;
        assert_eq!(response.status_code(), StatusCode::UNAUTHORIZED);
    }
    assert_eq!(flooding_sink.with_outcome("8"), FLOOD_EVENTS);

    let (other, other_sink) = server("203.0.113.15:40000");
    let response = other
        .get("/Patient")
        .add_header(AUTHORIZATION, bearer("garbage"))
        .await;
    assert_eq!(response.status_code(), StatusCode::UNAUTHORIZED);
    assert_eq!(other_sink.with_outcome("8"), 1);
}

#[tokio::test]
async fn a_valid_bearer_from_a_flooding_peer_is_still_admitted_and_audited() {
    let (server, sink) = server("203.0.113.16:40000");
    for _ in 0..100 {
        let response = server
            .get("/Patient")
            .add_header(AUTHORIZATION, bearer("garbage"))
            .await;
        assert_eq!(response.status_code(), StatusCode::UNAUTHORIZED);
    }
    assert_eq!(sink.with_outcome("8"), FLOOD_EVENTS);
    assert_eq!(sink.with_outcome("0"), 0);

    let response = server
        .get("/Patient")
        .add_header(AUTHORIZATION, bearer(GOOD_TOKEN))
        .await;
    assert_eq!(
        response.status_code(),
        StatusCode::OK,
        "{}",
        response.text()
    );
    assert!(sink.with_outcome("0") >= 1);
    assert_eq!(sink.with_outcome("8"), FLOOD_EVENTS);
}

#[tokio::test]
async fn behind_a_trusted_proxy_each_forwarded_client_keeps_its_own_budget() {
    let (server, sink) = server_trusting("10.40.0.1:40000", "10.40.0.0/24");

    for _ in 0..100 {
        let response = server
            .get("/Patient")
            .add_header(AUTHORIZATION, bearer("garbage"))
            .add_header(X_FORWARDED_FOR, HeaderValue::from_static("198.51.100.21"))
            .await;
        assert_eq!(response.status_code(), StatusCode::UNAUTHORIZED);
    }
    assert_eq!(sink.with_outcome("8"), FLOOD_EVENTS);

    for _ in 0..3 {
        let response = server
            .get("/Patient")
            .add_header(AUTHORIZATION, bearer("garbage"))
            .add_header(X_FORWARDED_FOR, HeaderValue::from_static("198.51.100.22"))
            .await;
        assert_eq!(response.status_code(), StatusCode::UNAUTHORIZED);
    }
    assert_eq!(sink.with_outcome("8"), FLOOD_EVENTS + 3);

    let notices = sink.counting_notice_descriptions();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0].contains("198.51.100.21"), "{notices:?}");
    assert!(!notices[0].contains("10.40.0.1"), "{notices:?}");
}

#[tokio::test]
async fn a_forwarded_address_from_an_untrusted_peer_is_ignored() {
    let (server, sink) = server_trusting("203.0.113.18:40000", "10.40.1.0/24");

    for i in 0..100 {
        let forwarded = HeaderValue::from_str(&format!("192.0.2.{i}")).unwrap();
        let response = server
            .get("/Patient")
            .add_header(AUTHORIZATION, bearer("garbage"))
            .add_header(X_FORWARDED_FOR, forwarded)
            .await;
        assert_eq!(response.status_code(), StatusCode::UNAUTHORIZED);
    }

    assert_eq!(sink.with_outcome("8"), FLOOD_EVENTS);
    let notices = sink.counting_notice_descriptions();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0].contains("203.0.113.18"), "{notices:?}");
}

#[tokio::test]
async fn a_forwarded_address_is_ignored_when_no_proxy_is_trusted() {
    let (server, sink) = server("203.0.113.19:40000");

    for i in 0..100 {
        let forwarded = HeaderValue::from_str(&format!("192.0.2.{}", 100 + i)).unwrap();
        let response = server
            .get("/Patient")
            .add_header(AUTHORIZATION, bearer("garbage"))
            .add_header(X_FORWARDED_FOR, forwarded)
            .await;
        assert_eq!(response.status_code(), StatusCode::UNAUTHORIZED);
    }

    assert_eq!(sink.with_outcome("8"), FLOOD_EVENTS);
    let notices = sink.counting_notice_descriptions();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0].contains("203.0.113.19"), "{notices:?}");
}
