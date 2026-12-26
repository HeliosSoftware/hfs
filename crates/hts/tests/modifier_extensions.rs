//! A resource with a modifier extension or implicit rules the server does not
//! understand is stored and returned, and refused by every operation that
//! would use it (issue #4125). SQLite; the PostgreSQL twins of these tests
//! are in `postgres_http_tests.rs`, and the unit tests in
//! `src/modifiers.rs`.

#![cfg(feature = "sqlite")]

#[path = "common/modifier_scenarios.rs"]
mod modifier_scenarios;

use axum::Router;
use helios_hts::{backends::SqliteTerminologyBackend, config::HtsConfig, state::AppState};
use helios_persistence::backends::sqlite::SqliteBackend;

struct App {
    router: Router,
    index: std::sync::Arc<helios_hts::modifiers::RefusedIndexCache>,
    path: std::path::PathBuf,
    _directory: tempfile::TempDir,
}

impl App {
    fn new() -> Self {
        let directory = tempfile::tempdir().expect("temporary SQLite directory");
        let path = directory.path().join("modifiers.db");
        let (router, index) = Self::open(&path);
        Self {
            router,
            index,
            path,
            _directory: directory,
        }
    }

    fn open(
        path: &std::path::Path,
    ) -> (
        Router,
        std::sync::Arc<helios_hts::modifiers::RefusedIndexCache>,
    ) {
        let store = SqliteBackend::open(path).expect("open resource store");
        store.init_schema().expect("initialize resource store");
        let backend =
            SqliteTerminologyBackend::new(path.to_str().unwrap()).expect("open terminology store");
        let index = backend.refused_index_cache();
        let state = AppState::new(backend).with_resource_store(store);
        (
            helios_hts::server::create_app(&HtsConfig::default(), state),
            index,
        )
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn stored_resources_are_refused_on_use() {
    let app = App::new();
    modifier_scenarios::stored_resources_are_refused_on_use(&app.router, "http://example.org/a")
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_write_changes_the_verdict() {
    let app = App::new();
    modifier_scenarios::a_write_changes_the_verdict(&app.router, "http://example.org/b").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn request_resources_are_refused_on_use() {
    let app = App::new();
    modifier_scenarios::request_resources_are_refused_on_use(&app.router, "http://example.org/c")
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn translate_without_a_url_leaves_refused_maps_out() {
    let app = App::new();
    modifier_scenarios::translate_without_a_url_leaves_refused_maps_out(
        &app.router,
        "http://example.org/e",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stored_value_set_with_a_refused_supplement_is_refused() {
    let app = App::new();
    modifier_scenarios::a_stored_value_set_with_a_refused_supplement_is_refused(
        &app.router,
        "http://example.org/f",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_global_supplement_is_left_out() {
    let app = App::new();
    modifier_scenarios::a_refused_global_supplement_is_left_out(
        &app.router,
        "http://example.org/i",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn text_equal_to_a_refused_url_is_not_a_reference() {
    let app = App::new();
    modifier_scenarios::text_equal_to_a_refused_url_is_not_a_reference(
        &app.router,
        "http://example.org/g",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_check_costs_a_bounded_number_of_statements() {
    let app = App::new();
    let index = app.index.clone();
    modifier_scenarios::the_check_costs_a_bounded_number_of_statements(
        &app.router,
        "http://example.org/h",
        &move || index.statement_counts(),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn names_in_the_request_do_not_weaken_the_check() {
    let app = App::new();
    let index = app.index.clone();
    modifier_scenarios::names_in_the_request_do_not_weaken_the_check(
        &app.router,
        "http://example.org/j",
        &move || index.get().map(|i| i.remembered_size()).unwrap_or_default(),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stored_expansion_does_not_stand_in_for_a_refused_resource() {
    let app = App::new();
    modifier_scenarios::a_stored_expansion_does_not_stand_in_for_a_refused_resource(
        &app.router,
        "http://example.org/k",
    )
    .await;
}

/// A database written before the `use_refusal` column existed is assessed
/// when it is opened.
#[tokio::test(flavor = "multi_thread")]
async fn a_database_from_before_the_column_is_assessed_on_open() {
    let app = App::new();
    modifier_scenarios::stored_resources_are_refused_on_use(&app.router, "http://example.org/d")
        .await;
    {
        let conn = rusqlite::Connection::open(&app.path).unwrap();
        for table in ["code_systems", "value_sets", "concept_maps"] {
            conn.execute_batch(&format!(
                "DROP INDEX idx_{table}_use_refusal; DROP INDEX idx_{table}_unassessed;
                 ALTER TABLE {table} DROP COLUMN use_refusal;"
            ))
            .unwrap();
        }
    }
    let (reopened, _) = App::open(&app.path);
    let lookup = serde_json::json!({"resourceType": "Parameters", "parameter": [
        {"name": "system", "valueUri": "http://example.org/d/cs"},
        {"name": "code", "valueCode": "a"}
    ]});
    let request = axum::http::Request::builder()
        .method("POST")
        .uri("/CodeSystem/$lookup")
        .header("content-type", "application/fhir+json")
        .body(axum::body::Body::from(lookup.to_string()))
        .unwrap();
    let response = tower::ServiceExt::oneshot(reopened, request).await.unwrap();
    assert_eq!(
        response.status(),
        axum::http::StatusCode::UNPROCESSABLE_ENTITY
    );
}
