//! Small requests that ask for work far beyond their own size: repeated and
//! nested `valueSet[]` references, repeated clauses, and many codes sharing
//! many parameters. Repetition is answered once, with the same result as
//! before; what cannot be shared is refused with 422 `too-costly`.
//!
//! The PostgreSQL half needs Docker:
//!   `cargo test -p helios-hts --features postgres --test request_fan_out`

mod common;

use axum::http::StatusCode;
use serde_json::{Value, json};

const COLOURS: &str = "http://fan-out.example/cs/colours";
const MANY: &str = "http://fan-out.example/cs/many";
/// Codes in the `MANY` CodeSystem.
const MANY_CODES: usize = 3000;

fn bundle() -> String {
    let concepts = |codes: Vec<String>| -> Vec<Value> {
        codes
            .into_iter()
            .map(|c| json!({"code": c, "display": format!("Display {c}")}))
            .collect()
    };
    let code_system = |url: &str, concept: Vec<Value>| {
        json!({"resource": {
            "resourceType": "CodeSystem", "url": url, "version": "1.0.0",
            "status": "active", "content": "complete", "concept": concept
        }})
    };
    let colours = ["red", "green", "blue", "white"].map(String::from).to_vec();
    json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": [
            code_system(COLOURS, concepts(colours)),
            code_system(MANY, concepts((0..MANY_CODES).map(|n| format!("c{n}")).collect())),
            {"resource": {
                "resourceType": "ValueSet", "url": "http://fan-out.example/vs/white",
                "version": "1.0.0", "status": "active",
                "compose": {"include": [{"system": COLOURS, "concept": [{"code": "white"}]}]}
            }}
        ]
    })
    .to_string()
}

fn contained(id: &str, compose: Value) -> Value {
    json!({"resourceType": "ValueSet", "id": id, "status": "active", "compose": compose})
}

fn colours(codes: &[&str]) -> Value {
    let concept: Vec<Value> = codes.iter().map(|c| json!({"code": c})).collect();
    json!({"include": [{"system": COLOURS, "concept": concept}]})
}

fn expand_body(contained: Vec<Value>, compose: Value) -> String {
    json!({"resourceType": "Parameters", "parameter": [{
        "name": "valueSet",
        "resource": {
            "resourceType": "ValueSet", "status": "active",
            "contained": contained, "compose": compose
        }
    }]})
    .to_string()
}

fn codes(body: &Value) -> Vec<&str> {
    body["expansion"]["contains"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["code"].as_str())
        .collect()
}

fn assert_too_costly((status, body): (StatusCode, Value)) {
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["issue"][0]["code"], "too-costly", "{body}");
}

/// `validation` entries of a batch, and the `code` and `result` of each answer.
fn validation(parameter: Value) -> Value {
    json!({"name": "validation", "resource": {
        "resourceType": "Parameters", "parameter": parameter
    }})
}

fn result_of(answer: &Value) -> Option<bool> {
    answer["resource"]["parameter"]
        .as_array()?
        .iter()
        .find(|p| p["name"] == "result")?["valueBoolean"]
        .as_bool()
}

