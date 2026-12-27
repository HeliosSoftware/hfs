//! `$validate-code` rules of the HL7 terminology ecosystem IG that the
//! `validation` and `version` groups of its test suite check (#4128):
//!
//! - every code system of a CodeableConcept that the server does not know is
//!   reported, whether or not another coding is valid;
//! - content that cannot be validated (a Coding with no code, a
//!   CodeableConcept with no coding) is an outcome, `result=false`, while a
//!   `code` that names no system is a request error;
//! - `check-system-version` checks the version and never chooses it, and two
//!   different versions for one code system in `system-version` or
//!   `force-system-version` are refused;
//! - the clauses of a compose are a union: a clause that pins a code system
//!   version nobody has loaded does not hide what another clause selects.
//!
//! Every scenario runs on SQLite and on PostgreSQL. The PostgreSQL half needs
//! Docker:
//!   `cargo test -p helios-hts --features postgres --test validate_code_rules`

mod common;

use axum::http::StatusCode;
use serde_json::{Value, json};

const COLOURS: &str = "http://rules.example/cs/colours";
/// A code system with two versions: `code3` is only in 1.2.0.
const VER: &str = "http://rules.example/cs/ver";
/// A code system that says a code of it needs a version (`versionNeeded`).
const NEEDS: &str = "http://rules.example/cs/needs-version";
const UNKNOWN_A: &str = "http://rules.example/cs/unknown-a";
const UNKNOWN_B: &str = "http://rules.example/cs/unknown-b";

const VS_COLOURS: &str = "http://rules.example/vs/colours";
const VS_VER_ANY: &str = "http://rules.example/vs/ver-any";
const VS_VER_10: &str = "http://rules.example/vs/ver-10";
const VS_VER_1X: &str = "http://rules.example/vs/ver-1x";
const VS_VER_BAD: &str = "http://rules.example/vs/ver-bad";
const VS_UNKNOWN_FIRST: &str = "http://rules.example/vs/unknown-first";
const VS_UNKNOWN_LAST: &str = "http://rules.example/vs/unknown-last";
const VS_GROUP_UNKNOWN: &str = "http://rules.example/vs/group-unknown";
const VS_IMPORT_10: &str = "http://rules.example/vs/import-10";
const VS_MIXED_EXCLUDE: &str = "http://rules.example/vs/mixed-exclude";
const VS_NEEDS: &str = "http://rules.example/vs/needs-version";
/// The id of a value set over [`COLOURS`], for the instance route.
const VS_BY_ID: &str = "rules-by-id";
/// `MAX_CODEABLE_CONCEPT_CODINGS`.
const MOST_CODINGS: usize = 100;
/// `MAX_REQUEST_CODEABLE_CONCEPT_CODINGS`.
const MOST_IN_REQUEST: usize = 5_000;

fn bundle() -> String {
    let ver = |version: &str, label: &str, codes: &[&str]| {
        let concept: Vec<Value> = codes
            .iter()
            .enumerate()
            .map(|(n, code)| json!({"code": code, "display": format!("Display {} ({label})", n + 1)}))
            .collect();
        json!({"resource": {
            "resourceType": "CodeSystem", "url": VER, "version": version,
            "status": "active", "content": "complete", "concept": concept
        }})
    };
    let value_set = |url: &str, compose: Value| {
        json!({"resource": {
            "resourceType": "ValueSet", "url": url, "version": "5.0.0",
            "status": "active", "compose": compose
        }})
    };
    json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": [
            {"resource": {
                "resourceType": "CodeSystem", "url": COLOURS, "version": "1.0.0",
                "status": "active", "content": "complete",
                "concept": [{"code": "red", "display": "Red"}, {"code": "green", "display": "Green"}]
            }},
            ver("1.0.0", "1.0", &["code1", "code2"]),
            ver("1.2.0", "1.2", &["code1", "code2", "code3"]),
            {"resource": {
                "resourceType": "CodeSystem", "url": NEEDS, "version": "1.0.0",
                "status": "active", "content": "complete", "versionNeeded": true,
                "concept": [{"code": "a", "display": "A"}]
            }},
            value_set(VS_COLOURS, json!({"include": [{"system": COLOURS}]})),
            value_set(VS_VER_ANY, json!({"include": [{"system": VER}]})),
            value_set(VS_VER_10, json!({"include": [{"system": VER, "version": "1.0.0"}]})),
            value_set(VS_VER_1X, json!({"include": [{"system": VER, "version": "1.x"}]})),
            value_set(VS_VER_BAD, json!({"include": [{"system": VER, "version": "9.9.9"}]})),
            value_set(VS_UNKNOWN_FIRST, json!({"include": [
                {"system": VER, "version": "9.9.9"}, {"system": VER}
            ]})),
            value_set(VS_UNKNOWN_LAST, json!({"include": [
                {"system": VER}, {"system": VER, "version": "9.9.9"}
            ]})),
            value_set(VS_GROUP_UNKNOWN, json!({"include": [
                {"valueSet": [VS_VER_BAD]}, {"valueSet": [VS_COLOURS]}
            ]})),
            value_set(VS_IMPORT_10, json!({"include": [{"valueSet": [VS_VER_10]}]})),
            value_set(VS_MIXED_EXCLUDE, json!({
                "include": [
                    {"system": VER, "version": "1.0.0"}, {"system": VER, "version": "1.2.0"}
                ],
                "exclude": [{"system": VER, "version": "1.0.0", "concept": [{"code": "code1"}]}]
            })),
            value_set(VS_NEEDS, json!({"include": [{"system": NEEDS}]})),
            {"resource": {
                "resourceType": "ValueSet", "id": VS_BY_ID, "url": "http://rules.example/vs/by-id",
                "version": "5.0.0", "status": "active",
                "compose": {"include": [{"system": COLOURS}]}
            }}
        ]
    })
    .to_string()
}

fn parameters(parameter: Value) -> String {
    json!({"resourceType": "Parameters", "parameter": parameter}).to_string()
}

fn named<'a>(answer: &'a Value, name: &str) -> Vec<&'a Value> {
    answer["parameter"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| p["name"] == name)
        .collect()
}

