//! `FHIRPATH_SERVER_API_TOKEN` makes every route but `/health` and `/metrics`
//! need `Authorization: Bearer <token>` (#3144). Without a token every route is
//! open as before.

use axum::http::StatusCode;
use axum_test::TestServer;
use helios_fhirpath::server::{ServerConfig, create_app};
use serde_json::{Value, json};

const TOKEN: &str = "fhirpath-test-token";

fn server(api_token: Option<&str>) -> TestServer {
    let config = ServerConfig {
        api_token: api_token.map(str::to_string),
        ..ServerConfig::default()
    };
    TestServer::new(create_app(&config)).expect("test server")
}

fn request() -> Value {
    json!({
        "resourceType": "Parameters",
        "parameter": [
            {"name": "expression", "valueString": "Patient.id"},
            {"name": "resource", "resource": {"resourceType": "Patient", "id": "p1"}}
        ]
    })
}

#[tokio::test]
async fn without_a_token_every_route_is_open() {
    for api_token in [None, Some(""), Some("  ")] {
        let response = server(api_token).post("/").json(&request()).await;
        assert_eq!(response.status_code(), StatusCode::OK, "{api_token:?}");
    }
}

#[tokio::test]
async fn a_request_without_the_token_is_refused_with_a_bearer_challenge() {
    let server = server(Some(TOKEN));
    for authorization in [
        None,
        Some("Bearer wrong-token"),
        Some("Basic ZmhpcnBhdGgtdGVzdC10b2tlbg=="),
    ] {
        let mut call = server.post("/");
        if let Some(value) = authorization {
            call = call.add_header("Authorization", value);
        }
        let response = call.json(&request()).await;
        assert_eq!(
            response.status_code(),
            StatusCode::UNAUTHORIZED,
            "{authorization:?}"
        );
        assert_eq!(response.header("www-authenticate"), "Bearer");
        let outcome: Value = response.json();
        assert_eq!(outcome["resourceType"], "OperationOutcome");
        assert_eq!(outcome["issue"][0]["code"], "login");
        assert!(!response.text().contains(TOKEN));
    }
    #[cfg(feature = "R4")]
    assert_eq!(
        server.post("/r4").json(&request()).await.status_code(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn a_request_with_the_token_goes_through() {
    let response = server(Some(TOKEN))
        .post("/")
        .add_header("Authorization", "Bearer fhirpath-test-token")
        .json(&request())
        .await;
    assert_eq!(response.status_code(), StatusCode::OK);
    assert!(response.text().contains("p1"), "{}", response.text());
}

#[tokio::test]
async fn health_and_metrics_stay_open_with_a_token() {
    let server = server(Some(TOKEN));
    assert_eq!(server.get("/health").await.status_code(), StatusCode::OK);
    assert_ne!(
        server.get("/metrics").await.status_code(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn a_cors_preflight_is_answered_without_the_token() {
    let response = server(Some(TOKEN))
        .method(axum::http::Method::OPTIONS, "/")
        .add_header("Origin", "https://fhirpath-lab.example")
        .add_header("Access-Control-Request-Method", "POST")
        .add_header("Access-Control-Request-Headers", "authorization")
        .await;
    assert_ne!(response.status_code(), StatusCode::UNAUTHORIZED);
}
