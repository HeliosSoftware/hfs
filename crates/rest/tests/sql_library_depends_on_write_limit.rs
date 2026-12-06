//! The `depends-on` limit on a SQLQuery/SQLView Library write (#3190): a
//! Library declaring more entries than `$sql-run` accepts (4 x
//! `HFS_SOF_SQLQUERY_MAX_VDS`) is stored without resolving any of them, so
//! the write makes no terminology server call and materializes no table.

use std::sync::Arc;

use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::TestServer;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
use helios_persistence::core::ResourceStorage;
use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
use helios_rest::ServerConfig;
use serde_json::{Value, json};
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const X_TENANT_ID: HeaderName = HeaderName::from_static("x-tenant-id");
const CONTENT_TYPE: HeaderName = HeaderName::from_static("content-type");
const LIB_TYPE_SYSTEM: &str = "https://sql-on-fhir.org/ig/CodeSystem/LibraryTypesCodes";
const TENANT: &str = "test-tenant";
const VS_URL: &str = "http://example.org/ValueSet/cardio";
const LIB_URL: &str = "http://example.org/Library/wide";

/// With `HFS_SOF_SQLQUERY_MAX_VDS=1` a Library may declare 4 entries.
const LIMIT: usize = 4;

/// A terminology server that expands [`VS_URL`] to two codes and knows no
/// other ValueSet and no ConceptMap.
async fn terminology_server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/ValueSet/$expand"))
        .and(body_partial_json(
            json!({"parameter": [{"name": "url", "valueUri": VS_URL}]}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "resourceType": "ValueSet",
            "url": VS_URL,
            "expansion": {"total": 2, "contains": [
                {"system": "http://ids", "code": "a"},
                {"system": "http://ids", "code": "b"}
            ]}
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/ValueSet/$expand"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/ConceptMap"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"resourceType": "Bundle", "entry": []})),
        )
        .mount(&server)
        .await;
    server
}

fn server(terminology: &MockServer) -> (TestServer, Arc<SqliteBackend>) {
    let backend_config = SqliteBackendConfig {
        data_dir: Some(std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data")),
        ..Default::default()
    };
    let backend = SqliteBackend::with_config(":memory:", backend_config)
        .expect("failed to create SQLite backend");
    backend.init_schema().expect("failed to init schema");
    let backend = Arc::new(backend);
    let runner = backend.sof_runner().expect("a SOF runner");

    let config = ServerConfig {
        sof_sqlquery_max_vds: 1,
        terminology_server: Some(terminology.uri()),
        ..ServerConfig::for_testing()
    };
    let state = helios_rest::AppState::new(Arc::clone(&backend), config).with_sof_runner(runner);
    let server = TestServer::new(helios_rest::routing::fhir_routes::create_routes(state))
        .expect("failed to create test server");
    (server, backend)
}

fn with_headers(request: axum_test::TestRequest) -> axum_test::TestRequest {
    request
        .add_header(X_TENANT_ID, HeaderValue::from_static(TENANT))
        .add_header(
            CONTENT_TYPE,
            HeaderValue::from_static("application/fhir+json"),
        )
}

/// A SQLQuery Library with `count` `depends-on` entries, each a distinct
/// canonical nothing stores.
fn library(count: usize) -> Value {
    json!({
        "resourceType": "Library",
        "url": LIB_URL,
        "status": "active",
        "type": {"coding": [{"system": LIB_TYPE_SYSTEM, "code": "sql-query"}]},
        "content": [{"contentType": "application/sql", "data": B64.encode("SELECT 1 AS n")}],
        "relatedArtifact": (0..count).map(|i| json!({
            "type": "depends-on",
            "label": format!("t{i}"),
            "resource": format!("http://example.org/none/{i}")
        })).collect::<Vec<_>>(),
    })
}

async fn stored_rows(backend: &SqliteBackend, url: &str) -> Option<usize> {
    let tenant = TenantContext::new(TenantId::new(TENANT), TenantPermissions::full_access());
    backend
        .sof_terminology_store()
        .expect("terminology store")
        .load(&tenant, url)
        .await
        .expect("load")
        .map(|r| r.rows.len())
}

#[tokio::test]
async fn a_library_over_the_limit_is_stored_without_asking_the_terminology_server() {
    let ts = terminology_server().await;
    let (server, _backend) = server(&ts);

    let created = with_headers(server.post("/Library"))
        .json(&library(LIMIT + 1))
        .await;
    created.assert_status(StatusCode::CREATED);
    let stored = created.json::<Value>();
    assert_eq!(
        stored["relatedArtifact"].as_array().map(Vec::len),
        Some(LIMIT + 1),
        "the Library is stored as sent"
    );

    let asked = ts.received_requests().await.unwrap_or_default();
    assert!(
        asked.is_empty(),
        "the terminology server was asked {} time(s) for a Library past the limit",
        asked.len()
    );
}

#[tokio::test]
async fn a_library_at_the_limit_resolves_every_entry() {
    let ts = terminology_server().await;
    let (server, _backend) = server(&ts);

    with_headers(server.post("/Library"))
        .json(&library(LIMIT))
        .await
        .assert_status(StatusCode::CREATED);

    let asked = ts.received_requests().await.unwrap_or_default();
    let expansions = asked
        .iter()
        .filter(|r| r.url.path() == "/ValueSet/$expand")
        .count();
    assert_eq!(expansions, LIMIT, "one $expand per depends-on entry");
}

#[tokio::test]
async fn an_update_past_the_limit_drops_the_tables_the_library_held() {
    let ts = terminology_server().await;
    let (server, backend) = server(&ts);

    let mut lib = library(0);
    lib["relatedArtifact"] = json!([
        {"type": "depends-on", "label": "cardio", "resource": VS_URL}
    ]);
    let created = with_headers(server.post("/Library")).json(&lib).await;
    created.assert_status(StatusCode::CREATED);
    let id = created.json::<Value>()["id"]
        .as_str()
        .expect("assigned id")
        .to_string();
    assert_eq!(stored_rows(&backend, VS_URL).await, Some(2));

    ts.reset().await;
    let mut wide = library(LIMIT);
    wide["id"] = json!(id);
    wide["relatedArtifact"]
        .as_array_mut()
        .expect("relatedArtifact")
        .push(json!({"type": "depends-on", "label": "cardio", "resource": VS_URL}));
    with_headers(server.put(&format!("/Library/{id}")))
        .json(&wide)
        .await
        .assert_status(StatusCode::OK);

    let asked = ts.received_requests().await.unwrap_or_default();
    assert!(asked.is_empty(), "asked {} time(s)", asked.len());
    assert_eq!(stored_rows(&backend, VS_URL).await, None);
}

#[tokio::test]
async fn sql_run_refuses_the_stored_library_naming_the_limit() {
    let ts = terminology_server().await;
    let (server, _backend) = server(&ts);

    with_headers(server.post("/Library"))
        .json(&library(LIMIT + 1))
        .await
        .assert_status(StatusCode::CREATED);

    let response = with_headers(server.post("/$sql-run"))
        .json(&json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "_format", "valueCode": "json"},
                {"name": "subjectCanonical", "valueCanonical": LIB_URL}
            ]
        }))
        .await;
    response.assert_status(StatusCode::BAD_REQUEST);
    let text = response.text();
    assert!(text.contains("declares 5"), "{text}");
    assert!(text.contains("at most 4"), "{text}");
}
