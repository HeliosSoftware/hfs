//! Membership answers the tx-ecosystem IG asks for in the tests it added on
//! 2026-12-31 (`membership` group and others, #4354), through the same HTTP
//! contract on both stores. Most send the value set inline (`valueSet`) with
//! its code systems as `tx-resource`.

mod common;

use axum::http::StatusCode;
use serde_json::{Value, json};

enum App {
    #[cfg(feature = "sqlite")]
    Sqlite(common::TestApp),
    #[cfg(feature = "postgres")]
    Postgres(common::TestAppPg),
}

impl App {
    async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        let body = body.to_string();
        match self {
            #[cfg(feature = "sqlite")]
            Self::Sqlite(app) => app.post_fhir(path, body).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(app) => app.post_fhir(path, body).await,
        }
    }

    async fn post_ok(&self, path: &str, body: Value) -> Value {
        let (status, response) = self.post(path, body).await;
        assert_eq!(status, StatusCode::OK, "{path}: {response}");
        response
    }

    async fn import(&self, bundle: Value) {
        let bundle = bundle.to_string();
        match self {
            #[cfg(feature = "sqlite")]
            Self::Sqlite(app) => app.import_bundle_ok(&bundle).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(app) => app.import_bundle_ok(&bundle).await,
        };
    }

    /// `ValueSet/$validate-code` of `entries`.
    async fn validate(&self, entries: Value) -> Value {
        self.post_ok(
            "/ValueSet/$validate-code",
            json!({"resourceType": "Parameters", "parameter": entries}),
        )
        .await
    }
}

/// The value of the one top-level parameter called `name`, if any.
fn value<'a>(response: &'a Value, name: &str) -> Option<&'a Value> {
    response["parameter"]
        .as_array()
        .unwrap_or_else(|| panic!("not a Parameters resource: {response}"))
        .iter()
        .find(|p| p["name"] == name)
        .and_then(|p| {
            p.as_object()?
                .iter()
                .find(|(key, _)| key.starts_with("value") || *key == "resource")
                .map(|(_, value)| value)
        })
}

/// `(message id, severity, tx-issue-type, text)` of each issue.
fn issues(response: &Value) -> Vec<(String, String, String, String)> {
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    value(response, "issues")
        .and_then(|outcome| outcome["issue"].as_array())
        .into_iter()
        .flatten()
        .map(|issue| {
            (
                text(&issue["extension"][0]["valueString"]),
                text(&issue["severity"]),
                text(&issue["details"]["coding"][0]["code"]),
                text(&issue["details"]["text"]),
            )
        })
        .collect()
}

fn message_ids(response: &Value) -> Vec<String> {
    issues(response).into_iter().map(|(id, ..)| id).collect()
}

fn code_system(url: &str, version: &str, content: &str, concepts: Value) -> Value {
    json!({
        "resourceType": "CodeSystem",
        "url": url,
        "version": version,
        "status": "active",
        "caseSensitive": true,
        "hierarchyMeaning": "is-a",
        "content": content,
        "concept": concepts,
    })
}

fn value_set(url: &str, compose: Value) -> Value {
    json!({
        "resourceType": "ValueSet",
        "url": url,
        "version": "1.0.0",
        "status": "active",
        "compose": compose,
    })
}

fn coding(system: &str, code: &str) -> Value {
    json!({"name": "coding", "valueCoding": {"system": system, "code": code}})
}

fn inline(value_set: Value) -> Value {
    json!({"name": "valueSet", "resource": value_set})
}

fn supplied(resource: Value) -> Value {
    json!({"name": "tx-resource", "resource": resource})
}

/// `a` with `a1` under it, and `b`.
fn simple(system: &str, content: &str) -> Value {
    code_system(
        system,
        "1.0.0",
        content,
        json!([
            {"code": "a", "display": "A", "concept": [{"code": "a1", "display": "A one"}]},
            {"code": "b", "display": "B"},
        ]),
    )
}

// ── an inline value set ──────────────────────────────────────────────────────