fn result(answer: &Value) -> Option<bool> {
    named(answer, "result").first()?["valueBoolean"].as_bool()
}

fn canonicals(answer: &Value, name: &str) -> Vec<String> {
    let mut found: Vec<String> = named(answer, name)
        .iter()
        .filter_map(|p| p["valueCanonical"].as_str().map(str::to_string))
        .collect();
    found.sort();
    found
}

/// The issues of an answer (a Parameters with `issues`, or an
/// OperationOutcome), as `(severity, message id, expression)`.
fn issues(answer: &Value) -> Vec<(String, String, String)> {
    let outcome = match answer["resourceType"].as_str() {
        Some("OperationOutcome") => answer.clone(),
        _ => named(answer, "issues")
            .first()
            .map(|p| p["resource"].clone())
            .unwrap_or(Value::Null),
    };
    let mut found: Vec<(String, String, String)> = outcome["issue"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|issue| {
            let id = issue["extension"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|e| {
                    e["url"]
                        .as_str()
                        .is_some_and(|u| u.ends_with("operationoutcome-message-id"))
                })
                .and_then(|e| e["valueString"].as_str())
                .unwrap_or_default();
            (
                issue["severity"].as_str().unwrap_or_default().to_string(),
                id.to_string(),
                issue["expression"][0]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            )
        })
        .collect();
    found.sort();
    found
}

fn has_issue(answer: &Value, severity: &str, id: &str) -> bool {
    issues(answer)
        .iter()
        .any(|(s, i, _)| s == severity && i == id)
}

fn coding(system: &str, code: &str) -> Value {
    json!({"system": system, "code": code})
}

fn cc(codings: &[Value]) -> Value {
    json!({"name": "codeableConcept", "valueCodeableConcept": {"coding": codings}})
}

fn url(value: &str) -> Value {
    json!({"name": "url", "valueUri": value})
}

fn canonical(name: &str, value: &str) -> Value {
    json!({"name": name, "valueCanonical": value})
}

