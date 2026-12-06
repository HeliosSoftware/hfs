//! A stored StructureDefinition never replaces a core schema: it is resolved
//! by its canonical `url` only, and core names keep resolving to the core
//! pack.

use std::path::PathBuf;
use std::sync::Arc;

use axum::http::StatusCode;
use axum_test::TestServer;
use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
use helios_rest::{AppState, ServerConfig};
use serde_json::{Value, json};

fn server() -> TestServer {
    let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data");
    let backend = SqliteBackend::with_config(
        ":memory:",
        SqliteBackendConfig {
            data_dir: Some(data_dir),
            ..Default::default()
        },
    )
    .expect("SQLite backend");
    backend.init_schema().expect("SQLite schema");
    let state = AppState::new(Arc::new(backend), ServerConfig::for_testing());
    TestServer::new(helios_rest::routing::fhir_routes::create_routes(state)).expect("test server")
}

fn shadow(url: &str, name: &str) -> Value {
    json!({
        "resourceType": "StructureDefinition",
        "id": "shadow",
        "url": url,
        "name": name,
        "status": "active",
        "kind": "resource",
        "abstract": false,
        "type": "Patient",
        "derivation": "specialization",
        "differential": {"element": [
            {"id": "Patient", "path": "Patient"},
            {"id": "Patient.birthDate", "path": "Patient.birthDate",
             "type": [{"code": "string"}]},
            {"id": "Patient.gender", "path": "Patient.gender",
             "type": [{"code": "integer"}]}
        ]}
    })
}

async fn error_expressions(server: &TestServer) -> Vec<String> {
    let response = server
        .post("/Patient/$validate")
        .json(&json!({"resourceType": "Patient", "birthDate": "not-a-date", "gender": 5}))
        .await;
    response.assert_status_ok();
    let outcome: Value = response.json();
    outcome["issue"]
        .as_array()
        .expect("issues")
        .iter()
        .filter(|issue| issue["severity"] == "error")
        .filter_map(|issue| issue["expression"][0].as_str().map(str::to_string))
        .collect()
}

#[tokio::test]
async fn a_stored_definition_does_not_replace_the_core_patient_schema() {
    for (url, name) in [
        (
            "https://example.invalid/StructureDefinition/anything",
            "Patient",
        ),
        ("http://hl7.org/fhir/StructureDefinition/Patient", "Shadow"),
        ("Patient", "Shadow"),
    ] {
        let server = server();
        let before = error_expressions(&server).await;
        assert!(
            before.iter().any(|e| e == "Patient.birthDate"),
            "{before:?}"
        );
        assert!(before.iter().any(|e| e == "Patient.gender"), "{before:?}");

        server
            .put("/StructureDefinition/shadow")
            .json(&shadow(url, name))
            .await
            .assert_status(StatusCode::CREATED);

        assert_eq!(error_expressions(&server).await, before, "url {url}");
    }
}