/// A code that an inline value set does not have is reported with the
/// version of the value set, as for a stored one.
async fn assert_inline_miss_names_the_value_set_version(app: App) {
    let system = "http://example.org/4354/version/cs";
    let url = "http://example.org/4354/version/vs";
    let response = app
        .validate(json!([
            coding(system, "b"),
            inline(value_set(
                url,
                json!({"include": [{"system": system, "concept": [{"code": "a"}]}]}),
            )),
            supplied(simple(system, "complete")),
        ]))
        .await;
    assert_eq!(
        value(&response, "result"),
        Some(&json!(false)),
        "{response}"
    );
    let texts: Vec<String> = issues(&response).into_iter().map(|i| i.3).collect();
    assert!(
        texts.contains(&format!(
            "The provided code '{system}#b' was not found in the value set '{url}|1.0.0'"
        )),
        "{response}"
    );
}

/// An inline value set that imports a value set the request supplies as a
/// `tx-resource` is expanded with it, as `$expand` does (#4182).
async fn assert_inline_imports_from_tx_resource(app: App) {
    let system = "http://example.org/4354/imports/cs";
    let only_a = "http://example.org/4354/imports/only-a";
    let request = |code: &str| {
        json!([
            coding(system, code),
            inline(value_set(
                "http://example.org/4354/imports/vs",
                json!({"include": [{
                    "system": system,
                    "concept": [{"code": "a"}, {"code": "b"}],
                    "valueSet": [only_a],
                }]}),
            )),
            supplied(simple(system, "complete")),
            supplied(value_set(
                only_a,
                json!({"include": [{"system": system, "concept": [{"code": "a"}]}]}),
            )),
        ])
    };
    let response = app.validate(request("a")).await;
    assert_eq!(value(&response, "result"), Some(&json!(true)), "{response}");
    let response = app.validate(request("b")).await;
    assert_eq!(
        value(&response, "result"),
        Some(&json!(false)),
        "{response}"
    );
}

/// A CodeableConcept none of whose codings is in an inline value set: the
/// concept is not valid, and each coding gets a note at its own path.
async fn assert_inline_codeable_concept_miss(app: App) {
    let system = "http://example.org/4354/cc/cs";
    let url = "http://example.org/4354/cc/vs";
    let response = app
        .validate(json!([
            {"name": "codeableConcept", "valueCodeableConcept": {"coding": [
                {"system": system, "code": "b"},
                {"system": system, "code": "z"},
            ]}},
            inline(value_set(
                url,
                json!({"include": [{"system": system, "concept": [{"code": "a"}]}]}),
            )),
            supplied(simple(system, "complete")),
        ]))
        .await;
    assert_eq!(
        value(&response, "result"),
        Some(&json!(false)),
        "{response}"
    );
    assert_eq!(value(&response, "code"), None, "{response}");
    assert_eq!(
        value(&response, "message"),
        Some(&json!(format!(
            "No valid coding was found for the value set '{url}|1.0.0'; Unknown code 'z' in the CodeSystem '{system}' version '1.0.0'"
        ))),
        "{response}"
    );
    let found = issues(&response);
    let summary: Vec<(&str, &str, &str)> = found
        .iter()
        .map(|(id, severity, kind, _)| (id.as_str(), severity.as_str(), kind.as_str()))
        .collect();
    assert_eq!(
        summary,
        [
            ("TX_GENERAL_CC_ERROR_MESSAGE", "error", "not-in-vs"),
            (
                "None_of_the_provided_codes_are_in_the_value_set_one",
                "information",
                "this-code-not-in-vs"
            ),
            ("Unknown_Code_in_Version", "error", "invalid-code"),
            (
                "None_of_the_provided_codes_are_in_the_value_set_one",
                "information",
                "this-code-not-in-vs"
            ),
        ],
        "{response}"
    );
    let paths: Vec<&Value> = value(&response, "issues").unwrap()["issue"]
        .as_array()
        .unwrap()
        .iter()
        .map(|issue| &issue["expression"][0])
        .collect();
    assert_eq!(
        paths,
        [
            &Value::Null,
            &json!("CodeableConcept.coding[0].code"),
            &json!("CodeableConcept.coding[1].code"),
            &json!("CodeableConcept.coding[1].code"),
        ],
        "{response}"
    );
}