macro_rules! scenarios {
    ($module:ident, $app:expr) => {
        mod $module {
            use super::*;

            /// A CodeableConcept against code systems: each unknown system is
            /// reported. Next to a valid coding it is a warning; with no valid
            /// coding it may be why (`x-caused-by-unknown-system`), unless a
            /// coding of a known system already failed (`x-unknown-system`).
            #[tokio::test(flavor = "multi_thread")]
            async fn code_system_codeable_concept_reports_every_unknown_system() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let ask = |codings: Vec<Value>| parameters(json!([cc(&codings)]));

                let (status, answer) = app
                    .post_fhir(
                        "/CodeSystem/$validate-code",
                        ask(vec![coding(UNKNOWN_A, "x"), coding(COLOURS, "red")]),
                    )
                    .await;
                assert_eq!(status, StatusCode::OK, "{answer}");
                assert_eq!(result(&answer), Some(true), "{answer}");
                assert!(has_issue(&answer, "warning", "UNKNOWN_CODESYSTEM"), "{answer}");
                assert!(
                    issues(&answer)
                        .iter()
                        .any(|(_, _, at)| at == "CodeableConcept.coding[0].system"),
                    "{answer}"
                );

                let (status, answer) = app
                    .post_fhir(
                        "/CodeSystem/$validate-code",
                        ask(vec![coding(UNKNOWN_A, "x"), coding(UNKNOWN_B, "y")]),
                    )
                    .await;
                assert_eq!(status, StatusCode::OK, "{answer}");
                assert_eq!(result(&answer), Some(false), "{answer}");
                assert_eq!(
                    canonicals(&answer, "x-caused-by-unknown-system"),
                    [UNKNOWN_A, UNKNOWN_B],
                    "{answer}"
                );
                let unknown: Vec<_> = issues(&answer)
                    .into_iter()
                    .filter(|(_, id, _)| id == "UNKNOWN_CODESYSTEM")
                    .map(|(severity, _, at)| (severity, at))
                    .collect();
                assert_eq!(
                    unknown,
                    [
                        ("error".to_string(), "CodeableConcept.coding[0].system".to_string()),
                        ("error".to_string(), "CodeableConcept.coding[1].system".to_string()),
                    ],
                    "{answer}"
                );

                let (status, answer) = app
                    .post_fhir(
                        "/CodeSystem/$validate-code",
                        ask(vec![coding(UNKNOWN_A, "x"), coding(COLOURS, "nope")]),
                    )
                    .await;
                assert_eq!(status, StatusCode::OK, "{answer}");
                assert_eq!(result(&answer), Some(false), "{answer}");
                assert_eq!(canonicals(&answer, "x-unknown-system"), [UNKNOWN_A], "{answer}");
                assert!(canonicals(&answer, "x-caused-by-unknown-system").is_empty(), "{answer}");
            }

            /// The same against a value set: a valid coding wins and the
            /// coding of an unknown system is reported as not checked; with
            /// no valid coding every unknown system is named.
            #[tokio::test(flavor = "multi_thread")]
            async fn value_set_codeable_concept_reports_every_unknown_system() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let ask = |codings: Vec<Value>| parameters(json!([url(VS_COLOURS), cc(&codings)]));

                let (status, answer) = app
                    .post_fhir(
                        "/ValueSet/$validate-code",
                        ask(vec![coding(COLOURS, "red"), coding(UNKNOWN_A, "x")]),
                    )
                    .await;
                assert_eq!(status, StatusCode::OK, "{answer}");
                assert_eq!(result(&answer), Some(true), "{answer}");
                assert!(
                    has_issue(&answer, "warning", "UNKNOWN_CODESYSTEM_CODING_NOT_CHECKED"),
                    "{answer}"
                );

                let (status, answer) = app
                    .post_fhir(
                        "/ValueSet/$validate-code",
                        ask(vec![coding(UNKNOWN_A, "x"), coding(UNKNOWN_B, "y")]),
                    )
                    .await;
                assert_eq!(status, StatusCode::OK, "{answer}");
                assert_eq!(result(&answer), Some(false), "{answer}");
                assert_eq!(
                    canonicals(&answer, "x-unknown-system"),
                    [UNKNOWN_A, UNKNOWN_B],
                    "{answer}"
                );
            }

            /// Content that cannot be validated is an outcome (200,
            /// `result=false`); a `code` that names no system is a request
            /// error (400). The same on every path.
            #[tokio::test(flavor = "multi_thread")]
            async fn missing_content_is_an_outcome_and_a_missing_system_an_error() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let no_code = json!({"name": "coding", "valueCoding": {"system": COLOURS}});
                let no_system = json!({"name": "coding", "valueCoding": {"code": "red"}});
                let concept_no_system = json!({"name": "codeableConcept",
                    "valueCodeableConcept": {"coding": [{"code": "red"}]}});
                let text_only = json!({"name": "codeableConcept",
                    "valueCodeableConcept": {"text": "red"}});
                let inline = json!({"name": "valueSet", "resource": {
                    "resourceType": "ValueSet", "status": "active",
                    "compose": {"include": [{"system": COLOURS}]}}});

                for (path, source) in [
                    ("/CodeSystem/$validate-code", url(COLOURS)),
                    ("/ValueSet/$validate-code", url(VS_COLOURS)),
                    ("/ValueSet/$validate-code", inline.clone()),
                ] {
                    let (status, answer) = app
                        .post_fhir(path, parameters(json!([source, no_code])))
                        .await;
                    assert_eq!(status, StatusCode::OK, "{path}: {answer}");
                    assert_eq!(result(&answer), Some(false), "{path}: {answer}");
                    assert!(
                        has_issue(&answer, "warning", "Coding_has_no_code__cannot_validate"),
                        "{path}: {answer}"
                    );

                    // The `url` of the request does not stand in for the
                    // system a Coding does not name.
                    let (status, answer) = app
                        .post_fhir(path, parameters(json!([source, no_system])))
                        .await;
                    assert_eq!(status, StatusCode::OK, "{path}: {answer}");
                    assert_eq!(result(&answer), Some(false), "{path}: {answer}");
                    assert!(
                        has_issue(&answer, "warning", "Coding_has_no_system__cannot_validate"),
                        "{path}: {answer}"
                    );

                    let (status, answer) = app
                        .post_fhir(path, parameters(json!([source, concept_no_system])))
                        .await;
                    assert_eq!(status, StatusCode::OK, "{path}: {answer}");
                    assert_eq!(result(&answer), Some(false), "{path}: {answer}");

                    let (status, answer) = app
                        .post_fhir(path, parameters(json!([source, text_only])))
                        .await;
                    assert_eq!(status, StatusCode::OK, "{path}: {answer}");
                    assert_eq!(result(&answer), Some(false), "{path}: {answer}");
                }

                // A bare code against a value set needs `system`, or
                // `inferSystem=true`.
                let code = json!({"name": "code", "valueCode": "red"});
                for source in [url(VS_COLOURS), inline] {
                    let (status, answer) = app
                        .post_fhir("/ValueSet/$validate-code", parameters(json!([source, code])))
                        .await;
                    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
                    assert_eq!(answer["resourceType"], "OperationOutcome", "{answer}");

                    let (status, answer) = app
                        .post_fhir(
                            "/ValueSet/$validate-code",
                            parameters(json!([source, code,
                                {"name": "inferSystem", "valueBoolean": true}])),
                        )
                        .await;
                    assert_eq!(status, StatusCode::OK, "{answer}");
                    assert_eq!(result(&answer), Some(true), "{answer}");

                    let (status, answer) = app
                        .post_fhir(
                            "/ValueSet/$validate-code",
                            parameters(json!([source, code,
                                {"name": "system", "valueUri": COLOURS}])),
                        )
                        .await;
                    assert_eq!(status, StatusCode::OK, "{answer}");
                    assert_eq!(result(&answer), Some(true), "{answer}");
                }
                let (status, answer) = app
                    .get_fhir(&format!("/ValueSet/$validate-code?url={VS_COLOURS}&code=red"))
                    .await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
                let (status, answer) = app
                    .get_fhir(&format!(
                        "/ValueSet/$validate-code?url={VS_COLOURS}&code=red&system={COLOURS}"
                    ))
                    .await;
                assert_eq!(status, StatusCode::OK, "{answer}");
                assert_eq!(result(&answer), Some(true), "{answer}");

                // An empty `system` names nothing.
                let (status, answer) = app
                    .post_fhir(
                        "/ValueSet/$validate-code",
                        parameters(json!([url(VS_COLOURS), code,
                            {"name": "system", "valueUri": ""}])),
                    )
                    .await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");

                // A bare code against no code system at all.
                let (status, answer) = app
                    .post_fhir("/CodeSystem/$validate-code", parameters(json!([code])))
                    .await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
                assert_eq!(answer["resourceType"], "OperationOutcome", "{answer}");
            }

            /// `system-version` and `force-system-version` given twice with
            /// one version count once; with two versions for one code system
            /// the request is refused, on `$validate-code` and on `$expand`.
            #[tokio::test(flavor = "multi_thread")]
            async fn two_versions_for_one_code_system_are_refused() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let one = format!("{VER}|1.0.0");
                let other = format!("{VER}|1.2.0");
                let code = json!({"name": "coding", "valueCoding": coding(VER, "code1")});

                for (name, id) in [
                    ("system-version", "SYSTEM_VERSION_MULTIPLE_DEFAULT"),
                    ("force-system-version", "SYSTEM_VERSION_MULTIPLE_OVERRIDE"),
                ] {
                    for (path, input) in [
                        ("/ValueSet/$validate-code", vec![url(VS_VER_ANY), code.clone()]),
                        ("/CodeSystem/$validate-code", vec![url(VER), code.clone()]),
                        ("/ValueSet/$expand", vec![url(VS_VER_ANY)]),
                    ] {
                        let mut same = input.clone();
                        same.extend([canonical(name, &one), canonical(name, &one)]);
                        let (status, answer) =
                            app.post_fhir(path, parameters(json!(same))).await;
                        assert_eq!(status, StatusCode::OK, "{name} {path}: {answer}");

                        let mut different = input;
                        different.extend([canonical(name, &one), canonical(name, &other)]);
                        let (status, answer) =
                            app.post_fhir(path, parameters(json!(different))).await;
                        assert_eq!(status, StatusCode::BAD_REQUEST, "{name} {path}: {answer}");
                        assert_eq!(
                            issues(&answer),
                            [("error".to_string(), id.to_string(), String::new())],
                            "{name} {path}: {answer}"
                        );
                        assert_eq!(answer["issue"][0]["code"], "exception", "{answer}");
                        assert_eq!(
                            answer["issue"][0]["details"]["coding"][0]["code"], "version-error",
                            "{answer}"
                        );
                    }
                }
            }

            /// `check-system-version` never chooses the version: the code is
            /// validated in the version it would have without the parameter,
            /// and a version that does not match is an error.
            #[tokio::test(flavor = "multi_thread")]
            async fn check_system_version_checks_and_never_chooses() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let check = canonical("check-system-version", &format!("{VER}|1.0.x"));
                let code = json!({"name": "coding", "valueCoding": coding(VER, "code1")});

                // No version anywhere: the default version (1.2.0) is used,
                // and fails the check. Nothing named the version, so the
                // issue points at nothing.
                let (status, answer) = app
                    .post_fhir(
                        "/ValueSet/$validate-code",
                        parameters(json!([url(VS_VER_ANY), code, check])),
                    )
                    .await;
                assert_eq!(status, StatusCode::OK, "{answer}");
                assert_eq!(result(&answer), Some(false), "{answer}");
                assert_eq!(named(&answer, "version")[0]["valueString"], "1.2.0", "{answer}");
                assert_eq!(
                    issues(&answer),
                    [("error".to_string(), "VALUESET_VERSION_CHECK".to_string(), String::new())],
                    "{answer}"
                );

                // The same against the code system, for a code, a Coding
                // and a CodeableConcept: checked, not chosen.
                let concept = json!({"name": "codeableConcept",
                    "valueCodeableConcept": {"coding": [coding(VER, "code1")]}});
                let bare = json!({"name": "code", "valueCode": "code1"});
                for input in [vec![url(VER), bare], vec![url(VER), code.clone()], vec![concept]] {
                    let mut failing = input.clone();
                    failing.push(check.clone());
                    let (status, answer) = app
                        .post_fhir("/CodeSystem/$validate-code", parameters(json!(failing)))
                        .await;
                    assert_eq!(status, StatusCode::OK, "{answer}");
                    assert_eq!(result(&answer), Some(false), "{answer}");
                    assert_eq!(named(&answer, "version")[0]["valueString"], "1.2.0", "{answer}");
                    assert_eq!(
                        issues(&answer),
                        [("error".to_string(), "VALUESET_VERSION_CHECK".to_string(), String::new())],
                        "{answer}"
                    );

                    let mut passing = input;
                    passing.push(canonical("check-system-version", &format!("{VER}|1.2.x")));
                    let (_, answer) = app
                        .post_fhir("/CodeSystem/$validate-code", parameters(json!(passing)))
                        .await;
                    assert_eq!(result(&answer), Some(true), "{answer}");
                }

                // The value set pins the version: it passes the check.
                let (status, answer) = app
                    .post_fhir(
                        "/ValueSet/$validate-code",
                        parameters(json!([url(VS_VER_10), code, check])),
                    )
                    .await;
                assert_eq!(status, StatusCode::OK, "{answer}");
                assert_eq!(result(&answer), Some(true), "{answer}");
                assert_eq!(named(&answer, "version")[0]["valueString"], "1.0.0", "{answer}");

                // A version the value set chose fails another check, and the
                // issue points at the version of the coding.
                let (_, answer) = app
                    .post_fhir(
                        "/ValueSet/$validate-code",
                        parameters(json!([url(VS_VER_10), code,
                            canonical("check-system-version", &format!("{VER}|1.2.x"))])),
                    )
                    .await;
                assert_eq!(result(&answer), Some(false), "{answer}");
                assert_eq!(
                    issues(&answer),
                    [(
                        "error".to_string(),
                        "VALUESET_VERSION_CHECK".to_string(),
                        "Coding.version".to_string()
                    )],
                    "{answer}"
                );

                // An unknown version of the caller is reported next to it.
                let (_, answer) = app
                    .post_fhir(
                        "/ValueSet/$validate-code",
                        parameters(json!([url(VS_VER_ANY), check, {"name": "coding",
                            "valueCoding": {"system": VER, "code": "code1", "version": "2.4.0"}}])),
                    )
                    .await;
                assert_eq!(result(&answer), Some(false), "{answer}");
                assert!(has_issue(&answer, "error", "VALUESET_VERSION_CHECK"), "{answer}");
                assert!(has_issue(&answer, "error", "UNKNOWN_CODESYSTEM_VERSION"), "{answer}");

                // An expansion is made in the default version too, and does
                // not list the parameter among the ones that decided it.
                let (status, answer) = app
                    .post_fhir(
                        "/ValueSet/$expand",
                        parameters(json!([url(VS_VER_ANY),
                            canonical("check-system-version", &format!("{VER}|1.2.x"))])),
                    )
                    .await;
                assert_eq!(status, StatusCode::OK, "{answer}");
                let listed: Vec<&str> = answer["expansion"]["parameter"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|p| p["name"].as_str())
                    .collect();
                assert!(!listed.contains(&"check-system-version"), "{answer}");
                assert_eq!(answer["expansion"]["contains"].as_array().map(Vec::len), Some(3));
            }

            /// A code system that says its codes need a version
            /// (`versionNeeded`) gets a warning for a code with none.
            #[tokio::test(flavor = "multi_thread")]
            async fn a_code_with_no_version_of_a_system_that_needs_one_is_warned_about() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                for (path, source) in [
                    ("/CodeSystem/$validate-code", url(NEEDS)),
                    ("/ValueSet/$validate-code", url(VS_NEEDS)),
                ] {
                    let (status, answer) = app
                        .post_fhir(path, parameters(json!([source,
                            {"name": "coding", "valueCoding": coding(NEEDS, "a")}])))
                        .await;
                    assert_eq!(status, StatusCode::OK, "{path}: {answer}");
                    assert_eq!(result(&answer), Some(true), "{path}: {answer}");
                    assert_eq!(
                        issues(&answer),
                        [(
                            "warning".to_string(),
                            "CODESYSTEM_VERSION_NEEDED".to_string(),
                            "Coding.version".to_string()
                        )],
                        "{path}: {answer}"
                    );

                    let (_, answer) = app
                        .post_fhir(path, parameters(json!([source, {"name": "coding",
                            "valueCoding": {"system": NEEDS, "code": "a", "version": "1.0.0"}}])))
                        .await;
                    assert_eq!(result(&answer), Some(true), "{path}: {answer}");
                    assert!(issues(&answer).is_empty(), "{path}: {answer}");
                }
            }

            /// The clauses of a compose are a union. A clause on a code
            /// system version nobody has loaded does not hide a code another
            /// clause selects; a code no other clause selects cannot be
            /// decided, and that is reported once.
            #[tokio::test(flavor = "multi_thread")]
            async fn a_clause_on_an_unknown_version_does_not_hide_the_other_clauses() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let ask = |vs: &str, code: &str| {
                    parameters(json!([url(vs),
                        {"name": "coding", "valueCoding": coding(VER, code)}]))
                };
                let unknown = format!("{VER}|9.9.9");

                for vs in [VS_UNKNOWN_FIRST, VS_UNKNOWN_LAST] {
                    // Asked twice: the second answer may come from a cache.
                    for _ in 0..2 {
                        let (status, answer) =
                            app.post_fhir("/ValueSet/$validate-code", ask(vs, "code1")).await;
                        assert_eq!(status, StatusCode::OK, "{vs}: {answer}");
                        assert_eq!(result(&answer), Some(true), "{vs}: {answer}");
                        assert!(issues(&answer).is_empty(), "{vs}: {answer}");

                        let (_, answer) =
                            app.post_fhir("/ValueSet/$validate-code", ask(vs, "code99")).await;
                        assert_eq!(result(&answer), Some(false), "{vs}: {answer}");
                        assert_eq!(
                            issues(&answer),
                            [
                                (
                                    "error".to_string(),
                                    "UNKNOWN_CODESYSTEM_VERSION".to_string(),
                                    "Coding.system".to_string()
                                ),
                                (
                                    "error".to_string(),
                                    "Unknown_Code_in_Version".to_string(),
                                    "Coding.code".to_string()
                                ),
                            ],
                            "{vs}: {answer}"
                        );
                        assert_eq!(
                            canonicals(&answer, "x-caused-by-unknown-system"),
                            std::slice::from_ref(&unknown),
                            "{vs}: {answer}"
                        );
                        // No version was validated against, so none is named.
                        assert!(named(&answer, "version").is_empty(), "{vs}: {answer}");
                    }
                }

                // Only the unknown version, directly or through an import.
                for vs in [VS_VER_BAD, VS_GROUP_UNKNOWN] {
                    let (status, answer) =
                        app.post_fhir("/ValueSet/$validate-code", ask(vs, "code1")).await;
                    assert_eq!(status, StatusCode::OK, "{vs}: {answer}");
                    assert_eq!(result(&answer), Some(false), "{vs}: {answer}");
                    assert_eq!(
                        issues(&answer),
                        [(
                            "error".to_string(),
                            "UNKNOWN_CODESYSTEM_VERSION".to_string(),
                            "Coding.system".to_string()
                        )],
                        "{vs}: {answer}"
                    );
                    assert_eq!(
                        canonicals(&answer, "x-caused-by-unknown-system"),
                        std::slice::from_ref(&unknown),
                        "{vs}: {answer}"
                    );
                    assert!(named(&answer, "version").is_empty(), "{vs}: {answer}");
                }
            }

            /// An exclude that names a version takes the code out of that
            /// version only.
            #[tokio::test(flavor = "multi_thread")]
            async fn an_exclude_with_a_version_applies_to_that_version() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let ask = |version: &str| {
                    parameters(json!([url(VS_MIXED_EXCLUDE), {"name": "coding",
                        "valueCoding": {"system": VER, "code": "code1", "version": version}}]))
                };
                let (status, answer) =
                    app.post_fhir("/ValueSet/$validate-code", ask("1.2.0")).await;
                assert_eq!(status, StatusCode::OK, "{answer}");
                assert_eq!(result(&answer), Some(true), "{answer}");

                let (status, answer) =
                    app.post_fhir("/ValueSet/$validate-code", ask("1.0.0")).await;
                assert_eq!(status, StatusCode::OK, "{answer}");
                assert_eq!(result(&answer), Some(false), "{answer}");
                assert_eq!(
                    issues(&answer),
                    [(
                        "error".to_string(),
                        "None_of_the_provided_codes_are_in_the_value_set_one".to_string(),
                        "Coding.code".to_string()
                    )],
                    "{answer}"
                );
                assert_eq!(named(&answer, "version")[0]["valueString"], "1.0.0", "{answer}");
            }

            /// A code with no version is looked up in the version the value
            /// set takes its codes from, when that is one version.
            #[tokio::test(flavor = "multi_thread")]
            async fn a_code_is_looked_up_in_the_version_the_value_set_names() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                // `code3` is in 1.2.0 only; the value set imports one on 1.0.0.
                let (status, answer) = app
                    .post_fhir(
                        "/ValueSet/$validate-code",
                        parameters(json!([url(VS_IMPORT_10), cc(&[coding(VER, "code3")])])),
                    )
                    .await;
                assert_eq!(status, StatusCode::OK, "{answer}");
                assert_eq!(result(&answer), Some(false), "{answer}");
                assert!(has_issue(&answer, "error", "Unknown_Code_in_Version"), "{answer}");
                let message = named(&answer, "message")[0]["valueString"].as_str().unwrap();
                assert!(message.contains("version '1.0.0'"), "{answer}");

                // With any version included, it is the default version, which
                // has the code.
                let (_, answer) = app
                    .post_fhir(
                        "/ValueSet/$validate-code",
                        parameters(json!([url(VS_VER_ANY), cc(&[coding(VER, "code3")])])),
                    )
                    .await;
                assert_eq!(result(&answer), Some(true), "{answer}");
            }

            /// The display is the one of the version the caller names, also
            /// when the value set pins a version with a wildcard.
            #[tokio::test(flavor = "multi_thread")]
            async fn the_display_is_the_one_of_the_version_asked_for() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let (status, answer) = app
                    .post_fhir(
                        "/ValueSet/$validate-code",
                        parameters(json!([url(VS_VER_1X), {"name": "coding",
                            "valueCoding": {"system": VER, "code": "code1", "version": "1.0.0"}}])),
                    )
                    .await;
                assert_eq!(status, StatusCode::OK, "{answer}");
                assert_eq!(result(&answer), Some(true), "{answer}");
                assert_eq!(
                    named(&answer, "display")[0]["valueString"], "Display 1 (1.0)",
                    "{answer}"
                );
            }

            /// An inline value set that imports a value set the request
            /// supplies as a `tx-resource` is expanded from it, and
            /// `used-valueset` names its version.
            #[tokio::test(flavor = "multi_thread")]
            async fn an_inline_expansion_imports_a_tx_resource_value_set() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let supplied = "http://rules.example/vs/supplied";
                let (status, answer) = app
                    .post_fhir(
                        "/ValueSet/$expand",
                        parameters(json!([
                            {"name": "valueSet", "resource": {
                                "resourceType": "ValueSet", "status": "active",
                                "url": "http://rules.example/vs/outer",
                                "compose": {"include": [{"valueSet": [supplied]}]}}},
                            {"name": "tx-resource", "resource": {
                                "resourceType": "ValueSet", "status": "active",
                                "url": supplied, "version": "3.0.0",
                                "compose": {"include": [{"system": COLOURS}]}}}
                        ])),
                    )
                    .await;
                assert_eq!(status, StatusCode::OK, "{answer}");
                let mut codes: Vec<&str> = answer["expansion"]["contains"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|c| c["code"].as_str())
                    .collect();
                codes.sort_unstable();
                assert_eq!(codes, ["green", "red"], "{answer}");
                let used: Vec<&str> = answer["expansion"]["parameter"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|p| p["name"] == "used-valueset")
                    .filter_map(|p| p["valueUri"].as_str())
                    .collect();
                assert_eq!(used, [format!("{supplied}|3.0.0")], "{answer}");

                // Two versions supplied: an import that names no version
                // takes the highest, one that names a version takes that one,
                // and `used-valueset` names the version that was expanded.
                let version = |version: &str, code: &str| {
                    json!({"name": "tx-resource", "resource": {
                        "resourceType": "ValueSet", "status": "active",
                        "url": supplied, "version": version,
                        "compose": {"include": [
                            {"system": COLOURS, "concept": [{"code": code}]}]}}})
                };
                for (import, code, used_version) in [
                    (supplied.to_string(), "green", "2.0.0"),
                    (format!("{supplied}|1.0.0"), "red", "1.0.0"),
                    (format!("{supplied}|2.0.0"), "green", "2.0.0"),
                ] {
                    let (status, answer) = app
                        .post_fhir(
                            "/ValueSet/$expand",
                            parameters(json!([
                                {"name": "valueSet", "resource": {
                                    "resourceType": "ValueSet", "status": "active",
                                    "url": "http://rules.example/vs/outer",
                                    "compose": {"include": [{"valueSet": [import]}]}}},
                                version("1.0.0", "red"),
                                version("2.0.0", "green")
                            ])),
                        )
                        .await;
                    assert_eq!(status, StatusCode::OK, "{import}: {answer}");
                    let codes: Vec<&str> = answer["expansion"]["contains"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|c| c["code"].as_str())
                        .collect();
                    assert_eq!(codes, [code], "{import}: {answer}");
                    let used: Vec<&str> = answer["expansion"]["parameter"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|p| p["name"] == "used-valueset")
                        .filter_map(|p| p["valueUri"].as_str())
                        .collect();
                    assert_eq!(used, [format!("{supplied}|{used_version}")], "{import}: {answer}");
                }
            }

            /// A CodeableConcept may carry `MOST_CODINGS` codings: one more is
            /// refused, on every path, and for a batch entry on that entry
            /// alone.
            #[tokio::test(flavor = "multi_thread")]
            async fn a_codeable_concept_over_the_coding_limit_is_refused() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let concept = |codings: usize| cc(&vec![coding(COLOURS, "red"); codings]);
                // Codings that cannot be validated count as well.
                let no_systems = |codings: usize| cc(&vec![json!({"code": "red"}); codings]);
                let inline = json!({"name": "valueSet", "resource": {
                    "resourceType": "ValueSet", "status": "active",
                    "compose": {"include": [{"system": COLOURS}]}}});
                let refused = |status: StatusCode, answer: &Value, what: &str| {
                    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{what}: {answer}");
                    assert_eq!(answer["resourceType"], "OperationOutcome", "{what}: {answer}");
                    assert_eq!(answer["issue"][0]["code"], "too-costly", "{what}: {answer}");
                };

                let by_id = format!("/ValueSet/{VS_BY_ID}/$validate-code");
                for (path, source) in [
                    ("/CodeSystem/$validate-code", vec![]),
                    ("/ValueSet/$validate-code", vec![url(VS_COLOURS)]),
                    ("/ValueSet/$validate-code", vec![inline.clone()]),
                    (by_id.as_str(), vec![]),
                ] {
                    let with = |concept: Value| {
                        let mut all = source.clone();
                        all.push(concept);
                        parameters(json!(all))
                    };
                    let (status, answer) = app.post_fhir(path, with(concept(MOST_CODINGS))).await;
                    assert_eq!(status, StatusCode::OK, "{path}: {answer}");
                    assert_eq!(result(&answer), Some(true), "{path}: {answer}");
                    let (status, answer) =
                        app.post_fhir(path, with(no_systems(MOST_CODINGS))).await;
                    assert_eq!(status, StatusCode::OK, "{path}: {answer}");
                    assert_eq!(result(&answer), Some(false), "{path}: {answer}");

                    for over in [concept(MOST_CODINGS + 1), no_systems(MOST_CODINGS + 1)] {
                        let (status, answer) = app.post_fhir(path, with(over)).await;
                        refused(status, &answer, path);
                    }
                }

                // The other spellings of the parameter are counted too.
                let parts: Vec<Value> = (0..=MOST_CODINGS)
                    .map(|_| json!({"name": "coding", "valueCoding": coding(COLOURS, "red")}))
                    .collect();
                for spelled in [
                    json!({"name": "valueCodeableConcept", "valueCodeableConcept": {
                        "coding": vec![coding(COLOURS, "red"); MOST_CODINGS + 1]}}),
                    json!({"name": "codeableConcept", "part": parts}),
                ] {
                    let (status, answer) = app
                        .post_fhir("/CodeSystem/$validate-code", parameters(json!([spelled])))
                        .await;
                    refused(status, &answer, "spelling");
                }

                // A batch: the entry over the limit is refused, the other
                // one is answered.
                let entry = |source: Option<Value>, concept: Value| {
                    let mut all: Vec<Value> = source.into_iter().collect();
                    all.push(concept);
                    json!({"name": "validation", "resource": {
                        "resourceType": "Parameters", "parameter": all}})
                };
                for (path, source) in [
                    ("/CodeSystem/$batch-validate-code", None),
                    ("/ValueSet/$batch-validate-code", Some(url(VS_COLOURS))),
                ] {
                    let (status, answer) = app
                        .post_fhir(
                            path,
                            parameters(json!([
                                entry(source.clone(), concept(MOST_CODINGS + 1)),
                                entry(source.clone(), concept(MOST_CODINGS))
                            ])),
                        )
                        .await;
                    assert_eq!(status, StatusCode::OK, "{path}: {answer}");
                    let answers = named(&answer, "validation");
                    assert_eq!(answers.len(), 2, "{path}: {answer}");
                    assert_eq!(
                        answers[0]["resource"]["issue"][0]["code"], "too-costly",
                        "{path}: {answer}"
                    );
                    assert_eq!(result(&answers[1]["resource"]), Some(true), "{path}: {answer}");
                }

                // A batch Bundle.
                let bundle_entry = |operation: &str, mut all: Vec<Value>, concept: Value| {
                    all.push(concept);
                    json!({"request": {"method": "POST", "url": operation},
                        "resource": {"resourceType": "Parameters", "parameter": all}})
                };
                let (status, answer) = app
                    .post_fhir(
                        "/",
                        json!({"resourceType": "Bundle", "type": "batch", "entry": [
                            bundle_entry("CodeSystem/$validate-code", vec![],
                                concept(MOST_CODINGS + 1)),
                            bundle_entry("ValueSet/$validate-code", vec![url(VS_COLOURS)],
                                concept(MOST_CODINGS + 1)),
                            bundle_entry("ValueSet/$validate-code", vec![url(VS_COLOURS)],
                                concept(MOST_CODINGS))
                        ]})
                        .to_string(),
                    )
                    .await;
                assert_eq!(status, StatusCode::OK, "{answer}");
                let statuses: Vec<&str> = answer["entry"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|e| e["response"]["status"].as_str())
                    .map(|status| &status[..3])
                    .collect();
                assert_eq!(statuses, ["422", "422", "200"], "{answer}");
            }

            /// The CodeableConcepts of one request may carry `MOST_IN_REQUEST`
            /// codings between them: a batch with more is refused as a whole,
            /// before any entry is answered. An ordinary batch of many small
            /// entries is not near it.
            #[tokio::test(flavor = "multi_thread")]
            async fn a_batch_over_the_coding_budget_is_refused() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let concept = |codings: usize| cc(&vec![json!({"code": "red"}); codings]);
                let validation = |source: Option<Value>, concept: Value| {
                    let mut all: Vec<Value> = source.into_iter().collect();
                    all.push(concept);
                    json!({"name": "validation", "resource": {
                        "resourceType": "Parameters", "parameter": all}})
                };
                let bundle_entry = |concept: Value| {
                    json!({"request": {"method": "POST", "url": "ValueSet/$validate-code"},
                        "resource": {"resourceType": "Parameters",
                            "parameter": [url(VS_COLOURS), concept]}})
                };
                let full = MOST_IN_REQUEST / MOST_CODINGS;
                // (path, body of `entries` full CodeableConcepts and one of `extra` codings)
                let requests = |entries: usize, extra: usize| {
                    let sizes = || {
                        std::iter::repeat_n(MOST_CODINGS, entries)
                            .chain((extra > 0).then_some(extra))
                    };
                    [
                        (
                            "/CodeSystem/$batch-validate-code",
                            parameters(json!(sizes()
                                .map(|n| validation(None, concept(n)))
                                .collect::<Vec<_>>())),
                        ),
                        (
                            "/ValueSet/$batch-validate-code",
                            parameters(json!(sizes()
                                .map(|n| validation(Some(url(VS_COLOURS)), concept(n)))
                                .collect::<Vec<_>>())),
                        ),
                        (
                            "/",
                            json!({"resourceType": "Bundle", "type": "batch",
                                "entry": sizes().map(|n| bundle_entry(concept(n)))
                                    .collect::<Vec<_>>()})
                            .to_string(),
                        ),
                    ]
                };
                let answered = |answer: &Value| {
                    named(answer, "validation").len()
                        + answer["entry"].as_array().map_or(0, Vec::len)
                };

                for (path, body) in requests(full, 0) {
                    let (status, answer) = app.post_fhir(path, body).await;
                    assert_eq!(status, StatusCode::OK, "{path}");
                    assert_eq!(answered(&answer), full, "{path}");
                }
                for (path, body) in requests(full, 1) {
                    let (status, answer) = app.post_fhir(path, body).await;
                    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}: {answer}");
                    assert_eq!(answer["resourceType"], "OperationOutcome", "{path}: {answer}");
                    assert_eq!(answer["issue"][0]["code"], "too-costly", "{path}: {answer}");
                }

                // 1,000 entries of three codings each, and of one `coding`
                // each (which does not count).
                let three = cc(&[coding(COLOURS, "red"), coding(COLOURS, "green"),
                    coding(UNKNOWN_A, "x")]);
                let one = json!({"name": "coding", "valueCoding": coding(COLOURS, "red")});
                for input in [three, one] {
                    let ordinary: [(&str, String); 3] = [
                        (
                            "/CodeSystem/$batch-validate-code",
                            parameters(json!(vec![validation(None, input.clone()); 1000])),
                        ),
                        (
                            "/ValueSet/$batch-validate-code",
                            parameters(json!(vec![
                                validation(Some(url(VS_COLOURS)), input.clone());
                                1000
                            ])),
                        ),
                        (
                            "/",
                            json!({"resourceType": "Bundle", "type": "batch",
                                "entry": vec![bundle_entry(input.clone()); 1000]})
                            .to_string(),
                        ),
                    ];
                    for (path, body) in ordinary {
                        let (status, answer) = app.post_fhir(path, body).await;
                        assert_eq!(status, StatusCode::OK, "{path}");
                        assert_eq!(answered(&answer), 1000, "{path}");
                        let first = if path == "/" {
                            &answer["entry"][0]["resource"]
                        } else {
                            &named(&answer, "validation")[0]["resource"]
                        };
                        assert_eq!(result(first), Some(true), "{path}: {first}");
                    }
                }
            }

            /// A coding of a CodeableConcept in a version of a known code
            /// system that is not loaded could not be checked: the version is
            /// reported as unknown, and named in `x-caused-by-unknown-system`.
            #[tokio::test(flavor = "multi_thread")]
            async fn a_coding_at_an_unknown_version_of_a_known_system_is_reported() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let stale = json!({"system": VER, "code": "code1", "version": "9.9.9"});

                let (status, answer) = app
                    .post_fhir(
                        "/CodeSystem/$validate-code",
                        parameters(json!([cc(std::slice::from_ref(&stale))])),
                    )
                    .await;
                assert_eq!(status, StatusCode::OK, "{answer}");
                assert_eq!(result(&answer), Some(false), "{answer}");
                assert_eq!(
                    issues(&answer),
                    [(
                        "error".to_string(),
                        "UNKNOWN_CODESYSTEM_VERSION".to_string(),
                        "CodeableConcept.coding[0].system".to_string()
                    )],
                    "{answer}"
                );
                assert_eq!(
                    canonicals(&answer, "x-caused-by-unknown-system"),
                    [format!("{VER}|9.9.9")],
                    "{answer}"
                );

                // Next to a valid coding it is a warning.
                let (_, answer) = app
                    .post_fhir(
                        "/CodeSystem/$validate-code",
                        parameters(json!([cc(&[coding(COLOURS, "red"), stale.clone()])])),
                    )
                    .await;
                assert_eq!(result(&answer), Some(true), "{answer}");
                assert!(
                    has_issue(&answer, "warning", "UNKNOWN_CODESYSTEM_VERSION"),
                    "{answer}"
                );

                // The same for a Coding.
                let (_, answer) = app
                    .post_fhir(
                        "/CodeSystem/$validate-code",
                        parameters(json!([{"name": "coding", "valueCoding": stale}])),
                    )
                    .await;
                assert_eq!(result(&answer), Some(false), "{answer}");
                assert!(has_issue(&answer, "error", "UNKNOWN_CODESYSTEM_VERSION"), "{answer}");
                assert_eq!(
                    canonicals(&answer, "x-caused-by-unknown-system"),
                    [format!("{VER}|9.9.9")],
                    "{answer}"
                );
            }

            /// `$batch-validate-code` answers each entry as `$validate-code`
            /// answers it alone.
            #[tokio::test(flavor = "multi_thread")]
            async fn a_batch_answers_as_single_calls_do() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let entries = [
                    json!([cc(&[coding(COLOURS, "red"), coding(UNKNOWN_A, "x")])]),
                    json!([cc(&[coding(UNKNOWN_A, "x"), coding(UNKNOWN_B, "y")])]),
                    json!([{"name": "coding", "valueCoding": {"system": COLOURS}}]),
                    json!([{"name": "codeableConcept", "valueCodeableConcept": {"text": "red"}}]),
                    json!([{"name": "code", "valueCode": "red"}]),
                    json!([{"name": "code", "valueCode": "red"},
                        {"name": "inferSystem", "valueBoolean": true}]),
                ];
                // Each entry names the value set, as a single call does.
                let with_url = |entry: &Value| {
                    let mut all = vec![url(VS_COLOURS)];
                    all.extend(entry.as_array().unwrap().iter().cloned());
                    all
                };
                let batch: Vec<Value> = entries
                    .iter()
                    .map(|entry| {
                        json!({"name": "validation", "resource": {
                            "resourceType": "Parameters", "parameter": with_url(entry)}})
                    })
                    .collect();
                let (status, answer) = app
                    .post_fhir("/ValueSet/$batch-validate-code", parameters(json!(batch)))
                    .await;
                assert_eq!(status, StatusCode::OK, "{answer}");
                let answers = answer["parameter"].as_array().unwrap();
                assert_eq!(answers.len(), entries.len(), "{answer}");

                for (entry, batched) in entries.iter().zip(answers) {
                    let (status, single) = app
                        .post_fhir("/ValueSet/$validate-code", parameters(json!(with_url(entry))))
                        .await;
                    let batched = &batched["resource"];
                    if status == StatusCode::OK {
                        assert_eq!(result(batched), result(&single), "{entry}: {batched}");
                    } else {
                        assert_eq!(batched["resourceType"], "OperationOutcome", "{entry}");
                    }
                    assert_eq!(issues(batched), issues(&single), "{entry}: {batched} / {single}");
                }
            }
        }
    };
}

#[cfg(feature = "sqlite")]
scenarios!(sqlite, common::TestApp::new());

#[cfg(feature = "postgres")]
scenarios!(postgres, common::TestAppPg::new_isolated().await);
