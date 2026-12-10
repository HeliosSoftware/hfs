//! A request addressed to a host name the server does not answer to is
//! refused, through the full middleware stack `create_app` assembles: after a
//! DNS rebind a page's requests are same-origin as far as the browser knows,
//! and only the `Host` header still carries the attacker's name.

#![cfg(feature = "sqlite")]

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use helios_hts::{backends::SqliteTerminologyBackend, config::HtsConfig, state::AppState};
use tower::ServiceExt;

const REBOUND: &str = "rebind.attacker.example:8090";

fn app(config: HtsConfig) -> Router {
    let backend =
        SqliteTerminologyBackend::in_memory().expect("failed to create in-memory HTS backend");
    helios_hts::server::create_app(&config, AppState::new(backend))
}

async fn get(router: Router, path: &str, host: Option<&str>) -> StatusCode {
    let mut request = Request::get(path);
    if let Some(host) = host {
        request = request.header("host", host);
    }
    router
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn a_rebound_same_origin_write_is_refused_on_a_loopback_bind() {
    let response = app(HtsConfig::default())
        .oneshot(
            Request::post("/import")
                .header("host", REBOUND)
                .header("origin", "http://rebind.attacker.example:8090")
                .header("sec-fetch-site", "same-origin")
                .header("content-type", "text/plain")
                .body(Body::from(
                    r#"{"resourceType":"Bundle","type":"collection"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::MISDIRECTED_REQUEST);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "application/fhir+json"
    );
}

#[tokio::test]
async fn a_rebound_read_is_refused_on_every_route() {
    for path in ["/metadata", "/CodeSystem", "/health", "/metrics", "/ui/hts"] {
        assert_eq!(
            get(app(HtsConfig::default()), path, Some(REBOUND)).await,
            StatusCode::MISDIRECTED_REQUEST,
            "{path}"
        );
    }
}

#[tokio::test]
async fn loopback_names_and_requests_without_a_host_go_through() {
    for host in [
        Some("localhost:8090"),
        Some("LOCALHOST"),
        Some("127.0.0.1:8090"),
        Some("[::1]:8090"),
        None,
    ] {
        assert_eq!(
            get(app(HtsConfig::default()), "/metadata", host).await,
            StatusCode::OK,
            "{host:?}"
        );
    }
}

#[tokio::test]
async fn the_authority_of_the_request_target_is_checked_when_host_is_absent() {
    let status = |uri: &'static str| async move {
        app(HtsConfig::default())
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    };
    assert_eq!(
        status("http://rebind.attacker.example:8090/metadata").await,
        StatusCode::MISDIRECTED_REQUEST
    );
    assert_eq!(
        status("http://localhost:8090/metadata").await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn a_bind_that_is_not_loopback_is_not_checked_by_default() {
    let config = HtsConfig {
        host: "0.0.0.0".to_string(),
        ..HtsConfig::default()
    };
    assert_eq!(
        get(app(config), "/metadata", Some("tx.example")).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn listed_hosts_are_answered_and_a_star_turns_the_check_off() {
    let listed = HtsConfig {
        host: "0.0.0.0".to_string(),
        allowed_hosts: "tx.example".to_string(),
        ..HtsConfig::default()
    };
    assert_eq!(
        get(app(listed.clone()), "/metadata", Some("TX.example:443")).await,
        StatusCode::OK
    );
    assert_eq!(
        get(app(listed.clone()), "/metadata", Some("127.0.0.1:8090")).await,
        StatusCode::OK
    );
    assert_eq!(
        get(app(listed), "/metadata", Some(REBOUND)).await,
        StatusCode::MISDIRECTED_REQUEST
    );

    let any = HtsConfig {
        allowed_hosts: "*".to_string(),
        ..HtsConfig::default()
    };
    assert_eq!(
        get(app(any), "/metadata", Some(REBOUND)).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn more_than_one_host_header_is_refused_whatever_the_allow_list_is() {
    let configs = || {
        [
            HtsConfig::default(),
            HtsConfig {
                host: "0.0.0.0".to_string(),
                ..HtsConfig::default()
            },
            HtsConfig {
                allowed_hosts: "*".to_string(),
                ..HtsConfig::default()
            },
        ]
    };
    for (first, second) in [
        ("localhost:8090", REBOUND),
        (REBOUND, "localhost:8090"),
        ("localhost:8090", "localhost:8090"),
    ] {
        for config in configs() {
            let response = app(config)
                .oneshot(
                    Request::get("/health")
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