/// A code an inline value set does not have, and its code system does not
/// have either: an error for a complete code system, a warning for a
/// fragment, which does not list every code.
async fn assert_inline_miss_reports_an_unknown_code(app: App) {
    let system = "http://example.org/4354/unknown/cs";
    for (content, expected) in [
        ("complete", ("Unknown_Code_in_Version", "error")),
        ("fragment", ("UNKNOWN_CODE_IN_FRAGMENT", "warning")),
    ] {
        let response = app
            .validate(json!([
                coding(system, "z"),
                inline(value_set(
                    "http://example.org/4354/unknown/vs",
                    json!({"include": [{"system": system, "concept": [{"code": "a"}]}]}),
                )),
                supplied(simple(system, content)),
            ]))
            .await;
        assert_eq!(
            value(&response, "result"),
            Some(&json!(false)),
            "{response}"
        );
        let found = issues(&response);
        assert!(
            found
                .iter()
                .any(|(id, severity, ..)| (id.as_str(), severity.as_str()) == expected),
            "{content}: {response}"
        );
    }
}

/// A code of a fragment that a filter of an inline value set does not
/// select: the complete code system may say otherwise, so the code is valid
/// with a warning that names the filter. Of a complete code system, it is
/// not in the value set.
async fn assert_fragment_filter_may_select(app: App) {
    let system = "http://example.org/4354/fragment-filter/cs";
    for (content, code, result) in [
        ("fragment", "b", true),
        // Not in the fragment either.
        ("fragment", "z", true),
        ("complete", "b", false),
    ] {
        let response = app
            .validate(json!([
                coding(system, code),
                inline(value_set(
                    "http://example.org/4354/fragment-filter/vs",
                    json!({"include": [{
                        "system": system,
                        "filter": [{"property": "concept", "op": "is-a", "value": "a"}],
                    }]}),
                )),
                supplied(simple(system, content)),
            ]))
            .await;
        assert_eq!(
            value(&response, "result"),
            Some(&json!(result)),
            "{content}: {response}"
        );
        if result {
            assert_eq!(
                issues(&response),
                [(
                    "VALUESET_FILTER_FRAGMENT".to_string(),
                    "warning".to_string(),
                    "code-comment".to_string(),
                    format!(
                        "The code '{code}' is not selected by the filter 'concept is-a a' in the \
                         CodeSystem '{system}' - note that the code system is labeled as a \
                         fragment, so the filter may select the code in the complete code system"
                    ),
                )],
                "{response}"
            );
        }
    }
}

