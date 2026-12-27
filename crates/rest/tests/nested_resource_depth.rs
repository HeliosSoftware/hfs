//! A resource nested as deep as a JSON request body may be is stored and answered
//! in every format, on a worker with tokio's default stack.

use std::sync::Arc;

use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::TestServer;
use helios_rest::ServerConfig;
use serde_json::{Value, json};

const ACCEPT: HeaderName = HeaderName::from_static("accept");
const CONTENT_TYPE: HeaderName = HeaderName::from_static("content-type");
const FHIR_JSON: HeaderValue = HeaderValue::from_static("application/fhir+json");
#[cfg(feature = "xml")]
const FHIR_XML: HeaderValue = HeaderValue::from_static("application/fhir+xml");

const DEPTH: usize = 60;

fn server() -> TestServer {
    let backend =
        helios_persistence::backends::sqlite::SqliteBackend::in_memory().expect("in-memory sqlite");
    backend.init_schema().expect("init schema");
    let state = helios_rest::AppState::new(Arc::new(backend), ServerConfig::for_testing());
    TestServer::new(helios_rest::routing::fhir_routes::create_routes(state)).expect("test server")
}

fn patient() -> Value {
    let mut extension = json!({"url": "http://example.org/x", "valueString": "innermost"});
    for _ in 1..DEPTH {
        extension = json!({"url": "http://example.org/x", "extension": [extension]});
    }
    json!({"resourceType": "Patient", "id": "deep", "extension": [extension]})
}

async fn store(server: &TestServer) {
    server
        .put("/Patient/deep")
        .add_header(CONTENT_TYPE, FHIR_JSON)
        .add_header(ACCEPT, FHIR_JSON)
        .bytes(patient().to_string().into())
        .await
        .assert_status(StatusCode::CREATED);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn stores_and_reads_a_deeply_nested_resource_as_json() {
    let server = server();
    store(&server).await;
    let response = server
        .get("/Patient/deep")
        .add_header(ACCEPT, FHIR_JSON)
        .await;
    response.assert_status_ok();
    let read: Value = response.json();
    assert_eq!(read["extension"], patient()["extension"]);
}

#[cfg(feature = "xml")]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn answers_a_deeply_nested_resource_as_xml() {
    let server = server();
    store(&server).await;
    let response = server
        .get("/Patient/deep")
        .add_header(ACCEPT, FHIR_XML)
        .await;
    response.assert_status_ok();
    let xml = response.text();
    assert_eq!(xml.matches("<extension").count(), DEPTH);
    assert!(xml.contains("innermost"));
}

#[cfg(feature = "xml")]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn validates_a_deeply_nested_resource_sent_as_json() {
    let server = server();
    let response = server
        .post("/Patient/$validate")
        .add_header(CONTENT_TYPE, FHIR_JSON)
        .add_header(ACCEPT, FHIR_XML)
        .bytes(patient().to_string().into())
        .await;
    assert_ne!(response.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
}
