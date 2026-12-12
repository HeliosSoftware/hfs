//! A request addressed to a host name the server does not answer to is
//! refused before routing: after a DNS rebind a page's requests are
//! same-origin as far as the browser knows, and only the `Host` header still
//! carries the attacker's name.

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
    routing::get,
};
use helios_rest::ServerConfig;
use helios_rest::middleware::allowed_hosts::{AllowedHosts, guard};
use tower::ServiceExt;

const REBOUND: &str = "rebind.attacker.example:8080";

fn app(config: &ServerConfig) -> Router {
    let router = Router::new().route("/Patient", get(|| async { "ok" }).post(|| async { "ok" }));
    guard(router, AllowedHosts::from_config(config))
}

async fn status(router: Router, request: Request<Body>) -> StatusCode {
    router.oneshot(request).await.unwrap().status()
}

async fn get_with_host(config: &ServerConfig, host: Option<&str>) -> StatusCode {
    let mut request = Request::get("/Patient");
    if let Some(host) = host {
        request = request.header("host", host);
    }
    status(app(config), request.body(Body::empty()).unwrap()).await
}

#[tokio::test]
async fn a_rebound_same_origin_request_is_refused_on_a_loopback_bind() {
    let config = ServerConfig::default();
    let response = app(&config)
        .oneshot(
            Request::post("/Patient")
                .header("host", REBOUND)
                .header("origin", "http://rebind.attacker.example:8080")
                .header("sec-fetch-site", "same-origin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::MISDIRECTED_REQUEST);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "application/fhir+json"
    );

    assert_eq!(
        get_with_host(&config, Some(REBOUND)).await,
        StatusCode::MISDIRECTED_REQUEST
    );
    assert_eq!(
        status(
            app(&config),
            Request::get("/no-such-route")
                .header("host", REBOUND)
                .body(Body::empty())
                .unwrap()
        )
        .await,
        StatusCode::MISDIRECTED_REQUEST
    );
}

#[tokio::test]
async fn loopback_names_and_requests_without_a_host_go_through() {
    let config = ServerConfig::default();
    for host in [
        Some("localhost:8080"),
        Some("LOCALHOST"),
        Some("127.0.0.1:8080"),
        Some("[::1]:8080"),
        None,
    ] {
        assert_eq!(
            get_with_host(&config, host).await,
            StatusCode::OK,
            "{host:?}"
        );
    }
}

#[tokio::test]
async fn the_authority_of_the_request_target_is_checked_when_host_is_absent() {
    let config = ServerConfig::default();
    assert_eq!(
        status(
            app(&config),
            Request::get("http://rebind.attacker.example:8080/Patient")
                .body(Body::empty())
                .unwrap()
        )
        .await,
        StatusCode::MISDIRECTED_REQUEST
    );
    assert_eq!(
        status(
            app(&config),
            Request::get("http://localhost:8080/Patient")
                .body(Body::empty())
                .unwrap()
        )
        .await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn the_host_of_the_base_url_is_answered_on_a_loopback_bind() {
    let config = ServerConfig {
        base_url: "https://fhir.example/base".to_string(),
        ..ServerConfig::default()
    };
    assert_eq!(
        get_with_host(&config, Some("fhir.example")).await,
        StatusCode::OK
    );
    assert_eq!(
        get_with_host(&config, Some(REBOUND)).await,
        StatusCode::MISDIRECTED_REQUEST
    );
}

#[tokio::test]
async fn a_bind_that_is_not_loopback_is_not_checked_by_default() {
    let config = ServerConfig {
        host: "0.0.0.0".to_string(),
        ..ServerConfig::default()
    };
    assert_eq!(
        get_with_host(&config, Some("fhir.example")).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn listed_hosts_are_answered_and_a_star_turns_the_check_off() {
    let listed = ServerConfig {
        host: "0.0.0.0".to_string(),
        allowed_hosts: "fhir.example".to_string(),
        ..ServerConfig::default()
    };
    assert_eq!(
        get_with_host(&listed, Some("FHIR.example:443")).await,
        StatusCode::OK
    );
    assert_eq!(
        get_with_host(&listed, Some("127.0.0.1:8080")).await,
        StatusCode::OK
    );
    assert_eq!(
        get_with_host(&listed, Some(REBOUND)).await,
        StatusCode::MISDIRECTED_REQUEST
    );

    let any = ServerConfig {
        allowed_hosts: "*".to_string(),
        ..ServerConfig::default()
    };
    assert_eq!(get_with_host(&any, Some(REBOUND)).await, StatusCode::OK);
}

#[tokio::test]
async fn more_than_one_host_header_is_refused_whatever_the_allow_list_is() {
    let loopback = ServerConfig::default();
    let unchecked = ServerConfig {
        host: "0.0.0.0".to_string(),
        ..ServerConfig::default()
    };
    let any = ServerConfig {
        allowed_hosts: "*".to_string(),
        ..ServerConfig::default()
    };
    for config in [&loopback, &unchecked, &any] {
        for (first, second) in [
            ("localhost:8080", REBOUND),
            (REBOUND, "localhost:8080"),
            ("localhost:8080", "localhost:8080"),
        ] {
            let response = app(config)
                .oneshot(
                    Request::get("/Patient")
                        .header("host", first)
                        .header("host", second)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "{first} {second}"
            );
            assert_eq!(
                response.headers().get("content-type").unwrap(),
                "application/fhir+json"
            );
        }
    }
}