macro_rules! scenarios {
    ($backend:ident, $app:expr) => {
        mod $backend {
            use super::*;

            #[tokio::test(flavor = "multi_thread")]
            async fn repeated_references_keep_order_and_duplicates() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let sets = || {
                    vec![
                        contained("a", colours(&["blue", "red", "green"])),
                        contained("b", colours(&["green", "blue"])),
                    ]
                };

                // One clause: the intersection, in the order of the first.
                let once = json!({"include": [{"valueSet": ["#a", "#b"]}]});
                let again = json!({"include": [{"valueSet": ["#a", "#b", "#a", "#b"]}]});
                let (status, first) = app
                    .post_fhir("/ValueSet/$expand", expand_body(sets(), once))
                    .await;
                assert_eq!(status, StatusCode::OK, "{first}");
                let (_, second) = app
                    .post_fhir("/ValueSet/$expand", expand_body(sets(), again))
                    .await;
                assert_eq!(codes(&first), ["blue", "green"]);
                assert_eq!(codes(&second), ["blue", "green"]);

                // Several clauses: each adds its codes, as it does for
                // references that differ.
                let (_, clauses) = app
                    .post_fhir(
                        "/ValueSet/$expand",
                        expand_body(
                            sets(),
                            json!({
                                "include": [
                                    {"valueSet": ["#b"]},
                                    {"valueSet": ["#a"]},
                                    {"valueSet": ["#b"]}
                                ],
                                "exclude": [
                                    {"valueSet": ["#b", "#a", "#b"], "system": COLOURS,
                                     "concept": [{"code": "green"}]},
                                    {"valueSet": ["#b"], "system": COLOURS,
                                     "concept": [{"code": "green"}]}
                                ]
                            }),
                        ),
                    )
                    .await;
                assert_eq!(codes(&clauses), ["blue", "blue", "red", "blue"]);
            }

            /// 400 uses of each of four levels are 400^4 expansions unless a
            /// repeated reference is expanded once.
            #[tokio::test(flavor = "multi_thread")]
            async fn nested_repeated_references_are_expanded_once() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let repeat = |id: &str| json!({"include": [{"valueSet": vec![id; 400]}]});
                let sets = vec![
                    contained("one", repeat("#two")),
                    contained("two", repeat("#three")),
                    contained("three", colours(&["red"])),
                ];
                let (status, body) = app
                    .post_fhir("/ValueSet/$expand", expand_body(sets, repeat("#one")))
                    .await;
                assert_eq!(status, StatusCode::OK, "{body}");
                assert_eq!(codes(&body), ["red"]);
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn a_compose_that_gathers_too_many_codes_is_refused() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let clauses = 3_000_000 / MANY_CODES + 1;
                assert_too_costly(
                    app.post_fhir(
                        "/ValueSet/$expand",
                        expand_body(
                            vec![],
                            json!({
                                "include": [{"system": COLOURS}],
                                "exclude": vec![json!({"system": MANY}); clauses]
                            }),
                        ),
                    )
                    .await,
                );
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn batch_entries_share_the_principal_unless_they_name_a_value_set() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let coding = |code: &str| {
                    json!({"name": "coding", "valueCoding": {"system": COLOURS, "code": code}})
                };
                let own = json!({"name": "valueSet", "resource": {
                    "resourceType": "ValueSet", "status": "active", "compose": colours(&["blue"])
                }});
                let stored = json!({
                    "name": "url", "valueUri": "http://fan-out.example/vs/white"
                });
                let body = json!({"resourceType": "Parameters", "parameter": [
                    {"name": "tx-resource", "resource": {
                        "resourceType": "ValueSet", "url": "urn:principal", "status": "active",
                        "compose": colours(&["red", "green"])
                    }},
                    {"name": "url", "valueUri": "urn:principal"},
                    validation(json!([coding("red")])),
                    validation(json!([coding("blue")])),
                    validation(json!([coding("blue"), own])),
                    validation(json!([coding("red"), stored])),
                    validation(json!([coding("white"), stored])),
                    validation(json!([{"name": "code", "valueCode": "green"}])),
                    validation(json!([]))
                ]});
                let (status, answer) = app
                    .post_fhir("/ValueSet/$batch-validate-code", body.to_string())
                    .await;
                assert_eq!(status, StatusCode::OK, "{answer}");
                let results: Vec<Option<bool>> = answer["parameter"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(result_of)
                    .collect();
                assert_eq!(
                    results,
                    [
                        Some(true),
                        Some(false),
                        Some(true),
                        Some(false),
                        Some(true),
                        Some(true),
                        None
                    ],
                    "{answer}"
                );
                assert_eq!(
                    answer["parameter"][6]["resource"]["resourceType"],
                    "OperationOutcome"
                );
            }

            /// The same failure of the principal ValueSet reaches every entry.
            #[tokio::test(flavor = "multi_thread")]
            async fn every_batch_entry_reports_a_principal_that_cannot_be_expanded() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let entry = validation(json!([
                    {"name": "coding", "valueCoding": {"system": COLOURS, "code": "red"}}
                ]));
                let body = json!({"resourceType": "Parameters", "parameter": [
                    {"name": "tx-resource", "resource": {
                        "resourceType": "ValueSet", "url": "urn:principal", "status": "active",
                        "compose": {"include": [{"system": COLOURS, "version": "9.9"}]}
                    }},
                    entry, entry
                ]});
                let (status, answer) = app
                    .post_fhir("/ValueSet/$batch-validate-code", body.to_string())
                    .await;
                assert_eq!(status, StatusCode::OK, "{answer}");
                let entries = answer["parameter"].as_array().unwrap();
                assert_eq!(entries.len(), 2);
                assert_eq!(entries[0]["resource"]["resourceType"], "OperationOutcome");
                assert_eq!(entries[0], entries[1]);
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn many_codes_with_many_shared_parameters_are_refused() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let shared = json!({"name": "date", "valueDateTime": "2".repeat(8000)});

                let mut batch = vec![shared.clone()];
                batch.resize(40_000, json!({"name": "validation"}));
                assert_too_costly(
                    app.post_fhir(
                        "/ValueSet/$batch-validate-code",
                        json!({"resourceType": "Parameters", "parameter": batch}).to_string(),
                    )
                    .await,
                );

                let coding = json!({"system": COLOURS, "code": "x"});
                let concept = json!({"coding": vec![coding; 40_000]});
                let body = json!({"resourceType": "Parameters", "parameter": [
                    {"name": "url", "valueUri": "http://fan-out.example/vs/white"},
                    {"name": "codeableConcept", "valueCodeableConcept": concept},
                    shared
                ]})
                .to_string();
                assert_too_costly(
                    app.post_fhir("/ValueSet/$validate-code", body.clone()).await,
                );
                assert_too_costly(app.post_fhir("/CodeSystem/$validate-code", body).await);
            }
        }
    };
}

#[cfg(feature = "sqlite")]
scenarios!(sqlite, common::TestApp::new());

#[cfg(feature = "postgres")]
scenarios!(postgres, common::TestAppPg::new_isolated().await);

/// Each use of a reference that is not found gives its own warning, also when
/// the reference is looked up only once.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_repeated_missing_reference_warns_for_every_use() {
    let app = common::TestApp::new();
    app.import_bundle_ok(&bundle()).await;
    let missing = "http://fan-out.example/vs/missing";
    let (status, body) = app
        .post_fhir(
            "/ValueSet/$expand",
            expand_body(
                vec![],
                json!({"include": [
                    {"system": COLOURS, "concept": [{"code": "red"}]},
                    {"valueSet": [missing, missing]},
                    {"valueSet": [missing]}
                ]}),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(codes(&body), ["red"]);
    let warnings = body["expansion"]["parameter"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["name"] == "warning")
        .count();
    assert_eq!(warnings, 3, "{body}");
}

/// A URL with a multi-byte character across byte 80 is shortened for the log,
/// not cut in the middle of the character.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_long_non_ascii_url_is_answered_not_panicked_on() {
    let app = common::TestApp::new();
    let url = format!("http://x/{}€€", "a".repeat(70));
    let (status, body) = app
        .post_fhir(
            "/ValueSet/$expand",
            json!({"resourceType": "Parameters", "parameter": [
                {"name": "url", "valueUri": url}
            ]})
            .to_string(),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}
