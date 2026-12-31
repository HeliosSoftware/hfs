//! The answer of `ConceptMap/$translate` (issue #4129) on SQLite: the parts
//! of a match in the FHIR version served, the reasons a named map gives no
//! translation, `unmapped`, reverse translation, CodeableConcepts, value
//! sets in place of codes, and a database written before the map groups
//! were stored. The PostgreSQL twins of these tests are in
//! `postgres_http_tests.rs`; the scenarios are in
//! `common/translate_scenarios.rs`. The limit on match content is tested here
//! on both backends.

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

#[tokio::test]
async fn groups_per_version_and_the_version_of_a_coding() {
    let app = TestApp::new();
    scenarios::groups_per_version_and_the_version_of_a_coding(app.router(), "http://t.example/l")
        .await;
}

#[tokio::test]
async fn a_scope_is_skipped_only_when_it_cannot_be_evaluated() {
    let app = TestApp::new();
    scenarios::a_scope_is_skipped_only_when_it_cannot_be_evaluated(
        app.router(),
        "http://t.example/m",
    )
    .await;
}

#[tokio::test]
async fn the_limits_are_those_of_the_request() {
    let app = TestApp::new();
    scenarios::the_limits_are_those_of_the_request(app.router(), "http://t.example/j").await;
}

/// What the scenario above costs: that a value set cannot be evaluated is
/// found out once a request, not once per target or per coding, and map
/// scopes that are not stored value sets are looked up a bounded number of
/// times however many maps have one.
#[tokio::test]
async fn a_value_set_that_cannot_be_evaluated_is_looked_up_once() {
    use helios_hts::translate_engine::{Reader, translate_with};
    use helios_hts::types::TranslateRequest;
    use helios_persistence::tenant::TenantContext;

    let backend = SqliteTerminologyBackend::in_memory().unwrap();
    let router =
        helios_hts::server::create_app(&HtsConfig::default(), AppState::new(backend.clone()));
    let names = scenarios::Names::new("http://t.example/k");
    scenarios::import(&router, &scenarios::limit_resources(&names)).await;
    let (source, many, nowhere) = scenarios::limit_names(&names);
    let ctx = TenantContext::system();

    // Twenty codings with three targets each, and a target scope that is
    // not a stored value set: one lookup, where there were sixty.
    let mut reader = Reader::new(&backend, &ctx);
    for i in 0..20 {
        let answer = translate_with(
            &mut reader,
            &TranslateRequest {
                url: Some(many.clone()),
                system: Some(source.clone()),
                code: format!("c{i}"),
                target: Some(nowhere.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(answer.result);
        assert_eq!(answer.matches.len(), 3);
    }
    assert_eq!(reader.value_set_lookups(), 1);

    // A source scope that is not stored: one more lookup for twenty codes.
    let mut reader = Reader::new(&backend, &ctx);
    for i in 0..20 {
        translate_with(
            &mut reader,
            &TranslateRequest {
                url: Some(many.clone()),
                system: Some(source.clone()),
                code: format!("c{i}"),
                source: Some(format!("{nowhere}-too")),
                target: Some(nowhere.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    assert_eq!(reader.value_set_lookups(), 2);

    // No map named, a code that fourteen maps with a scope translate, twelve
    // of the scopes not stored: the two stored scopes are evaluated, and
    // the others, whose lookup could only fail, are not looked up. The same
    // concept again costs nothing, and neither does a code the scoped maps
    // have nothing for.
    let mut reader = Reader::new(&backend, &ctx);
    let common = TranslateRequest {
        system: Some(source.clone()),
        code: "common".into(),
        ..Default::default()
    };
    let answer = translate_with(&mut reader, &common).await.unwrap();
    assert_eq!(answer.matches.len(), scenarios::UNSTORED_SCOPES + 1);
    assert_eq!(reader.value_set_lookups(), 2);
    let again = translate_with(&mut reader, &common).await.unwrap();
    assert_eq!(again, answer);
    let c0 = TranslateRequest {
        code: "c0".into(),
        ..common
    };
    translate_with(&mut reader, &c0).await.unwrap();
    assert_eq!(reader.value_set_lookups(), 2);
}

/// A target value set gives a match per code, each with the element's
/// `dependsOn`: a large attribute is refused once the matches of the request
/// hold too much of it, also when it is the codings together that do.
#[tokio::test]
async fn a_large_attribute_is_not_repeated_without_limit() {
    use serde_json::{Value, json};

    let app = TestApp::new();
    let ns = "http://t.example/n";
    let (source, target) = (format!("{ns}/cs/source"), format!("{ns}/cs/target"));
    let codes: Vec<Value> = (0..20).map(|i| json!({"code": format!("k{i}")})).collect();
    // Twenty matches of each: 2 MB, 6 MB, 6 MB and 20 MB.
    let element = |code: &str, size: usize| {
        json!({"code": code, "target": [{
            "valueSet": format!("{ns}/vs/all"),
            "relationship": "equivalent",
            "dependsOn": [{"attribute": "a", "valueString": "x".repeat(size)}]
        }]})
    };
    scenarios::import(
        app.router(),
        &[
            json!({"resourceType": "CodeSystem", "url": target, "version": "1", "status": "active",
                   "content": "complete", "concept": codes}),
            json!({"resourceType": "ValueSet", "url": format!("{ns}/vs/all"), "version": "1",
                   "status": "active", "compose": {"include": [{"system": target}]}}),
            json!({"resourceType": "ConceptMap", "url": format!("{ns}/cm"), "version": "1",
            "status": "active", "group": [{"source": source, "target": target, "element": [
                element("small", 100_000),
                element("medium", 300_000),
                element("medium-too", 300_000),
                element("large", 1_000_000),
            ]}]}),
        ],
    )
    .await;
    for (asked, expected) in [
        (&["small"][..], 200),
        (&["medium"][..], 200),
        (&["large"][..], 422),
        (&["medium", "medium-too"][..], 422),
    ] {
        let coding: Vec<Value> = asked
            .iter()
            .map(|code| json!({"system": source, "code": code}))
            .collect();
        let (status, body) = scenarios::translate(
            app.router(),
            &json!({"resourceType": "Parameters", "parameter": [
                {"name": "codeableConcept", "valueCodeableConcept": {"coding": coding}}
            ]}),
        )
        .await;
        assert_eq!(status, expected, "{asked:?}");
        if expected == 200 {
            let matches = body["parameter"].as_array().unwrap().iter();
            assert_eq!(matches.filter(|p| p["name"] == "match").count(), 20);
        } else {
            assert_eq!(body["issue"][0]["code"], "too-costly", "{body}");
        }
    }
}

/// Codes in the target value set of [`the_content_limit_ignores_the_cache`]:
/// a power of two, so that the matches of two codings can hold 8 MiB exactly.
const TARGETS: usize = 16;

/// The codings of a request are held to 8 MiB of match content together,
/// whether their answers are worked out or come from a cache.
async fn the_content_limit_ignores_the_cache(router: &axum::Router, ns: &str) {
    use serde_json::{Value, json};

    const LIMIT: usize = 8 * 1024 * 1024;
    let (source, target) = (format!("{ns}/cs/source"), format!("{ns}/cs/target"));
    let (map, one) = (format!("{ns}/cm"), format!("{ns}/vs/one"));
    let codes: Vec<Value> = (0..TARGETS)
        .map(|i| json!({"code": format!("k{i:02}")}))
        .collect();
    // An element whose matches hold `bytes` of content each: the comment
    // fills up what the rest of the match does not take.
    let element = |code: &str, bytes: usize| {
        let rest = "equivalent".len()
            + target.len()
            + "k00".len()
            + map.len()
            + "1".len()
            + source.len()
            + code.len();
        json!({"code": code, "target": [{
            "valueSet": format!("{ns}/vs/all"),
            "relationship": "equivalent",
            "comment": "x".repeat(bytes - rest)
        }]})
    };
    let half = LIMIT / TARGETS / 2;
    scenarios::import(
        router,
        &[
            json!({"resourceType": "CodeSystem", "url": target, "version": "1", "status": "active",
                   "content": "complete", "concept": codes}),
            json!({"resourceType": "ValueSet", "url": format!("{ns}/vs/all"), "version": "1",
                   "status": "active", "compose": {"include": [{"system": target}]}}),
            json!({"resourceType": "ValueSet", "url": one, "version": "1", "status": "active",
                   "compose": {"include": [{"system": target, "concept": [{"code": "k00"}]}]}}),
            json!({"resourceType": "ConceptMap", "url": map, "version": "1",
            "status": "active", "group": [{"source": source, "target": target, "element": [
                element("large", half * 3 / 2),
                element("large-too", half * 3 / 2),
                element("half", half),
                element("half-too", half),
                element("half-and-one", half + 1),
            ]}]}),
        ],
    )
    .await;

    let ask = async |codes: &[&str], scope: Option<&str>| {
        let coding: Vec<Value> = codes
            .iter()
            .map(|code| json!({"system": source, "code": code}))
            .collect();
        let mut parameter =
            vec![json!({"name": "codeableConcept", "valueCodeableConcept": {"coding": coding}})];
        if let Some(scope) = scope {
            parameter.push(json!({"name": "targetScope", "valueUri": scope}));
        }
        scenarios::translate(
            router,
            &json!({"resourceType": "Parameters", "parameter": parameter}),
        )
        .await
    };
    let matches = |body: &Value| {
        let parameters = body["parameter"].as_array().into_iter().flatten();
        parameters.filter(|p| p["name"] == "match").count()
    };

    // Two codings, the target scope, and the matches of both together, or
    // `None` when they are too much.
    for (first, second, scope, expected) in [
        ("large", "large-too", None, None),
        ("half", "half-too", None, Some(2 * TARGETS)),
        ("half", "half-and-one", None, None),
        // The second is read as the first of its codes, so it has the matches
        // of the first coding: they are returned once and count twice.
        ("large", "large, other", None, None),
        // What the target scope leaves out does not count.
        ("large", "large-too", Some(one.as_str()), Some(2)),
    ] {
        // Each coding alone puts its answer in the cache; the request for
        // both does not.
        let mut answers = vec![ask(&[first, second], scope).await];
        for alone in [first, second] {
            let (status, body) = ask(&[alone], scope).await;
            assert_eq!(status, 200, "{alone} alone");
            assert_eq!(matches(&body), if scope.is_some() { 1 } else { TARGETS });
            answers.push(ask(&[first, second], scope).await);
        }
        for (cached, (status, body)) in answers.iter().enumerate() {
            let case = format!("{first} + {second}, {scope:?}, {cached} answered before");
            match expected {
                Some(count) => {
                    assert_eq!(*status, 200, "{case}");
                    assert_eq!(matches(body), count, "{case}");
                }
                None => {
                    assert_eq!(*status, 422, "{case}");
                    assert_eq!(body["issue"][0]["code"], "too-costly", "{case}");
                }
            }
            assert!(*body == answers[0].1, "{case}: not the first answer");
        }
    }
}

#[tokio::test]
async fn the_content_limit_is_the_same_for_repeated_codings() {
    let app = TestApp::new();
    the_content_limit_ignores_the_cache(app.router(), "http://t.example/o").await;
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn postgres_the_content_limit_is_the_same_for_cached_codings() {
    let app = common::TestAppPg::new_isolated().await;
    the_content_limit_ignores_the_cache(app.router(), "http://pg-translate.example/o").await;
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
    drop(conn);

    // A table keyed by the two systems alone, as a build before #4262 made
    // it, held one row for groups that differ in version: it is replaced
    // and every map indexed again.
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "DROP TABLE concept_map_groups;
             CREATE TABLE concept_map_groups (
                 map_id TEXT NOT NULL, source_system TEXT NOT NULL, target_system TEXT NOT NULL,
                 source_version TEXT, target_version TEXT, unmapped TEXT,
                 PRIMARY KEY (map_id, source_system, target_system));",
        )
        .unwrap();
    }
    let router = open();
    let again = scenarios::answers(&router, &names).await;
    for (before, again) in before.iter().zip(&again) {
        assert_eq!(before, again);
    }
}
