//! The second, wider network an anonymous IPv6 client is rate limited by
//! (`HFS_RATE_LIMIT_IPV6_WIDE_PREFIX`, `HFS_RATE_LIMIT_IPV6_WIDE_FACTOR`,
//! #3092), driven through `POST /$nl-search` with authentication disabled.
//!
//! The limiter is process-global, so each test uses networks of its own.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use axum::extract::ConnectInfo;
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::TestServer;
use helios_persistence::backends::sqlite::SqliteBackend;
use helios_rest::ServerConfig;
use serde_json::json;

const PEER: HeaderName = HeaderName::from_static("x-test-peer");
const FORWARDED_FOR: HeaderName = HeaderName::from_static("x-forwarded-for");

/// A server allowing two natural-language searches per window and network,
/// which records the `x-test-peer` header of a request as the address it
/// connected from.
fn server(config: ServerConfig) -> TestServer {
    let backend = SqliteBackend::in_memory().expect("backend");
    backend.init_schema().expect("schema");
    let config = ServerConfig {
        nl_search_enabled: true,
        nl_search_api_key: Some("sk-test".to_string()),
        nl_search_base_url: "http://127.0.0.1:9".to_string(),
        nl_search_rate_limit: 2,
        nl_search_rate_window_secs: 60,
        ..config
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

fn with_factor(factor: u32) -> ServerConfig {
    ServerConfig {
        rate_limit_ipv6_wide_factor: factor,
        ..ServerConfig::for_testing()
    }
}

async fn throttled(server: &TestServer, peer: &str) -> bool {
    let response = server
        .post("/$nl-search")
        .add_header(PEER, HeaderValue::from_str(peer).unwrap())
        .json(&json!({"text": "female patients over 65"}))
        .await;
    response.status_code() == StatusCode::TOO_MANY_REQUESTS
}

#[tokio::test]
async fn rotating_networks_inside_one_allocation_spends_a_shared_budget() {
    let server = server(with_factor(3));
    for subnet in 1..=6 {
        assert!(
            !throttled(&server, &format!("2001:db8:a1:{subnet:x}::1")).await,
            "request {subnet} is within three times the limit"
        );
    }
    assert!(
        throttled(&server, "2001:db8:a1:ff::1").await,
        "a new /64 of a spent /48 is not a fresh budget"
    );
    assert!(
        !throttled(&server, "2001:db8:a2:1::1").await,
        "another /48 has a budget of its own"
    );
}

#[tokio::test]
async fn a_busy_network_does_not_lock_out_its_neighbours() {
    let server = server(with_factor(2));
    let mut admitted = 0;
    for host in 1..=20 {
        if !throttled(&server, &format!("2001:db8:b1:1::{host:x}")).await {
            admitted += 1;
        }
    }
    assert_eq!(admitted, 2, "one /64 has its own limit");
    assert!(!throttled(&server, "2001:db8:b1:2::1").await);
    assert!(!throttled(&server, "2001:db8:b1:2::2").await);
}

#[tokio::test]
async fn a_factor_of_zero_leaves_the_first_prefix_alone() {
    let server = server(with_factor(0));
    for subnet in 1..=6 {
        assert!(
            !throttled(&server, &format!("2001:db8:c1:{subnet:x}::1")).await,
            "/64 number {subnet}"
        );
    }
}

#[tokio::test]
async fn the_wider_prefix_length_is_configurable() {
    let server = server(ServerConfig {
        rate_limit_ipv6_wide_prefix: 56,
        rate_limit_ipv6_wide_factor: 1,
        ..ServerConfig::for_testing()
    });
    assert!(!throttled(&server, "2001:db8:d1:100::1").await);
    assert!(!throttled(&server, "2001:db8:d1:101::1").await);
    assert!(throttled(&server, "2001:db8:d1:1ff::1").await);
    assert!(
        !throttled(&server, "2001:db8:d1:200::1").await,
        "the next /56 is another client"
    );
}

#[tokio::test]
async fn ipv4_peers_stay_limited_per_address() {
    let server = server(with_factor(1));
    for host in 1..=3 {
        assert!(!throttled(&server, &format!("203.0.113.{host}")).await);
        assert!(!throttled(&server, &format!("::ffff:198.51.100.{host}")).await);
    }
}

#[tokio::test]
async fn a_client_behind_a_trusted_proxy_is_billed_by_its_wider_network() {
    let server = server(ServerConfig {
        trusted_proxies: "10.30.92.0/24".parse().expect("proxy list"),
        ..with_factor(1)
    });
    let search = |forwarded: &'static str| {
        server
            .post("/$nl-search")
            .add_header(PEER, HeaderValue::from_static("10.30.92.1"))
            .add_header(FORWARDED_FOR, HeaderValue::from_static(forwarded))
            .json(&json!({"text": "female patients over 65"}))
    };
    for client in ["2001:db8:e1:1::1", "2001:db8:e1:2::1"] {
        assert_ne!(
            search(client).await.status_code(),
            StatusCode::TOO_MANY_REQUESTS
        );
    }
    assert_eq!(
        search("2001:db8:e1:3::1").await.status_code(),
        StatusCode::TOO_MANY_REQUESTS
    );
}