/// A fragment does not make a code valid that the filter of an inline value
/// set does select and the value set leaves out, or that the stored expansion
/// the answer comes from does not have.
async fn assert_fragment_filter_does_not_undo_an_exclusion(app: App) {
    let system = "http://example.org/4354/fragment-excluded/cs";
    let url = "http://example.org/4354/fragment-excluded/vs";
    let only = |code: &str| {
        value_set(
            &format!("http://example.org/4354/fragment-excluded/only-{code}"),
            json!({"include": [{"system": system, "concept": [{"code": code}]}]}),
        )
    };
    let is_a = |code: &str| json!([{"property": "concept", "op": "is-a", "value": code}]);
    let include = json!({"system": system, "filter": is_a("a")});
    let mut intersected = include.clone();
    intersected["valueSet"] = json!(["http://example.org/4354/fragment-excluded/only-a"]);
    // Its compose cannot be used, for a code system nobody has, so the
    // expansion it carries says what is in it.
    let mut stored = value_set(
        url,
        json!({"include": [
            include.clone(),
            {"system": "http://example.org/4354/fragment-excluded/not-here"},
        ]}),
    );
    stored["expansion"] = json!({
        "identifier": "urn:uuid:5a0f8f0e-0d0e-4f0a-9d5e-2b1f6a3c7e98",
        "timestamp": "2026-12-01T00:00:00Z",
        "total": 1,
        "parameter": [{"name": "used-codesystem", "valueUri": format!("{system}|1.0.0")}],
        "contains": [{"system": system, "version": "1.0.0", "code": "a", "display": "A"}],
    });
    for (case, code, value_set) in [
        (
            "exclude by filter",
            "a1",
            value_set(
                url,
                json!({
                    "include": [include.clone()],
                    "exclude": [{"system": system, "filter": is_a("a1")}],
                }),
            ),
        ),
        (
            "exclude by code",
            "a1",
            value_set(
                url,
                json!({
                    "include": [include.clone()],
                    "exclude": [{"system": system, "concept": [{"code": "a1"}]}],
                }),
            ),
        ),
        (
            "exclude by value set",
            "a1",
            value_set(
                url,
                json!({
                    "include": [include.clone()],
                    "exclude": [{"valueSet": ["http://example.org/4354/fragment-excluded/only-a1"]}],
                }),
            ),
        ),
        (
            "not selected, and excluded",
            "b",
            value_set(
                url,
                json!({
                    "include": [include.clone()],
                    "exclude": [{"system": system, "filter": is_a("b")}],
                }),
            ),
        ),
        (
            "not in the fragment, and excluded",
            "z",
            value_set(
                url,
                json!({
                    "include": [include.clone()],
                    "exclude": [{"system": system, "concept": [{"code": "z"}]}],
                }),
            ),
        ),
        (
            "intersected with a value set",
            "a1",
            value_set(url, json!({"include": [intersected]})),
        ),
        ("stored expansion", "b", stored),
    ] {
        let response = app
            .validate(json!([
                coding(system, code),
                inline(value_set),
                supplied(simple(system, "fragment")),
                supplied(only("a")),
                supplied(only("a1")),
            ]))
            .await;
        assert_eq!(
            value(&response, "result"),
            Some(&json!(false)),
            "{case}: {response}"
        );
        assert!(
            !message_ids(&response).contains(&"VALUESET_FILTER_FRAGMENT".to_string()),
            "{case}: {response}"
        );
    }
}

/// A CodeableConcept none of whose codings is in an inline value set, with a
/// coding of a code system this server does not have: the unknown code
/// system is reported, as the cause when the value set takes codes of it
/// that only the code system can tell.
async fn assert_inline_codeable_concept_miss_reports_an_unknown_system(app: App) {
    let system = "http://example.org/4354/cc-unknown/cs";
    let unknown = "http://example.org/4354/cc-unknown/not-here";
    let include = json!({"system": system, "concept": [{"code": "a"}]});
    for (case, includes, parameter) in [
        ("not included", json!([include.clone()]), "x-unknown-system"),
        (
            "listed, without the code",
            json!([include.clone(), {"system": unknown, "concept": [{"code": "y"}]}]),
            "x-unknown-system",
        ),
        (
            "included whole",
            json!([include.clone(), {"system": unknown}]),
            "x-caused-by-unknown-system",
        ),
    ] {
        let response = app
            .validate(json!([
                {"name": "codeableConcept", "valueCodeableConcept": {"coding": [
                    {"system": system, "code": "b"},
                    {"system": unknown, "code": "x"},
                ]}},
                inline(value_set(
                    "http://example.org/4354/cc-unknown/vs",
                    json!({"include": includes}),
                )),
                supplied(simple(system, "complete")),
            ]))
            .await;
        assert_eq!(
            value(&response, "result"),
            Some(&json!(false)),
            "{case}: {response}"
        );
        for name in ["x-unknown-system", "x-caused-by-unknown-system"] {
            assert_eq!(
                value(&response, name),
                (name == parameter).then_some(&json!(unknown)),
                "{case}: {response}"
            );
        }
        let ids = message_ids(&response);
        assert!(
            ids.contains(&"UNKNOWN_CODESYSTEM".to_string()),
            "{case}: {response}"
        );
        assert_eq!(
            ids.contains(&"TX_GENERAL_CC_ERROR_MESSAGE".to_string()),
            parameter == "x-unknown-system",
            "{case}: {response}"
        );
    }
}

