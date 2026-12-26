#![cfg(all(feature = "xml", feature = "R4", feature = "sqlite"))]

use std::sync::Arc;

use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::TestServer;
use helios_rest::ServerConfig;

const CONTENT_TYPE: HeaderName = HeaderName::from_static("content-type");
const FHIR_XML: HeaderValue = HeaderValue::from_static("application/fhir+xml");

const DEEPEST_EXTENSIONS: usize = 63;

fn server() -> TestServer {
    let backend =
        helios_persistence::backends::sqlite::SqliteBackend::in_memory().expect("in-memory sqlite");
    backend.init_schema().expect("init schema");
    let state = helios_rest::AppState::new(Arc::new(backend), ServerConfig::for_testing());
    TestServer::new(helios_rest::routing::fhir_routes::create_routes(state)).expect("test server")
}

fn patient(id: &str, extensions: usize) -> String {
    format!(
        "<Patient xmlns=\"http://hl7.org/fhir\"><id value=\"{id}\"/>{}<extension url=\"http://example.org/x\"><valueString value=\"v\"/></extension>{}</Patient>",
        "<extension url=\"http://example.org/x\">".repeat(extensions - 1),
        "</extension>".repeat(extensions - 1)
    )
}

async fn put(server: &TestServer, id: &str, extensions: usize) -> StatusCode {
    server
        .put(&format!("/Patient/{id}"))
        .add_header(CONTENT_TYPE, FHIR_XML)
        .bytes(patient(id, extensions).into())
        .await
        .status_code()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn the_deepest_xml_accepted_can_be_read_searched_and_deleted() {
    let server = server();

    assert_eq!(
        put(&server, "deep", DEEPEST_EXTENSIONS).await,
        StatusCode::CREATED
    );

    assert_eq!(
        server.get("/Patient/deep").await.status_code(),
        StatusCode::OK
    );
    assert_eq!(server.get("/Patient").await.status_code(), StatusCode::OK);
    assert_eq!(
        server.get("/Patient/deep/_history").await.status_code(),
        StatusCode::OK
    );
    let deleted = server.delete("/Patient/deep").await.status_code();
    assert!(deleted.is_success(), "{deleted}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn xml_nested_deeper_than_json_holds_is_refused_and_not_stored() {
    let server = server();

    for extensions in [DEEPEST_EXTENSIONS + 1, 100, 127, 10_000] {
        assert_eq!(
            put(&server, "deep", extensions).await,
            StatusCode::BAD_REQUEST,
            "{extensions}"
        );
    }

    assert_eq!(
        server.get("/Patient/deep").await.status_code(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(server.get("/Patient").await.status_code(), StatusCode::OK);
}
