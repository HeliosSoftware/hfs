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
/// A stored ValueSet with every code of `MANY`.
const MANY_VS: &str = "http://fan-out.example/vs/many";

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
                "resourceType": "ValueSet", "url": MANY_VS, "version": "1.0.0",
                "status": "active", "compose": {"include": [{"system": MANY}]}
            }},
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
                // references that differ. SQLite stores the expansion of an
                // inline compose, so it keeps the first of each code only.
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
                let expected: &[&str] = match stringify!($backend) {
                    "sqlite" => &["blue", "red"],
                    _ => &["blue", "blue", "red", "blue"],
                };
                assert_eq!(codes(&clauses), expected);
            }

            /// A repeated reference denies the same codes in every exclude that
            /// names it, alone or intersected with another one.
            #[tokio::test(flavor = "multi_thread")]
            async fn repeated_references_exclude_the_same_codes() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let sets = vec![
                    contained("a", colours(&["blue", "red"])),
                    contained("b", colours(&["green", "blue"])),
                ];
                let exclude = |clauses: Value| {
                    json!({"include": [{"system": COLOURS}], "exclude": clauses})
                };
                for (clauses, left) in [
                    (json!([{"valueSet": ["#a", "#b", "#a"]}]), vec!["red", "green", "white"]),
                    (
                        json!([{"valueSet": ["#a", "#b"]}, {"valueSet": ["#b", "#b"]}]),
                        vec!["red", "white"],
                    ),
                    (
                        json!([{"valueSet": ["#b"]}, {"valueSet": ["#a"]}, {"valueSet": ["#b"]}]),
                        vec!["white"],
                    ),
                ] {
                    let (status, body) = app
                        .post_fhir("/ValueSet/$expand", expand_body(sets.clone(), exclude(clauses)))
                        .await;
                    assert_eq!(status, StatusCode::OK, "{body}");
                    assert_eq!(codes(&body), left);
                }
            }

            /// A cycle below an exclude is an error that names the reference
            /// with the cycle, not the one reused beside it.
            #[tokio::test(flavor = "multi_thread")]
            async fn a_cyclic_exclude_beside_a_reused_reference_is_an_error() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let sets = vec![
                    contained("a", colours(&["blue"])),
                    contained("loop", json!({"include": [{"valueSet": ["#a", "#loop"]}]})),
                ];
                let (status, body) = app
                    .post_fhir(
                        "/ValueSet/$expand",
                        expand_body(
                            sets,
                            json!({
                                "include": [{"system": COLOURS}],
                                "exclude": [
                                    {"valueSet": ["#a"]},
                                    {"valueSet": ["#a", "#loop"]},
                                    {"valueSet": ["#loop"]}
                                ]
                            }),
                        ),
                    )
                    .await;
                assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
                assert_eq!(body["issue"][0]["code"], "processing", "{body}");
                let text = body["issue"][0]["details"]["text"].as_str().unwrap();
                assert!(
                    text.starts_with("Cyclic reference detected when excluding #loop via [#loop"),
                    "{text}"
                );
            }

            /// 64 uses, the most a clause may have, of each of three levels are
            /// 64^3 expansions, past the budget, unless a repeated reference is
            /// expanded once.
            #[tokio::test(flavor = "multi_thread")]
            async fn nested_repeated_references_are_expanded_once() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let repeat = |id: &str| json!({"include": [{"valueSet": vec![id; 64]}]});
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
                // Ten times all of `MANY`, so that few entries pass the limit.
                let ten = json!({"include": vec![json!({"system": MANY}); 10]});
                let clauses = 3_000_000 / (10 * MANY_CODES) + 1;
                let (status, body) = app
                    .post_fhir(
                        "/ValueSet/$expand",
                        expand_body(
                            vec![contained("ten", ten)],
                            json!({
                                "include": [{"system": COLOURS}],
                                "exclude": vec![json!({"valueSet": ["#ten"]}); clauses]
                            }),
                        ),
                    )
                    .await;
                assert!(body.to_string().contains("3000000 codes"), "{body}");
                assert_eq!(
                    body["issue"][0]["extension"][0]["valueString"], "VALUESET_TOO_COSTLY",
                    "{body}"
                );
                assert_too_costly((status, body));
            }

            /// The codes of a reference count once where they are gathered and
            /// once more for each further clause: 999 clauses gather
            /// 2,997,000 codes, and the 1000th passes the limit.
            #[tokio::test(flavor = "multi_thread")]
            async fn a_stored_value_set_just_under_the_budget_still_validates() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let stored = |url: &str, clauses: usize| {
                    json!({"resource": {
                        "resourceType": "ValueSet", "url": url, "version": "1.0.0",
                        "status": "active",
                        "compose": {
                            "include": [{"system": COLOURS}],
                            "exclude": vec![json!({"valueSet": [MANY_VS]}); clauses]
                        }
                    }})
                };
                let clauses = 3_000_000 / MANY_CODES;
                let (under, over) = ("urn:fan-out:under", "urn:fan-out:over");
                let sets = json!({"resourceType": "Bundle", "type": "collection", "entry": [
                    stored(under, clauses - 1), stored(over, clauses)
                ]});
                app.import_bundle_ok(&sets.to_string()).await;
                let request = |url: &str| {
                    json!({"resourceType": "Parameters", "parameter": [
                        {"name": "url", "valueUri": url},
                        {"name": "system", "valueUri": COLOURS},
                        {"name": "code", "valueCode": "red"}
                    ]})
                    .to_string()
                };

                let (status, body) = app
                    .post_fhir("/ValueSet/$validate-code", request(under))
                    .await;
                assert_eq!(status, StatusCode::OK, "{body}");
                assert_eq!(result_of(&json!({"resource": body})), Some(true), "{body}");
                assert_too_costly(
                    app.post_fhir("/ValueSet/$validate-code", request(over)).await,
                );
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn hierarchy_terms_past_the_limit_are_refused() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let filter = json!({"property": "concept", "op": "is-a", "value": "red"});
                let clause = |filters: usize| {
                    json!({"system": COLOURS, "filter": vec![filter.clone(); filters]})
                };
                let compose =
                    |extra: usize| json!({"include": [clause(1000)], "exclude": [clause(extra)]});

                let (status, body) = app
                    .post_fhir("/ValueSet/$expand", expand_body(vec![], compose(24)))
                    .await;
                assert_eq!(status, StatusCode::OK, "{body}");
                let (status, body) = app
                    .post_fhir("/ValueSet/$expand", expand_body(vec![], compose(25)))
                    .await;
                assert!(body.to_string().contains("hierarchy terms"), "{body}");
                assert_too_costly((status, body));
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

                let mut batch = vec![shared; 40];
                batch.resize(1040, json!({"name": "validation"}));
                let (status, body) = app
                    .post_fhir(
                        "/ValueSet/$batch-validate-code",
                        json!({"resourceType": "Parameters", "parameter": batch}).to_string(),
                    )
                    .await;
                assert!(body.to_string().contains("1000 codes to validate"), "{body}");
                assert_too_costly((status, body));
            }

            /// A CodeableConcept is refused for its codings times the shared
            /// parameters, and the same shared parameters pass with one coding.
            #[tokio::test(flavor = "multi_thread")]
            async fn a_codeable_concept_past_the_fan_out_limit_is_refused() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let body = |url: &str, codings: usize| {
                    let coding = json!({"system": COLOURS, "code": "white"});
                    let shared = json!({"name": "shared", "valueString": "x".repeat(8000)});
                    let mut parameter = vec![shared; 340];
                    parameter.push(json!({"name": "url", "valueUri": url}));
                    parameter.push(json!({
                        "name": "codeableConcept",
                        "valueCodeableConcept": {"coding": vec![coding; codings]}
                    }));
                    json!({"resourceType": "Parameters", "parameter": parameter}).to_string()
                };
                for (path, url) in [
                    ("/ValueSet/$validate-code", "http://fan-out.example/vs/white"),
                    ("/CodeSystem/$validate-code", COLOURS),
                ] {
                    let (status, answer) = app.post_fhir(path, body(url, 1)).await;
                    assert_eq!(status, StatusCode::OK, "{answer}");
                    let (status, answer) = app.post_fhir(path, body(url, 100)).await;
                    assert!(
                        answer.to_string().contains("100 codes to validate"),
                        "{path}: {answer}"
                    );
                    assert_too_costly((status, answer));
                }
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
