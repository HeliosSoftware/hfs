//! `SOF_SERVER_API_TOKEN` makes every route but `/health` and `/metrics` need
//! `Authorization: Bearer <token>` (#3144). Without a token every route is
//! open as before.

use axum::http::StatusCode;
use axum_test::TestServer;
use helios_sof::app::{ServerConfig, create_app_with_config};
use serde_json::{Value, json};

const TOKEN: &str = "sof-test-token";

fn server(api_token: Option<&str>) -> TestServer {
    let config = ServerConfig {
        api_token: api_token.map(str::to_string),
        ..ServerConfig::default()
    };
    TestServer::new(create_app_with_config(&config)).expect("test server")
}

fn run_request() -> Value {
    json!({
        "resourceType": "Parameters",
        "parameter": [
            {"name": "subjectResource", "resource": {
                "resourceType": "ViewDefinition",
                "status": "active",
                "resource": "Patient",
                "select": [{"column": [{"name": "id", "path": "id"}]}]
            }},
            {"name": "resource", "resource": {"resourceType": "Patient", "id": "p1"}}
        ]
    })
}

#[tokio::test]
async fn without_a_token_every_route_is_open() {
    for api_token in [None, Some(""), Some("  ")] {
        let server = server(api_token);
        assert_eq!(server.get("/metadata").await.status_code(), StatusCode::OK);
        let run = server
            .post("/$sql-run")
            .add_header("Accept", "application/json")
            .json(&run_request())
            .await;
        assert_eq!(run.status_code(), StatusCode::OK);
    }
}

#[tokio::test]
async fn a_request_without_the_token_is_refused_with_a_bearer_challenge() {
    let server = server(Some(TOKEN));
    for authorization in [
        None,
        Some("Bearer wrong-token"),
        Some("Basic c29mLXRlc3QtdG9rZW4="),
    ] {
        let mut request = server
            .post("/$sql-run")
            .add_header("Accept", "application/json");
        if let Some(value) = authorization {
            request = request.add_header("Authorization", value);
        }
        let response = request.json(&run_request()).await;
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
    for path in ["/metadata", "/OperationDefinition/sof-sql-run", "/$sql-run"] {
        assert_eq!(
            server.get(path).await.status_code(),
            StatusCode::UNAUTHORIZED,
            "{path}"
        );
    }
}

#[tokio::test]
async fn a_request_with_the_token_goes_through() {
    let server = server(Some(TOKEN));
    let response = server
        .post("/$sql-run")
        .add_header("Accept", "application/json")
        .add_header("Authorization", "Bearer sof-test-token")
        .json(&run_request())
        .await;
    assert_eq!(response.status_code(), StatusCode::OK);
    let rows: Value = response.json();
    assert_eq!(rows[0]["id"], "p1");

    let metadata = server
        .get("/metadata")
        .add_header("Authorization", "bearer sof-test-token")
        .await;
    assert_eq!(metadata.status_code(), StatusCode::OK);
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
    let server = server(Some(TOKEN));
    let response = server
        .method(axum::http::Method::OPTIONS, "/$sql-run")
        .add_header("Origin", "https://app.example")
        .add_header("Access-Control-Request-Method", "POST")
        .add_header("Access-Control-Request-Headers", "authorization")
        .await;
    assert_ne!(response.status_code(), StatusCode::UNAUTHORIZED);
}
