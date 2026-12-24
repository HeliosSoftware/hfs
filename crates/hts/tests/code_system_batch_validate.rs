//! `POST /CodeSystem/$batch-validate-code`: every `validation` entry is
//! answered as `CodeSystem/$validate-code` answers its parameters together
//! with the ones the batch gives once, in the order of the request.
//!
//! The PostgreSQL half needs Docker:
//!   `cargo test -p helios-hts --features postgres --test code_system_batch_validate`

mod common;

use axum::http::StatusCode;
use serde_json::{Value, json};

/// A code system with a version, and a retired concept.
const VERSIONED: &str = "http://cs-batch.example/cs/versioned";
/// A code system with no version, and a retired concept.
const PLAIN: &str = "http://cs-batch.example/cs/plain";
const UNKNOWN: &str = "http://cs-batch.example/cs/unknown";

fn bundle() -> String {
    let code_system = |url: &str, version: Option<&str>| {
        let mut resource = json!({
            "resourceType": "CodeSystem", "url": url,
            "status": "active", "content": "complete",
            "property": [{"code": "status", "type": "code",
                "uri": "http://hl7.org/fhir/concept-properties#status"}],
            "concept": [
                {"code": "one", "display": "One"},
                {"code": "two", "display": "Two",
                 "property": [{"code": "status", "valueCode": "retired"}]}
            ]
        });
        if let Some(version) = version {
            resource["version"] = json!(version);
        }
        json!({"resource": resource})
    };
    json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": [code_system(VERSIONED, Some("1.0.0")), code_system(PLAIN, None)]
    })
    .to_string()
}

fn parameters(parameter: Vec<Value>) -> String {
    json!({"resourceType": "Parameters", "parameter": parameter}).to_string()
}

fn validation(parameter: &[Value]) -> Value {
    json!({"name": "validation", "resource": {
        "resourceType": "Parameters", "parameter": parameter
    }})
}

fn code(code: &str) -> Value {
    json!({"name": "code", "valueCode": code})
}

fn coding(system: &str, code: &str) -> Value {
    json!({"name": "coding", "valueCoding": {"system": system, "code": code}})
}

fn named<'a>(answer: &'a Value, name: &str) -> Option<&'a Value> {
    answer["parameter"]
        .as_array()?
        .iter()
        .find(|p| p["name"] == name)
}

fn issues(answer: &Value) -> &[Value] {
    named(answer, "issues")
        .and_then(|p| p["resource"]["issue"].as_array())
        .map_or(&[], Vec::as_slice)
}

fn message_id(issue: &Value) -> &Value {
    &issue["extension"][0]["valueString"]
}