/// A stored expansion that does not have the code: the answer names the
/// highest version of the code system the request supplies.
async fn assert_stored_expansion_miss_names_the_highest_supplied_version(app: App) {
    let system = "http://example.org/4354/stored/cs";
    let value_set = json!({
        "resourceType": "ValueSet",
        "url": "http://example.org/4354/stored/vs",
        "version": "1.0.0",
        "status": "active",
        "expansion": {
            "identifier": "urn:uuid:5a0f8f0e-0d0e-4f0a-9d5e-2b1f6a3c7e99",
            "timestamp": "2026-12-01T00:00:00Z",
            "total": 1,
            "parameter": [{"name": "used-codesystem", "valueUri": format!("{system}|1.0.0")}],
            "contains": [{"system": system, "version": "1.0.0", "code": "a", "display": "A"}],
        },
    });
    let response = app
        .validate(json!([
            coding(system, "b"),
            inline(value_set),
            supplied(code_system(
                system,
                "1.0.0",
                "complete",
                json!([{"code": "a", "display": "A"}, {"code": "b", "display": "B"}]),
            )),
            supplied(code_system(
                system,
                "2.0.0",
                "complete",
                json!([{"code": "b", "display": "B"}]),
            )),
        ]))
        .await;
    assert_eq!(
        value(&response, "result"),
        Some(&json!(false)),
        "{response}"
    );
    assert_eq!(
        value(&response, "version"),
        Some(&json!("2.0.0")),
        "{response}"
    );
}

// ── displays ─────────────────────────────────────────────────────────────────

/// A display for a code that has no display and no designation.
async fn assert_no_display_and_no_designation(app: App) {
    let system = "http://example.org/4354/no-display/cs";
    let response = app
        .validate(json!([
            {"name": "coding", "valueCoding": {"system": system, "code": "a", "display": "Name"}},
            inline(value_set(
                "http://example.org/4354/no-display/vs",
                json!({"include": [{"system": system}]}),
            )),
            supplied(code_system(system, "1.0.0", "complete", json!([{"code": "a"}]))),
        ]))
        .await;
    assert_eq!(
        value(&response, "result"),
        Some(&json!(false)),
        "{response}"
    );
    assert_eq!(
        issues(&response),
        [(
            "NO_KNOWN_DISPLAY_NONE".to_string(),
            "error".to_string(),
            "invalid-display".to_string(),
            format!(
                "Wrong Display Name 'Name' for {system}#a. There is no known display for this \
                 code, and it has no designations"
            ),
        )],
        "{response}"
    );
}

/// `displayLanguage` matches a designation of the same language or of a
/// form of it: `fi` serves `fi-FI`, and does not serve `fil` (Filipino).
async fn assert_display_language_matches_by_language_tag(app: App) {
    let system = "http://example.org/4354/language/cs";
    let mut cs = code_system(
        system,
        "1.0.0",
        "complete",
        json!([{"code": "2", "display": "Two",
                "designation": [{"language": "fi", "value": "Kaksi"}]}]),
    );
    cs["language"] = json!("en");
    let request = |language: &str| {
        json!([
            {"name": "coding", "valueCoding": {"system": system, "code": "2", "display": "Kaksi"}},
            {"name": "displayLanguage", "valueCode": language},
            inline(value_set(
                "http://example.org/4354/language/vs",
                json!({"include": [{"system": system}]}),
            )),
            supplied(cs.clone()),
        ])
    };
    let response = app.validate(request("fi-FI")).await;
    assert_eq!(value(&response, "result"), Some(&json!(true)), "{response}");
    assert_eq!(issues(&response), [], "{response}");

    // A weight is not part of the tag, and `*` accepts any language.
    for language in ["fi;q=0.8", "*", "de, *;q=0.1"] {
        let response = app.validate(request(language)).await;
        assert_eq!(
            value(&response, "result"),
            Some(&json!(true)),
            "{language}: {response}"
        );
        assert_eq!(issues(&response), [], "{language}: {response}");
    }

    let response = app.validate(request("fil")).await;
    assert_eq!(
        value(&response, "result"),
        Some(&json!(false)),
        "{response}"
    );
    assert_eq!(
        message_ids(&response),
        ["NO_VALID_DISPLAY_FOUND_NONE_FOR_LANG_ERR"],
        "{response}"
    );
}

// ── a code system this server does not have ──────────────────────────────────

