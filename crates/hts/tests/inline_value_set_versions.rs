//! `ValueSet/$validate-code` against a value set sent inline (`valueSet`)
//! applies the version rules of the path for a stored value set (#4266): the
//! version of the code, `system-version`, `force-system-version` and
//! `check-system-version`. And a value set that pins a code system version
//! nobody has, in includes that list other codes, does not make that version
//! the cause of a miss (#4354, `validation-include-unknown-twice-bad`). Both
//! through the same HTTP contract on both stores.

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
    async fn validate(&self, entries: Value) -> Value {
        let body = json!({"resourceType": "Parameters", "parameter": entries}).to_string();
        let (status, response) = match self {
            #[cfg(feature = "sqlite")]
            Self::Sqlite(app) => app.post_fhir("/ValueSet/$validate-code", body).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(app) => app.post_fhir("/ValueSet/$validate-code", body).await,
        };
        assert_eq!(status, StatusCode::OK, "{response}");
        response
    }

    async fn import(&self, resources: Vec<Value>) {
        let entries: Vec<Value> = resources
            .into_iter()
            .map(|resource| json!({"resource": resource}))
            .collect();
        let bundle =
            json!({"resourceType": "Bundle", "type": "collection", "entry": entries}).to_string();
        match self {
            #[cfg(feature = "sqlite")]
            Self::Sqlite(app) => app.import_bundle_ok(&bundle).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(app) => app.import_bundle_ok(&bundle).await,
        };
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

/// The message id of each issue, in order.
fn message_ids(response: &Value) -> Vec<String> {
    value(response, "issues")
        .and_then(|outcome| outcome["issue"].as_array())
        .into_iter()
        .flatten()
        .map(|issue| {
            issue["extension"][0]["valueString"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .collect()
}

/// What an answer says: `result`, `version`, the unknown systems and the
/// message id of each issue.
fn verdict(response: &Value) -> (Value, Value, Value, Value, Vec<String>) {
    let get = |name: &str| value(response, name).cloned().unwrap_or(Value::Null);
    (
        get("result"),
        get("version"),
        get("x-caused-by-unknown-system"),
        get("x-unknown-system"),
        message_ids(response),
    )
}

fn code_system(url: &str, version: &str, codes: &[&str]) -> Value {
    let concepts: Vec<Value> = codes
        .iter()
        .map(|code| json!({"code": code, "display": format!("{code} in {version}")}))
        .collect();
    json!({
        "resourceType": "CodeSystem",
        "id": format!("cs-4266-{}", version.replace('.', "-")),
        "url": url,
        "version": version,
        "status": "active",
        "caseSensitive": true,
        "content": "complete",
        "concept": concepts,
    })
}

fn value_set(url: &str, compose: Value) -> Value {
    json!({
        "resourceType": "ValueSet",
        "id": "vs-4266",
        "url": url,
        "version": "1.0.0",
        "status": "active",
        "compose": compose,
    })
}

fn coding(system: &str, code: &str, version: Option<&str>) -> Value {
    let mut coding = json!({"system": system, "code": code});
    if let Some(version) = version {
        coding["version"] = json!(version);
    }
    json!({"name": "coding", "valueCoding": coding})
}

fn canonical(name: &str, value: &str) -> Value {
    json!({"name": name, "valueCanonical": value})
}

// ── the version rules, inline as stored (#4266) ─────────────────────────────

/// Each request shape of #4266 gets the same answer against the value set
/// sent inline as against the same value set stored and named by `url`.
async fn assert_inline_answers_as_stored(app: App) {
    let system = "http://example.org/4266/cs";
    let url = "http://example.org/4266/vs";
    let vs = value_set(url, json!({"include": [{"system": system}]}));
    app.import(vec![
        code_system(system, "1.0.0", &["c1"]),
        code_system(system, "2.0.0", &["c1", "c2"]),
        vs.clone(),
    ])
    .await;

    let shapes: Vec<(&str, Vec<Value>)> = vec![
        (
            "coding version not loaded",
            vec![coding(system, "c1", Some("9.9.9"))],
        ),
        (
            "system-version not loaded",
            vec![
                coding(system, "c1", None),
                canonical("system-version", &format!("{system}|9.9.9")),
            ],
        ),
        (
            "force-system-version",
            vec![
                coding(system, "c1", None),
                canonical("force-system-version", &format!("{system}|1.0.0")),
            ],
        ),
        (
            "check-system-version",
            vec![
                coding(system, "c1", None),
                canonical("check-system-version", &format!("{system}|9.9.9")),
            ],
        ),
        (
            "coding version loaded",
            vec![coding(system, "c1", Some("1.0.0"))],
        ),
        (
            "code not in the version named",
            vec![coding(system, "c2", Some("9.9.9"))],
        ),
    ];
    for (shape, rest) in shapes {
        let mut by_url = vec![json!({"name": "url", "valueUri": url})];
        by_url.extend(rest.iter().cloned());
        let mut inline = vec![json!({"name": "valueSet", "resource": vs})];
        inline.extend(rest);
        let stored = app.validate(Value::Array(by_url)).await;
        let sent = app.validate(Value::Array(inline)).await;
        assert_eq!(
            verdict(&sent),
            verdict(&stored),
            "{shape}\ninline: {sent}\nstored: {stored}"
        );
    }

    // What #4266 reported as answered `result=true` inline.
    let sent = app
        .validate(json!([
            {"name": "valueSet", "resource": vs},
            coding(system, "c1", Some("9.9.9")),
        ]))
        .await;
    assert_eq!(value(&sent, "result"), Some(&json!(false)), "{sent}");
    assert_eq!(
        value(&sent, "x-caused-by-unknown-system"),
        Some(&json!(format!("{system}|9.9.9"))),
        "{sent}"
    );
    let forced = app
        .validate(json!([
            {"name": "valueSet", "resource": vs},
            coding(system, "c1", None),
            canonical("force-system-version", &format!("{system}|1.0.0")),
        ]))
        .await;
    assert_eq!(value(&forced, "version"), Some(&json!("1.0.0")), "{forced}");
    assert_eq!(
        value(&forced, "display"),
        Some(&json!("c1 in 1.0.0")),
        "{forced}"
    );
}

/// The IG's `version/coding-vbb-vsnn-*` shapes: the code system comes with
/// the request (`tx-resource`) in 2.0.0, the coding names 3.0.0.
async fn assert_supplied_code_system_unknown_version(app: App) {
    let system = "http://example.org/4266/supplied/cs";
    let vs = json!({
        "resourceType": "ValueSet",
        "url": "http://example.org/4266/supplied/vs",
        "version": "1.0.0",
        "status": "active",
        "compose": {"include": [{"system": system}]},
    });
    let request = |code: &str| {
        json!([
            {"name": "valueSet", "resource": vs},
            coding(system, code, Some("3.0.0")),
            {"name": "tx-resource", "resource": code_system(system, "2.0.0", &["a"])},
        ])
    };

    // The code is in 2.0.0: whether it is in 3.0.0 cannot be said.
    let known = app.validate(request("a")).await;
    assert_eq!(
        verdict(&known),
        (
            json!(false),
            json!("2.0.0"),
            json!(format!("{system}|3.0.0")),
            Value::Null,
            vec![
                "UNKNOWN_CODESYSTEM_VERSION".to_string(),
                "VALUESET_VALUE_MISMATCH_DEFAULT".to_string(),
            ],
        ),
        "{known}"
    );

    // The code is not in 2.0.0 either: not in the value set, and 3.0.0 is
    // reported beside it.
    let unknown = app.validate(request("z")).await;
    let (result, _, caused_by, unknown_system, ids) = verdict(&unknown);
    assert_eq!(result, json!(false), "{unknown}");
    assert_eq!(caused_by, Value::Null, "{unknown}");
    assert_eq!(
        unknown_system,
        json!(format!("{system}|3.0.0")),
        "{unknown}"
    );
    assert_eq!(
        ids,
        [
            "None_of_the_provided_codes_are_in_the_value_set_one",
            "Unknown_Code_in_Version",
            "UNKNOWN_CODESYSTEM_VERSION",
            "VALUESET_VALUE_MISMATCH_DEFAULT",
        ],
        "{unknown}"
    );

    // The same as a CodeableConcept.
    let cc = app
        .validate(json!([
            {"name": "valueSet", "resource": vs},
            {"name": "codeableConcept", "valueCodeableConcept": {"coding": [
                {"system": system, "code": "z", "version": "3.0.0"},
            ]}},
            {"name": "tx-resource", "resource": code_system(system, "2.0.0", &["a"])},
        ]))
        .await;
    let (result, _, caused_by, unknown_system, ids) = verdict(&cc);
    assert_eq!(result, json!(false), "{cc}");
    assert_eq!(caused_by, Value::Null, "{cc}");
    assert_eq!(unknown_system, json!(format!("{system}|3.0.0")), "{cc}");
    assert_eq!(
        ids,
        [
            "TX_GENERAL_CC_ERROR_MESSAGE",
            "Unknown_Code_in_Version",
            "UNKNOWN_CODESYSTEM_VERSION",
            "None_of_the_provided_codes_are_in_the_value_set_one",
            "VALUESET_VALUE_MISMATCH_DEFAULT",
        ],
        "{cc}"
    );
}

// ── unknown pins that list other codes (#4354) ───────────────────────────────

/// Two includes of a version nobody has, each listing codes, and one of the
/// code system: a code in neither list is not in the value set, whatever
/// that version holds. The version is reported once, not as the cause.
async fn assert_unknown_pins_listing_other_codes(app: App) {
    let system = "http://example.org/4354/twice/cs";
    let url = "http://example.org/4354/twice/vs";
    app.import(vec![
        code_system(system, "0.1.0", &["code1", "code2"]),
        value_set(
            url,
            json!({"include": [
                {"system": system, "version": "9.9.9", "concept": [{"code": "code1"}]},
                {"system": system, "version": "9.9.9", "concept": [{"code": "code2"}]},
                {"system": system},
            ]}),
        ),
    ])
    .await;
    let request = |code: &str| {
        json!([
            {"name": "url", "valueUri": url},
            coding(system, code, None),
        ])
    };

    let response = app.validate(request("code99")).await;
    assert_eq!(
        verdict(&response),
        (
            json!(false),
            Value::Null,
            Value::Null,
            json!(format!("{system}|9.9.9")),
            vec![
                "None_of_the_provided_codes_are_in_the_value_set_one".to_string(),
                "Unknown_Code_in_Version".to_string(),
                "UNKNOWN_CODESYSTEM_VERSION".to_string(),
            ],
        ),
        "{response}"
    );

    // A code the third include has is in the value set.
    let response = app.validate(request("code1")).await;
    assert_eq!(value(&response, "result"), Some(&json!(true)), "{response}");
}

/// An include of the unknown version that takes all of the code system may
/// hold the code: that version stays the cause.
async fn assert_unknown_pin_of_all_codes_stays_the_cause(app: App) {
    let system = "http://example.org/4354/first-bad/cs";
    let url = "http://example.org/4354/first-bad/vs";
    app.import(vec![
        code_system(system, "0.1.0", &["code1"]),
        value_set(
            url,
            json!({"include": [
                {"system": system, "version": "9.9.9"},
                {"system": system},
            ]}),
        ),
    ])
    .await;
    let response = app
        .validate(json!([
            {"name": "url", "valueUri": url},
            coding(system, "code99", None),
        ]))
        .await;
    assert_eq!(
        value(&response, "result"),
        Some(&json!(false)),
        "{response}"
    );
    assert_eq!(
        value(&response, "x-caused-by-unknown-system"),
        Some(&json!(format!("{system}|9.9.9"))),
        "{response}"
    );
    assert_eq!(value(&response, "x-unknown-system"), None, "{response}");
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
    assert_inline_answers_as_stored => inline_answers_as_stored_sqlite, inline_answers_as_stored_postgres;
    assert_supplied_code_system_unknown_version => supplied_code_system_unknown_version_sqlite, supplied_code_system_unknown_version_postgres;
    assert_unknown_pins_listing_other_codes => unknown_pins_listing_other_codes_sqlite, unknown_pins_listing_other_codes_postgres;
    assert_unknown_pin_of_all_codes_stays_the_cause => unknown_pin_of_all_codes_stays_the_cause_sqlite, unknown_pin_of_all_codes_stays_the_cause_postgres;
}
