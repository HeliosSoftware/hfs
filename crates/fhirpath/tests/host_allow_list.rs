//! A request addressed to a host name `fhirpath-server` does not answer to is
//! refused, through the full middleware stack `create_app` assembles: after a
//! DNS rebind a page's requests are same-origin as far as the browser knows,
//! and only the `Host` header still carries the attacker's name (#3629).

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use helios_fhirpath::server::{ServerConfig, create_app};
use tower::ServiceExt;

const REBOUND: &str = "rebind.attacker.example:3000";

fn app(config: &ServerConfig) -> Router {
    create_app(config)
}

async fn get(config: &ServerConfig, path: &str, host: Option<&str>) -> StatusCode {
    let mut request = Request::get(path);
    if let Some(host) = host {
        request = request.header("host", host);
    }
    app(config)
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn a_rebound_same_origin_evaluation_is_refused_on_a_loopback_bind() {
    let response = app(&ServerConfig::default())
        .oneshot(
            Request::post("/")
                .header("host", REBOUND)
                .header("origin", "http://rebind.attacker.example:3000")
                .header("sec-fetch-site", "same-origin")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"resourceType":"Parameters"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::MISDIRECTED_REQUEST);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "application/json"
    );
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let outcome: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(outcome["resourceType"], "OperationOutcome");
    assert_eq!(outcome["issue"][0]["code"], "forbidden");
    assert!(
        outcome["issue"][0]["diagnostics"]
            .as_str()
            .unwrap()
            .contains("FHIRPATH_ALLOWED_HOSTS"),
        "{outcome}"
    );
}

#[tokio::test]
async fn a_rebound_read_is_refused_on_every_route() {
    let config = ServerConfig::default();
    for path in ["/health", "/metrics", "/no-such-route"] {
        assert_eq!(
            get(&config, path, Some(REBOUND)).await,
            StatusCode::MISDIRECTED_REQUEST,
            "{path}"
        );
    }
}

#[tokio::test]
async fn loopback_names_and_requests_without_a_host_go_through() {
    let config = ServerConfig::default();
    for host in [
        Some("localhost:3000"),
        Some("LOCALHOST"),
        Some("127.0.0.1:3000"),
        Some("[::1]:3000"),
        None,
    ] {
        assert_eq!(
            get(&config, "/health", host).await,
            StatusCode::OK,
            "{host:?}"
        );
    }
}

#[tokio::test]
async fn the_authority_of_the_request_target_is_checked_when_host_is_absent() {
    let config = ServerConfig::default();
    assert_eq!(
        get(&config, "http://rebind.attacker.example:3000/health", None).await,
        StatusCode::MISDIRECTED_REQUEST
    );
    assert_eq!(
        get(&config, "http://localhost:3000/health", None).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn a_bind_that_is_not_loopback_is_not_checked_by_default() {
    let config = ServerConfig {
        host: "0.0.0.0".to_string(),
        ..ServerConfig::default()
    };
    assert_eq!(
        get(&config, "/health", Some("fhirpath.example")).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn a_host_setting_the_server_binds_as_loopback_is_checked() {
    // `fhirpath-server` binds 127.0.0.1 when FHIRPATH_SERVER_HOST is not an
    // IP address.
    for host in ["localhost", "not an address"] {
        let config = ServerConfig {
            host: host.to_string(),
            ..ServerConfig::default()
        };
        assert_eq!(
            get(&config, "/health", Some(REBOUND)).await,
            StatusCode::MISDIRECTED_REQUEST,
            "{host}"
        );
        assert_eq!(
            get(&config, "/health", Some("localhost:3000")).await,
            StatusCode::OK,
            "{host}"
        );
    }
}

#[tokio::test]
async fn listed_hosts_are_answered_and_a_star_turns_the_check_off() {
    let listed = ServerConfig {
        host: "0.0.0.0".to_string(),
        allowed_hosts: "fhirpath.example".to_string(),
        ..ServerConfig::default()
    };
    assert_eq!(
        get(&listed, "/health", Some("FHIRPATH.example:443")).await,
        StatusCode::OK
    );
    assert_eq!(
        get(&listed, "/health", Some("127.0.0.1:3000")).await,
        StatusCode::OK
    );
    assert_eq!(
        get(&listed, "/health", Some(REBOUND)).await,
        StatusCode::MISDIRECTED_REQUEST
    );

    let any = ServerConfig {
        allowed_hosts: "*".to_string(),
        ..ServerConfig::default()
    };
    assert_eq!(get(&any, "/health", Some(REBOUND)).await, StatusCode::OK);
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
            ("localhost:3000", REBOUND),
            (REBOUND, "localhost:3000"),
            ("localhost:3000", "localhost:3000"),
        ] {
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
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let outcome: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(outcome["resourceType"], "OperationOutcome");
            assert_eq!(outcome["issue"][0]["code"], "invalid");
            assert!(
                outcome["issue"][0]["diagnostics"]
                    .as_str()
                    .unwrap()
                    .contains("more than one Host header"),
                "{outcome}"
            );
        }
    }
}