/// A stored value set that lists the codes it takes of a code system this
/// server does not have answers for a code it does not list: the code is not
/// in it, and the unknown code system is not the cause. A listed code in
/// another case only the code system can settle.
async fn assert_enumerated_unknown_system_answers_by_itself(app: App) {
    let system = "http://example.org/4354/not-available/cs";
    let url = "http://example.org/4354/not-available/vs";
    let mut vs = value_set(
        url,
        json!({"include": [{"system": system, "concept": [{"code": "code1"}, {"code": "code2"}]}]}),
    );
    vs["id"] = json!("not-available-4354");
    app.import(json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": [{"resource": vs}],
    }))
    .await;
    let request = |code: &str| json!([{"name": "url", "valueUri": url}, coding(system, code)]);

    let response = app.validate(request("code99")).await;
    assert_eq!(
        value(&response, "result"),
        Some(&json!(false)),
        "{response}"
    );
    assert_eq!(
        value(&response, "x-unknown-system"),
        Some(&json!(system)),
        "{response}"
    );
    assert_eq!(
        value(&response, "x-caused-by-unknown-system"),
        None,
        "{response}"
    );
    let kinds: Vec<String> = issues(&response).into_iter().map(|i| i.2).collect();
    assert!(kinds.contains(&"not-in-vs".to_string()), "{response}");

    let response = app.validate(request("CODE1")).await;
    assert_eq!(
        value(&response, "result"),
        Some(&json!(false)),
        "{response}"
    );
    assert_eq!(
        value(&response, "x-caused-by-unknown-system"),
        Some(&json!(system)),
        "{response}"
    );
    assert_eq!(
        issues(&response),
        [(
            "UNKNOWN_CODESYSTEM_CASE".to_string(),
            "error".to_string(),
            "not-found".to_string(),
            format!(
                "A definition for CodeSystem '{system}' could not be found, so it is not known \
                 whether the code 'CODE1' is the code 'code1' that the value set '{url}|1.0.0' \
                 lists"
            ),
        )],
        "{response}"
    );
}

macro_rules! on_both_stores {
    ($($contract:ident => $sqlite:ident, $postgres:ident;)*) => {$(
        #[cfg(feature = "sqlite")]
        #[tokio::test]
        async fn $sqlite() {
            $contract(App::Sqlite(common::TestApp::with_resource_store())).await;
        }

        #[cfg(feature = "postgres")]
        #[tokio::test(flavor = "multi_thread")]
        async fn $postgres() {
            $contract(App::Postgres(common::TestAppPg::new_isolated().await)).await;
        }
    )*};
}

on_both_stores! {
    assert_inline_miss_names_the_value_set_version => inline_miss_names_the_value_set_version_sqlite, inline_miss_names_the_value_set_version_postgres;
    assert_inline_imports_from_tx_resource => inline_imports_from_tx_resource_sqlite, inline_imports_from_tx_resource_postgres;
    assert_inline_codeable_concept_miss => inline_codeable_concept_miss_sqlite, inline_codeable_concept_miss_postgres;
    assert_inline_miss_reports_an_unknown_code => inline_miss_reports_an_unknown_code_sqlite, inline_miss_reports_an_unknown_code_postgres;
    assert_fragment_filter_may_select => fragment_filter_may_select_sqlite, fragment_filter_may_select_postgres;
    assert_fragment_filter_does_not_undo_an_exclusion => fragment_filter_does_not_undo_an_exclusion_sqlite, fragment_filter_does_not_undo_an_exclusion_postgres;
    assert_inline_codeable_concept_miss_reports_an_unknown_system => inline_codeable_concept_miss_reports_an_unknown_system_sqlite, inline_codeable_concept_miss_reports_an_unknown_system_postgres;
    assert_stored_expansion_miss_names_the_highest_supplied_version => stored_expansion_miss_names_the_highest_supplied_version_sqlite, stored_expansion_miss_names_the_highest_supplied_version_postgres;
    assert_no_display_and_no_designation => no_display_and_no_designation_sqlite, no_display_and_no_designation_postgres;
    assert_display_language_matches_by_language_tag => display_language_matches_by_language_tag_sqlite, display_language_matches_by_language_tag_postgres;
    assert_enumerated_unknown_system_answers_by_itself => enumerated_unknown_system_answers_by_itself_sqlite, enumerated_unknown_system_answers_by_itself_postgres;
}
