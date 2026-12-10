use std::path::PathBuf;
use std::sync::Arc;

use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::TestServer;
use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
use helios_rest::ServerConfig;
use helios_rest::config::{MultitenancyConfig, TenantRoutingMode};
use serde_json::{Value, json};

const X_TENANT_ID: HeaderName = HeaderName::from_static("x-tenant-id");

fn tenant() -> HeaderValue {
    HeaderValue::from_static("test-tenant")
}

async fn test_server() -> TestServer {
    let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../data")
        .canonicalize()
        .expect("repo data dir");
    let backend = SqliteBackend::with_config(
        ":memory:",
        SqliteBackendConfig {
            data_dir: Some(data_dir),
            ..Default::default()
        },
    )
    .expect("in-memory SQLite");
    backend.init_schema().expect("init schema");

    let config = ServerConfig {
        multitenancy: MultitenancyConfig {
            routing_mode: TenantRoutingMode::HeaderOnly,
            ..Default::default()
        },
        base_url: "http://localhost:8080".to_string(),
        default_tenant: "test-tenant".to_string(),
        ..ServerConfig::for_testing()
    };
    let state = helios_rest::AppState::new(Arc::new(backend), config);
    let app = helios_rest::routing::fhir_routes::create_routes(state);
    TestServer::new(app).expect("test server")
}

fn patient(id: Option<Value>) -> Value {
    let mut resource = json!({
        "resourceType": "Patient",
        "name": [{"family": "Neal"}],
        "identifier": [{"system": "http://example.org/mrn", "value": "ne123"}]
    });
    if let Some(id) = id {
        resource["id"] = id;
    }
    resource
}

async fn assert_not_stored(server: &TestServer, id: &str) {
    let read = server
        .get(&format!("/Patient/{id}"))
        .add_header(X_TENANT_ID, tenant())
        .await;
    assert_eq!(read.status_code(), StatusCode::NOT_FOUND, "{id} was stored");
}

fn issue_code(outcome: &Value) -> &str {
    outcome["issue"][0]["code"].as_str().unwrap_or_default()
}

#[tokio::test]
async fn put_without_a_body_id_is_refused_as_required() {
    let server = test_server().await;
    let response = server
        .put("/Patient/p1")
        .add_header(X_TENANT_ID, tenant())
        .json(&patient(None))
        .await;
    assert_eq!(response.status_code(), StatusCode::BAD_REQUEST);
    let outcome: Value = response.json();
    assert_eq!(issue_code(&outcome), "required", "{outcome}");
    assert_not_stored(&server, "p1").await;
}

#[tokio::test]
async fn put_with_a_non_string_body_id_is_refused_as_value() {
    let server = test_server().await;
    let response = server
        .put("/Patient/p1")
        .add_header(X_TENANT_ID, tenant())
        .json(&patient(Some(json!(7))))
        .await;
    assert_eq!(response.status_code(), StatusCode::BAD_REQUEST);
    let outcome: Value = response.json();
    assert_eq!(issue_code(&outcome), "value", "{outcome}");
    assert_not_stored(&server, "p1").await;
}

#[tokio::test]
async fn put_with_a_mismatched_body_id_is_still_refused() {
    let server = test_server().await;
    let response = server
        .put("/Patient/p1")
        .add_header(X_TENANT_ID, tenant())
        .json(&patient(Some(json!("other"))))
        .await;
    assert_eq!(response.status_code(), StatusCode::BAD_REQUEST);
    assert_not_stored(&server, "p1").await;
    assert_not_stored(&server, "other").await;
}

#[tokio::test]
async fn put_with_a_matching_body_id_still_creates() {
    let server = test_server().await;
    let response = server
        .put("/Patient/p1")
        .add_header(X_TENANT_ID, tenant())
        .json(&patient(Some(json!("p1"))))
        .await;
    assert_eq!(response.status_code(), StatusCode::CREATED);
}

#[tokio::test]
async fn conditional_put_may_omit_the_body_id() {
    let server = test_server().await;
    let response = server
        .put("/Patient?identifier=ne123")
        .add_header(X_TENANT_ID, tenant())
        .json(&patient(None))
        .await;
    assert_eq!(response.status_code(), StatusCode::CREATED);
}

#[tokio::test]
async fn a_batch_put_entry_without_a_body_id_fails_alone() {
    let server = test_server().await;
    let response = server
        .post("/")
        .add_header(X_TENANT_ID, tenant())
        .json(&json!({
            "resourceType": "Bundle",
            "type": "batch",
            "entry": [
                {
                    "resource": patient(None),
                    "request": {"method": "PUT", "url": "Patient/batch-bad"}
                },
                {
                    "resource": patient(Some(json!("batch-good"))),
                    "request": {"method": "PUT", "url": "Patient/batch-good"}
                }
            ]
        }))
        .await;
    assert_eq!(response.status_code(), StatusCode::OK);
    let bundle: Value = response.json();
    let entries = bundle["entry"].as_array().expect("batch entries");
    assert_eq!(entries.len(), 2, "{bundle}");
    assert!(
        entries[0]["response"]["status"]
            .as_str()
            .unwrap_or_default()
            .starts_with("400"),
        "{bundle}"
    );
    assert_eq!(
        issue_code(&entries[0]["response"]["outcome"]),
        "required",
        "{bundle}"
    );
    assert!(
        entries[1]["response"]["status"]
            .as_str()
            .unwrap_or_default()
            .starts_with("201"),
        "{bundle}"
    );
    assert_not_stored(&server, "batch-bad").await;
}

