//! The per-address rate limit behind a reverse proxy (`HFS_TRUSTED_PROXIES`,
//! #2709), driven through `POST /$nl-search` with authentication disabled.
//!
//! The limiter is process-global, so each test uses client and proxy
//! addresses of its own.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use axum::extract::ConnectInfo;
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::{TestResponse, TestServer};
use helios_persistence::backends::sqlite::SqliteBackend;
use helios_rest::ServerConfig;
use serde_json::json;

const PEER: HeaderName = HeaderName::from_static("x-test-peer");
const FORWARDED_FOR: HeaderName = HeaderName::from_static("x-forwarded-for");

/// A server allowing two natural-language searches per window, which records
/// the `x-test-peer` header of a request as the address it connected from and
/// trusts the proxies in `trusted_proxies`.
fn server_trusting(trusted_proxies: &str) -> TestServer {
    let backend = SqliteBackend::in_memory().expect("backend");
    backend.init_schema().expect("schema");
    let config = ServerConfig {
        nl_search_enabled: true,
        nl_search_api_key: Some("sk-test".to_string()),
        nl_search_base_url: "http://127.0.0.1:9".to_string(),
        nl_search_rate_limit: 2,
        nl_search_rate_window_secs: 60,
        trusted_proxies: trusted_proxies.parse().expect("proxy list"),
        ..ServerConfig::for_testing()
    };
    let state = helios_rest::AppState::new(Arc::new(backend), config);
    let routes =
        helios_rest::routing::fhir_routes::create_routes(state).layer(axum::middleware::from_fn(
            |mut request: axum::extract::Request, next: axum::middleware::Next| async move {
                let peer: IpAddr = request.headers()[&PEER].to_str().unwrap().parse().unwrap();
                request
                    .extensions_mut()
                    .insert(ConnectInfo(SocketAddr::new(peer, 4321)));
                next.run(request).await
            },
        ));
    TestServer::new(routes).expect("test server")
}

async fn search(server: &TestServer, peer: &'static str, forwarded: &'static str) -> TestResponse {
    server
        .post("/$nl-search")
        .add_header(PEER, HeaderValue::from_static(peer))
        .add_header(FORWARDED_FOR, HeaderValue::from_static(forwarded))
        .json(&json!({"text": "female patients over 65"}))
        .await
}

async fn throttled(server: &TestServer, peer: &'static str, forwarded: &'static str) -> bool {
    search(server, peer, forwarded).await.status_code() == StatusCode::TOO_MANY_REQUESTS
}

#[tokio::test]
async fn clients_behind_a_trusted_proxy_each_have_their_own_budget() {
    let server = server_trusting("10.27.9.0/24");
    let proxy = "10.27.9.1";

    assert!(!throttled(&server, proxy, "198.51.100.11").await);
    assert!(!throttled(&server, proxy, "198.51.100.11").await);
    assert!(
        throttled(&server, proxy, "198.51.100.11").await,
        "the third request of one client is over its budget"
    );
    assert!(
        !throttled(&server, proxy, "198.51.100.12").await,
        "another client behind the same proxy has a budget of its own"
    );
}

#[tokio::test]
async fn a_forwarding_header_from_an_untrusted_peer_is_ignored() {
    let server = server_trusting("10.27.9.0/24");
    let caller = "203.0.113.21";

    assert!(!throttled(&server, caller, "198.51.100.21").await);
    assert!(!throttled(&server, caller, "198.51.100.22").await);
    assert!(
        throttled(&server, caller, "198.51.100.23").await,
        "naming a new address per request does not open a new budget"
    );
}

#[tokio::test]
async fn no_forwarding_header_is_trusted_by_default() {
    let server = server_trusting("");
    let proxy = "10.27.9.31";

    assert!(!throttled(&server, proxy, "198.51.100.31").await);
    assert!(!throttled(&server, proxy, "198.51.100.32").await);
    assert!(
        throttled(&server, proxy, "198.51.100.33").await,
        "with no trusted proxy every caller is billed to the peer"
    );
}

#[tokio::test]
async fn a_spoofed_left_most_address_does_not_open_a_new_budget() {
    let server = server_trusting("10.27.9.0/24");
    let proxy = "10.27.9.41";

    assert!(!throttled(&server, proxy, "192.0.2.41, 198.51.100.41").await);
    assert!(!throttled(&server, proxy, "192.0.2.42, 198.51.100.41").await);
    assert!(
        throttled(&server, proxy, "192.0.2.43, 198.51.100.41").await,
        "the address the proxy appended is the one billed"
    );
}

#[tokio::test]
async fn a_chain_of_trusted_proxies_resolves_to_the_client_before_them() {
    let server = server_trusting("10.27.9.0/24, 192.0.2.50");
    let proxy = "10.27.9.51";

    assert!(!throttled(&server, proxy, "198.51.100.51, 192.0.2.50, 10.27.9.52").await);
    assert!(!throttled(&server, proxy, "198.51.100.51, 10.27.9.53").await);
    assert!(
        throttled(&server, proxy, "198.51.100.51").await,
        "the same client through any number of trusted hops is one caller"
    );
    assert!(
        !throttled(&server, proxy, "198.51.100.52, 192.0.2.50, 10.27.9.52").await,
        "the trusted hops themselves are not billed"
    );
}
