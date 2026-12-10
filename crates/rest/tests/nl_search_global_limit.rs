//! The server-wide daily ceiling on `$nl-search` LLM calls (#2710).
//!
//! The ceiling's counter is process-global, so this file holds the only test
//! in its binary that spends it: the counts asserted below are exact.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use axum::extract::ConnectInfo;
use axum::http::{HeaderName, HeaderValue, StatusCode, header::RETRY_AFTER};
use axum_test::TestServer;
use helios_persistence::backends::sqlite::SqliteBackend;
use helios_rest::ServerConfig;
use serde_json::{Value, json};

const PEER: HeaderName = HeaderName::from_static("x-test-peer");

/// A server with the given server-wide ceiling whose provider is unreachable,
/// and whose peer address is whatever the request's `x-test-peer` says, so
/// each request can arrive under a key of its own.
fn server_with_global_limit(global_daily_limit: u32) -> TestServer {
    let backend = SqliteBackend::in_memory().expect("backend");
    backend.init_schema().expect("schema");
    let config = ServerConfig {
        nl_search_enabled: true,
        nl_search_api_key: Some("sk-test".to_string()),
        nl_search_base_url: "http://127.0.0.1:9".to_string(),
        nl_search_global_daily_limit: global_daily_limit,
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

/// Once the server has made its day's worth of LLM calls, a caller nobody has
/// seen before is refused with `429` and a `Retry-After`; with the ceiling at
/// `0` the same callers are never refused.
#[tokio::test]
async fn a_fresh_key_is_refused_once_the_server_wide_ceiling_is_spent() {
    let unlimited = server_with_global_limit(0);
    for peer in ["198.51.100.1", "198.51.100.2", "198.51.100.3"] {
        let response = unlimited
            .post("/$nl-search")
            .add_header(PEER, HeaderValue::from_static(peer))
            .json(&json!({"text": "female patients over 65"}))
            .await;
        assert_ne!(
            response.status_code(),
            StatusCode::TOO_MANY_REQUESTS,
            "no server-wide ceiling for {peer}: {}",
            response.text()
        );
    }

    let limited = server_with_global_limit(2);
    for peer in ["203.0.113.1", "203.0.113.2"] {
        let response = limited
            .post("/$nl-search")
            .add_header(PEER, HeaderValue::from_static(peer))
            .json(&json!({"text": "female patients over 65"}))
            .await;
        assert_ne!(
            response.status_code(),
            StatusCode::TOO_MANY_REQUESTS,
            "{peer} is within the server-wide ceiling: {}",
            response.text()
        );
    }

    let refused = limited
        .post("/$nl-search")
        .add_header(PEER, HeaderValue::from_static("203.0.113.3"))
        .json(&json!({"text": "female patients over 65"}))
        .await;
    assert_eq!(refused.status_code(), StatusCode::TOO_MANY_REQUESTS);
    let retry_after: u64 = refused
        .headers()
        .get(RETRY_AFTER)
        .expect("Retry-After header")
        .to_str()
        .expect("ASCII Retry-After")
        .parse()
        .expect("delta-seconds");
    assert!(
        (1..=86_400).contains(&retry_after),
        "Retry-After {retry_after}"
    );
    let body: Value = refused.json();
    assert_eq!(body["resourceType"], "OperationOutcome");
    assert_eq!(body["issue"][0]["code"], "throttled");

    let unlimited_again = unlimited
        .post("/$nl-search")
        .add_header(PEER, HeaderValue::from_static("198.51.100.4"))
        .json(&json!({"text": "female patients over 65"}))
        .await;
    assert_ne!(
        unlimited_again.status_code(),
        StatusCode::TOO_MANY_REQUESTS,
        "a server with the ceiling at 0 ignores the spent count"
    );
}