#[tokio::test]
async fn a_batch_put_entry_with_a_mismatched_body_id_fails_alone() {
    let server = test_server().await;
    let response = server
        .post("/")
        .add_header(X_TENANT_ID, tenant())
        .json(&json!({
            "resourceType": "Bundle",
            "type": "batch",
            "entry": [{
                "resource": patient(Some(json!("somebody-else"))),
                "request": {"method": "PUT", "url": "Patient/batch-mismatch"}
            }]
        }))
        .await;
    assert_eq!(response.status_code(), StatusCode::OK);
    let bundle: Value = response.json();
    assert!(
        bundle["entry"][0]["response"]["status"]
            .as_str()
            .unwrap_or_default()
            .starts_with("400"),
        "{bundle}"
    );
    assert_not_stored(&server, "batch-mismatch").await;
    assert_not_stored(&server, "somebody-else").await;
}

#[tokio::test]
async fn a_conditional_batch_put_entry_may_omit_the_body_id() {
    let server = test_server().await;
    let response = server
        .post("/")
        .add_header(X_TENANT_ID, tenant())
        .json(&json!({
            "resourceType": "Bundle",
            "type": "batch",
            "entry": [{
                "resource": patient(None),
                "request": {"method": "PUT", "url": "Patient?identifier=ne123"}
            }]
        }))
        .await;
    assert_eq!(response.status_code(), StatusCode::OK);
    let bundle: Value = response.json();
    assert!(
        bundle["entry"][0]["response"]["status"]
            .as_str()
            .unwrap_or_default()
            .starts_with("201"),
        "{bundle}"
    );
}

#[tokio::test]
async fn a_transaction_put_entry_without_a_body_id_refuses_the_bundle() {
    let server = test_server().await;
    let response = server
        .post("/")
        .add_header(X_TENANT_ID, tenant())
        .json(&json!({
            "resourceType": "Bundle",
            "type": "transaction",
            "entry": [
                {
                    "resource": patient(Some(json!("tx-good"))),
                    "request": {"method": "PUT", "url": "Patient/tx-good"}
                },
                {
                    "resource": patient(None),
                    "request": {"method": "PUT", "url": "Patient/tx-bad"}
                }
            ]
        }))
        .await;
    assert_eq!(response.status_code(), StatusCode::BAD_REQUEST);
    let outcome: Value = response.json();
    assert_eq!(issue_code(&outcome), "required", "{outcome}");
    assert_not_stored(&server, "tx-good").await;
    assert_not_stored(&server, "tx-bad").await;
}

#[tokio::test]
async fn a_transaction_put_entry_with_a_mismatched_body_id_refuses_the_bundle() {
    let server = test_server().await;
    let response = server
        .post("/")
        .add_header(X_TENANT_ID, tenant())
        .json(&json!({
            "resourceType": "Bundle",
            "type": "transaction",
            "entry": [
                {
                    "resource": patient(Some(json!("tx-sibling"))),
                    "request": {"method": "PUT", "url": "Patient/tx-sibling"}
                },
                {
                    "resource": patient(Some(json!("somebody-else"))),
                    "request": {"method": "PUT", "url": "Patient/tx-mismatch"}
                }
            ]
        }))
        .await;
    assert_eq!(response.status_code(), StatusCode::BAD_REQUEST);
    assert_not_stored(&server, "tx-sibling").await;
    assert_not_stored(&server, "tx-mismatch").await;
    assert_not_stored(&server, "somebody-else").await;
}

#[tokio::test]
async fn a_conditional_transaction_put_entry_may_omit_the_body_id() {
    let server = test_server().await;
    let response = server
        .post("/")
        .add_header(X_TENANT_ID, tenant())
        .json(&json!({
            "resourceType": "Bundle",
            "type": "transaction",
            "entry": [{
                "resource": patient(None),
                "request": {"method": "PUT", "url": "Patient?identifier=ne123"}
            }]
        }))
        .await;
    assert_eq!(response.status_code(), StatusCode::OK);
}

#[tokio::test]
async fn a_transaction_post_entry_still_ignores_the_body_id() {
    let server = test_server().await;
    let response = server
        .post("/")
        .add_header(X_TENANT_ID, tenant())
        .json(&json!({
            "resourceType": "Bundle",
            "type": "transaction",
            "entry": [{
                "resource": patient(Some(json!("client-chosen"))),
                "request": {"method": "POST", "url": "Patient"}
            }]
        }))
        .await;
    assert_eq!(response.status_code(), StatusCode::OK);
    assert_not_stored(&server, "client-chosen").await;
}
