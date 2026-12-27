//! The answer of `ConceptMap/$translate` (issue #4129) on SQLite: the parts
//! of a match in the FHIR version served, the reasons a named map gives no
//! translation, `unmapped`, reverse translation, CodeableConcepts, value
//! sets in place of codes, and a database written before the map groups
//! were stored. The PostgreSQL twins of these tests are in
//! `postgres_http_tests.rs`; the scenarios are in
//! `common/translate_scenarios.rs`.

#![cfg(feature = "sqlite")]

mod common;

use common::{TestApp, translate_scenarios as scenarios};
use helios_hts::{backends::SqliteTerminologyBackend, config::HtsConfig, state::AppState};

#[tokio::test]
async fn matches_have_the_parts_of_the_version_served() {
    let app = TestApp::new();
    scenarios::matches_have_the_parts_of_the_version_served(app.router(), "http://t.example/a")
        .await;
}

#[tokio::test]
async fn the_request_is_read_in_both_spellings() {
    let app = TestApp::new();
    scenarios::the_request_is_read_in_both_spellings(app.router(), "http://t.example/b").await;
}

#[tokio::test]
async fn a_named_map_says_why_it_gives_no_translation() {
    let app = TestApp::new();
    scenarios::a_named_map_says_why_it_gives_no_translation(app.router(), "http://t.example/c")
        .await;
}

#[tokio::test]
async fn unmapped_codes_and_delegation() {
    let app = TestApp::new();
    scenarios::unmapped_codes_and_delegation(app.router(), "http://t.example/d").await;
}

#[tokio::test]
async fn reverse_translation() {
    let app = TestApp::new();
    scenarios::reverse_translation(app.router(), "http://t.example/e").await;
}

#[tokio::test]
async fn every_coding_of_a_codeable_concept_is_translated() {
    let app = TestApp::new();
    scenarios::every_coding_of_a_codeable_concept_is_translated(app.router(), "http://t.example/f")
        .await;
}

#[tokio::test]
async fn value_sets_in_place_of_codes() {
    let app = TestApp::new();
    scenarios::value_sets_in_place_of_codes(app.router(), "http://t.example/g").await;
}

#[tokio::test]
async fn a_map_written_in_r4() {
    let app = TestApp::new();
    scenarios::a_map_written_in_r4(app.router(), "http://t.example/h").await;
}

#[tokio::test]
async fn a_batch_entry_gets_the_same_answer() {
    let app = TestApp::new();
    scenarios::a_batch_entry_gets_the_same_answer(app.router(), "http://t.example/i").await;
}

/// A database written before `$translate` stored the groups of a map
/// (`concept_map_groups`, `concept_map_elements.extra`,
/// `concept_maps.groups_indexed`): opening it adds them from the stored
/// resources, and the maps answer as freshly imported ones do. A map with
/// no stored resource keeps its element rows and gets the groups they show.
#[tokio::test]
async fn a_database_from_before_the_groups_were_stored_is_indexed_on_open() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("hts.db");
    let open = || {
        let backend = SqliteTerminologyBackend::new(path.to_str().unwrap()).unwrap();
        helios_hts::server::create_app(&HtsConfig::default(), AppState::new(backend))
    };
    let names = scenarios::Names::new("http://t.example/old-db");

    let router = open();
    scenarios::import(&router, &scenarios::resources(&names)).await;
    let before = scenarios::answers(&router, &names).await;
    drop(router);

    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "DROP TABLE concept_map_groups;
             DROP INDEX IF EXISTS idx_concept_maps_unindexed;
             -- The older importer stored a row for each target with a code,
             -- and the R4 scopes only.
             DELETE FROM concept_map_elements WHERE target_code = '' OR source_code = '';
             ALTER TABLE concept_map_elements DROP COLUMN extra;
             ALTER TABLE concept_maps DROP COLUMN groups_indexed;
             UPDATE concept_maps SET source_uri = NULL, target_uri = NULL;
             INSERT INTO concept_maps (id, url, version, status, created_at)
             VALUES ('bare', 'http://t.example/old-db/cm/bare', '1', 'active', '2024-01-01');
             INSERT INTO concept_map_elements
                 (map_id, source_system, source_code, target_system, target_code, equivalence)
             VALUES ('bare', 'http://t.example/old-db/cs/bare', 'b1',
                     'http://t.example/old-db/cs/target', 't1', 'equivalent');",
        )
        .unwrap();
    }

    let router = open();
    let after = scenarios::answers(&router, &names).await;
    assert_eq!(before.len(), after.len());
    for (before, after) in before.iter().zip(&after) {
        assert_eq!(before, after);
    }

    let (status, body) = scenarios::translate(
        &router,
        &serde_json::json!({"resourceType": "Parameters", "parameter": [
            {"name": "system", "valueUri": "http://t.example/old-db/cs/bare"},
            {"name": "code", "valueCode": "b1"}
        ]}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body.to_string()
            .contains("http://t.example/old-db/cm/bare|1"),
        "{body}"
    );
    drop(router);

    let conn = rusqlite::Connection::open(&path).unwrap();
    let unindexed: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM concept_maps WHERE groups_indexed IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(unindexed, 0);
    let groups: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM concept_map_groups WHERE map_id = 'bare'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(groups, 1);
}
