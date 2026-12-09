//! A resource whose JSON keys cannot be FHIR element names is refused on
//! create, update and import, so the JSON and XML forms of every stored
//! resource carry the same elements.

#![cfg(feature = "sqlite")]

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use helios_hts::{backends::SqliteTerminologyBackend, config::HtsConfig, state::AppState};
use helios_persistence::backends::sqlite::SqliteBackend;
use serde_json::{Value, json};
use tower::ServiceExt;

struct App {
    router: Router,
    _directory: tempfile::TempDir,
}

impl App {
    fn new() -> Self {
        let directory = tempfile::tempdir().expect("temporary SQLite directory");
        let path = directory.path().join("element-names.db");
        let store = SqliteBackend::open(&path).expect("open resource store");
        store.init_schema().expect("initialize resource store");
        let backend =
            SqliteTerminologyBackend::new(path.to_str().unwrap()).expect("open terminology store");
        let state = AppState::new(backend).with_resource_store(store);
        Self {
            router: helios_hts::server::create_app(&HtsConfig::default(), state),
            _directory: directory,
        }
    }

    async fn send(
        &self,
        method: &str,
        path: &str,
        accept: &str,
        body: Option<&Value>,
    ) -> (StatusCode, String) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/fhir+json")
            .header("accept", accept)
            .body(body.map_or_else(Body::empty, |value| Body::from(value.to_string())))
            .unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn json(&self, method: &str, path: &str, body: Option<&Value>) -> (StatusCode, Value) {
        let (status, text) = self.send(method, path, "application/fhir+json", body).await;
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }
}

fn code_system(url: &str) -> Value {
    json!({
        "resourceType": "CodeSystem",
        "url": url,
        "status": "active",
        "content": "complete",
        "concept": [{"code": "a", "display": "A"}]
    })
}

fn diagnostics(outcome: &Value) -> &str {
    assert_eq!(outcome["resourceType"], "OperationOutcome", "{outcome}");
    outcome["issue"][0]["diagnostics"].as_str().unwrap_or("")
}

fn has_no_entries(bundle: &Value) -> bool {
    bundle["entry"].as_array().is_none_or(Vec::is_empty)
}

#[tokio::test]
async fn create_refuses_a_key_that_is_not_an_element_name() {
    let app = App::new();
    let mut body = code_system("http://example.org/element-names/create");
    body["a/><injected"] = json!({"c": 1});

    let (status, outcome) = app.json("POST", "/CodeSystem", Some(&body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{outcome}");
    assert!(diagnostics(&outcome).contains("a/><injected"), "{outcome}");

    let (status, bundle) = app
        .json(
            "GET",
            "/CodeSystem?url=http://example.org/element-names/create",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{bundle}");
    assert!(has_no_entries(&bundle), "{bundle}");
}

#[tokio::test]
async fn create_refuses_a_nested_key_that_is_not_an_element_name() {
    let app = App::new();
    let mut body = code_system("http://example.org/element-names/nested");
    body["concept"][0]["not a name"] = json!("x");

    let (status, outcome) = app.json("POST", "/CodeSystem", Some(&body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{outcome}");
    assert!(diagnostics(&outcome).contains("not a name"), "{outcome}");
}

#[tokio::test]
async fn update_refuses_a_key_that_is_not_an_element_name_and_keeps_the_stored_resource() {
    let app = App::new();
    let (status, created) = app
        .json(
            "POST",
            "/CodeSystem",
            Some(&code_system("http://example.org/element-names/update")),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().expect("created id").to_owned();

    let mut update = code_system("http://example.org/element-names/update");
    update["id"] = json!(id);
    update["1starts"] = json!(true);
    let (status, outcome) = app
        .json("PUT", &format!("/CodeSystem/{id}"), Some(&update))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{outcome}");
    assert!(diagnostics(&outcome).contains("1starts"), "{outcome}");

    let (status, stored) = app.json("GET", &format!("/CodeSystem/{id}"), None).await;
    assert_eq!(status, StatusCode::OK, "{stored}");
    assert!(stored.get("1starts").is_none(), "{stored}");
}

#[tokio::test]
async fn an_accepted_resource_has_the_same_elements_in_json_and_xml() {
    let app = App::new();
    let mut body = code_system("http://example.org/element-names/accepted");
    body["title"] = json!("Accepted");
    body["_title"] = json!({"extension": [{"url": "http://example.org/e", "valueString": "x"}]});

    let (status, created) = app.json("POST", "/CodeSystem", Some(&body)).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().expect("created id");

    let (status, stored) = app.json("GET", &format!("/CodeSystem/{id}"), None).await;
    assert_eq!(status, StatusCode::OK, "{stored}");
    let (status, xml) = app
        .send(
            "GET",
            &format!("/CodeSystem/{id}"),
            "application/fhir+xml",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{xml}");
    for key in stored.as_object().expect("resource object").keys() {
        if key != "resourceType" {
            assert!(xml.contains(&format!("<{key}")), "{key} missing in {xml}");
        }
    }
}

#[tokio::test]
async fn import_skips_the_offending_entry_and_reports_it() {
    let app = App::new();
    let mut bad = code_system("http://example.org/element-names/import-bad");
    bad["id"] = json!("import-bad");
    bad["a:b"] = json!("x");
    let mut good = code_system("http://example.org/element-names/import-good");
    good["id"] = json!("import-good");
    let bundle = json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": [{"resource": bad}, {"resource": good}]
    });

    let (status, body) = app.json("POST", "/import", Some(&bundle)).await;
    assert_eq!(status, StatusCode::MULTI_STATUS, "{body}");
    assert_eq!(body["code_systems"].as_u64(), Some(1), "{body}");
    let errors = body["errors"].as_array().expect("errors array");
    assert_eq!(errors.len(), 1, "{body}");
    let error = errors[0].as_str().unwrap_or("");
    assert!(error.contains("CodeSystem 'import-bad' skipped"), "{body}");
    assert!(error.contains("a:b"), "{body}");

    let (status, found) = app
        .json(
            "GET",
            "/CodeSystem?url=http://example.org/element-names/import-bad",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{found}");
    assert!(has_no_entries(&found), "{found}");
}