macro_rules! scenarios {
    ($backend:ident, $app:expr) => {
        mod $backend {
            use super::*;

            /// The batch answers each entry as the single operation answers
            /// the entry's parameters followed by the shared ones.
            #[tokio::test(flavor = "multi_thread")]
            async fn each_entry_is_answered_as_validate_code_answers_it() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let url = json!({"name": "url", "valueUri": VERSIONED});
                let lenient = json!({"name": "lenient-display-validation", "valueBoolean": true});
                let strict = json!({"name": "lenient-display-validation", "valueBoolean": false});
                let wrong = json!({"name": "display", "valueString": "Wrong"});
                let entries: Vec<Vec<Value>> = vec![
                    vec![code("one")],
                    vec![code("two")],
                    vec![code("nope")],
                    vec![code("one"), wrong.clone()],
                    vec![code("one"), wrong.clone(), strict.clone()],
                    vec![coding(PLAIN, "two")],
                    vec![coding(PLAIN, "nope")],
                    vec![coding(UNKNOWN, "one")],
                    vec![code("one"), json!({"name": "url", "valueUri": PLAIN})],
                    vec![json!({"name": "codingX", "valueCoding": {
                        "system": VERSIONED, "code": "one"
                    }})],
                    vec![],
                    // The shared `version` is the shared code system's: it
                    // does not reach a coding on another one.
                    vec![coding(PLAIN, "one")],
                    vec![json!({"name": "codeableConcept", "valueCodeableConcept": {
                        "coding": [{"system": PLAIN, "code": "one"}]
                    }})],
                    vec![json!({"name": "codeableConcept", "valueCodeableConcept": {
                        "coding": [
                            {"system": VERSIONED, "code": "one"},
                            {"system": PLAIN, "code": "one"}
                        ]
                    }})],
                    vec![coding(VERSIONED, "one")],
                ];
                let version = json!({"name": "version", "valueString": "1.0.0"});
                let mut batch = vec![url.clone(), version.clone(), lenient.clone()];
                batch.extend(entries.iter().map(|e| validation(e)));
                let (status, answer) = app
                    .post_fhir("/CodeSystem/$batch-validate-code", parameters(batch))
                    .await;
                assert_eq!(status, StatusCode::OK, "{answer}");
                let answers = answer["parameter"].as_array().unwrap();
                assert_eq!(answers.len(), entries.len(), "{answer}");

                let results: Vec<Option<bool>> = answers
                    .iter()
                    .map(|a| named(&a["resource"], "result")?["valueBoolean"].as_bool())
                    .collect();
                assert_eq!(
                    results,
                    [
                        Some(true),
                        Some(true),
                        Some(false),
                        Some(true),
                        Some(false),
                        Some(true),
                        Some(false),
                        Some(false),
                        Some(true),
                        None,
                        None,
                        Some(true),
                        Some(true),
                        Some(true),
                        Some(true)
                    ],
                    "{answer}"
                );

                for (entry, batched) in entries.iter().zip(answers) {
                    assert_eq!(batched["name"], "validation");
                    // An entry that names its code system, with `url` or
                    // with a coding on another one, gets neither the shared
                    // `url` nor the shared `version`.
                    let own = entry.iter().any(|p| p["name"] == "url")
                        || entry.iter().any(|p| p.to_string().contains(PLAIN))
                        || entry.iter().any(|p| p.to_string().contains(UNKNOWN));
                    let mut single = entry.clone();
                    if !own {
                        single.push(url.clone());
                        single.push(version.clone());
                    }
                    single.push(lenient.clone());
                    let (status, alone) = app
                        .post_fhir("/CodeSystem/$validate-code", parameters(single))
                        .await;
                    assert_eq!(&alone, &batched["resource"], "{entry:?}");
                    let failed = alone["resourceType"] == "OperationOutcome";
                    assert_eq!(status.is_client_error(), failed, "{alone}");
                }

                // The entries with nothing to validate.
                for refused in &answers[9..11] {
                    let issue = &refused["resource"]["issue"][0];
                    assert_eq!(issue["code"], "invalid", "{answer}");
                    assert_eq!(issue["details"]["coding"][0]["code"], "invalid-data");
                    assert_eq!(
                        issue["details"]["text"],
                        "Unable to find code to validate \
                         (looked for coding | codeableConcept | code in parameters)"
                    );
                }

                // The coding on the shared code system is validated at the
                // shared version.
                assert_eq!(
                    named(&answers[14]["resource"], "version").unwrap()["valueString"],
                    "1.0.0",
                    "{answer}"
                );
            }

            /// An inactive concept is valid, and reported as inactive on the
            /// element that was validated.
            #[tokio::test(flavor = "multi_thread")]
            async fn an_inactive_concept_is_reported() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                for (parameter, element) in [
                    (
                        vec![json!({"name": "url", "valueUri": VERSIONED}), code("two")],
                        "code",
                    ),
                    (vec![coding(PLAIN, "two")], "Coding"),
                ] {
                    let (status, answer) = app
                        .post_fhir("/CodeSystem/$validate-code", parameters(parameter))
                        .await;
                    assert_eq!(status, StatusCode::OK, "{answer}");
                    assert_eq!(named(&answer, "result").unwrap()["valueBoolean"], true);
                    assert_eq!(named(&answer, "inactive").unwrap()["valueBoolean"], true);
                    assert_eq!(named(&answer, "status").unwrap()["valueCode"], "retired");
                    let issues = issues(&answer);
                    assert_eq!(issues.len(), 1, "{answer}");
                    assert_eq!(message_id(&issues[0]), "INACTIVE_CONCEPT_FOUND");
                    assert_eq!(issues[0]["severity"], "warning");
                    assert_eq!(issues[0]["expression"], json!([element]), "{answer}");
                    let text = issues[0]["details"]["text"].as_str().unwrap();
                    assert!(text.contains("'two'") && text.contains("retired"), "{text}");
                    assert_eq!(named(&answer, "message").unwrap()["valueString"], text);
                }

                // An active concept, and a code the code system does not have.
                for c in ["one", "nope"] {
                    let (_, answer) = app
                        .post_fhir(
                            "/CodeSystem/$validate-code",
                            parameters(vec![coding(PLAIN, c)]),
                        )
                        .await;
                    assert!(named(&answer, "inactive").is_none(), "{answer}");
                    assert!(
                        issues(&answer)
                            .iter()
                            .all(|i| message_id(i) != "INACTIVE_CONCEPT_FOUND"),
                        "{answer}"
                    );
                }
            }

            /// The message id of an unknown code says whether the text names
            /// a version of the code system.
            #[tokio::test(flavor = "multi_thread")]
            async fn an_unknown_code_names_the_version_only_when_there_is_one() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                for (system, id) in [
                    (VERSIONED, "Unknown_Code_in_Version"),
                    (PLAIN, "Unknown_Code_in"),
                ] {
                    let (_, answer) = app
                        .post_fhir(
                            "/CodeSystem/$validate-code",
                            parameters(vec![coding(system, "nope")]),
                        )
                        .await;
                    let issues = issues(&answer);
                    assert_eq!(issues.len(), 1, "{answer}");
                    assert_eq!(message_id(&issues[0]), id, "{answer}");
                    let text = issues[0]["details"]["text"].as_str().unwrap();
                    assert_eq!(text.contains("version '1.0.0'"), system == VERSIONED);
                }
            }

            /// A code system the server does not know is one issue, on the
            /// element that names it, and `x-caused-by-unknown-system`.
            #[tokio::test(flavor = "multi_thread")]
            async fn an_unknown_code_system_is_reported_once() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                for (parameter, element) in [
                    (
                        vec![json!({"name": "url", "valueUri": UNKNOWN}), code("one")],
                        "system",
                    ),
                    (vec![coding(UNKNOWN, "one")], "Coding.system"),
                ] {
                    let (status, answer) = app
                        .post_fhir("/CodeSystem/$validate-code", parameters(parameter))
                        .await;
                    assert_eq!(status, StatusCode::OK, "{answer}");
                    assert_eq!(named(&answer, "result").unwrap()["valueBoolean"], false);
                    let issues = issues(&answer);
                    assert_eq!(issues.len(), 1, "{answer}");
                    assert_eq!(message_id(&issues[0]), "UNKNOWN_CODESYSTEM");
                    assert_eq!(issues[0]["code"], "not-found");
                    assert_eq!(issues[0]["expression"], json!([element]), "{answer}");
                    let text = issues[0]["details"]["text"].as_str().unwrap();
                    assert!(text.contains(UNKNOWN), "{text}");
                    assert_eq!(named(&answer, "message").unwrap()["valueString"], text);
                    assert_eq!(
                        named(&answer, "x-caused-by-unknown-system").unwrap()["valueCanonical"],
                        UNKNOWN
                    );
                    assert!(named(&answer, "x-unknown-system").is_none(), "{answer}");
                }

                // A version the server does not have of a code system it has
                // is not an unknown code system.
                let (_, answer) = app
                    .post_fhir(
                        "/CodeSystem/$validate-code",
                        parameters(vec![
                            json!({"name": "url", "valueUri": VERSIONED}),
                            json!({"name": "version", "valueString": "9.9.9"}),
                            code("one"),
                        ]),
                    )
                    .await;
                assert_eq!(named(&answer, "result").unwrap()["valueBoolean"], false);
                assert!(named(&answer, "x-unknown-system").is_none(), "{answer}");
                let caused_by = named(&answer, "x-caused-by-unknown-system");
                assert!(
                    caused_by.is_none_or(|p| p["valueCanonical"] != VERSIONED),
                    "{answer}"
                );
            }
        }
    };
}

#[cfg(feature = "sqlite")]
scenarios!(sqlite, common::TestApp::new());

#[cfg(feature = "postgres")]
scenarios!(postgres, common::TestAppPg::new_isolated().await);
