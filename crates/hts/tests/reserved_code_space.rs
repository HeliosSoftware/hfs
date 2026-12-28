//! Codes in a code space a code system reserves for users to define their
//! own codes (`codesystem-reservedCodeSpace`), through the same HTTP contract
//! on both stores (#4138).
//!
//! * A code in a reserved code space is a valid code of its code system,
//!   whether or not anything defines it. A code in no space, that the code
//!   system does not define, is unknown as before.
//! * Its display is the one a supplement in use gives it, or else the
//!   default display of the space ("User-assigned" unless the space names
//!   one), which is a placeholder: no display is wrong for it.
//! * A supplement marked global defines the code as the code system would (a
//!   different display is an error); a supplement the request refers to
//!   gives it a display that is not the only correct one (a warning).
//! * A value set holds the code when it includes all of the code system or
//!   lists the code. A filter never selects it.
//! * An expansion lists the reserved codes the value set lists, and is
//!   unclosed when the value set holds reserved codes it does not list.

mod common;

use axum::http::StatusCode;
use serde_json::{Value, json};

const RESERVED: &str = "http://hl7.org/fhir/StructureDefinition/codesystem-reservedCodeSpace";
const GLOBAL: &str = "http://hl7.org/fhir/StructureDefinition/codesystem-supplement-global";
const UNCLOSED: &str = "http://hl7.org/fhir/StructureDefinition/valueset-unclosed";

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
}

fn parameters(entries: Value) -> Value {
    json!({"resourceType": "Parameters", "parameter": entries})
}

fn bundle(resources: Vec<Value>) -> Value {
    json!({
        "resourceType": "Bundle", "type": "collection",
        "entry": resources.into_iter().map(|r| json!({"resource": r})).collect::<Vec<_>>()
    })
}

/// The values of the top-level parameters called `name`.
fn values<'a>(response: &'a Value, name: &str) -> Vec<&'a Value> {
    response["parameter"]
        .as_array()
        .unwrap_or_else(|| panic!("not a Parameters resource: {response}"))
        .iter()
        .filter(|p| p["name"] == name)
        .filter_map(|p| {
            p.as_object()?
                .iter()
                .find(|(key, _)| key.starts_with("value"))
                .map(|(_, value)| value)
        })
        .collect()
}

fn value<'a>(response: &'a Value, name: &str) -> &'a Value {
    let found = values(response, name);
    assert_eq!(found.len(), 1, "one `{name}` expected in {response}");
    found[0]
}

/// `(severity, tx-issue-type, message id)` of every issue of a
/// `$validate-code` answer.
fn issues(response: &Value) -> Vec<(String, String, String)> {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
    response["parameter"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| p["name"] == "issues")
        .flat_map(|p| {
            p["resource"]["issue"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .map(|issue| {
            (
                text(&issue["severity"]),
                text(&issue["details"]["coding"][0]["code"]),
                text(&issue["extension"][0]["valueString"]),
            )
        })
        .collect()
}

/// `code display` of every entry of an expansion, sorted.
fn entries(response: &Value) -> Vec<String> {
    let mut found: Vec<String> = response["expansion"]["contains"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|entry| {
            format!(
                "{} {}",
                entry["code"].as_str().unwrap_or_default(),
                entry["display"].as_str().unwrap_or_default()
            )
        })
        .collect();
    found.sort();
    found
}

fn is_unclosed(response: &Value) -> bool {
    response["expansion"]["extension"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|ext| ext["url"] == UNCLOSED && ext["valueBoolean"] == true)
}

/// The canonicals of one contract. PostgreSQL apps share a database, so every
/// contract has its own.
struct Canonicals {
    root: String,
}

impl Canonicals {
    fn new() -> Self {
        Self {
            root: format!("http://example.org/reserved/{}", uuid::Uuid::new_v4()),
        }
    }

    fn url(&self, name: &str) -> String {
        format!("{}/{name}", self.root)
    }
}

fn space(pattern: &str, default_display: Option<&str>) -> Value {
    let mut parts = vec![json!({"url": "reservedCodeSpace", "valueString": pattern})];
    if let Some(display) = default_display {
        parts.push(json!({"url": "default-display", "valueString": display}));
    }
    json!({"url": RESERVED, "extension": parts})
}

/// A code system that defines `A1` and `A2`, and reserves the codes that
/// start with `X` and, with a default display of their own, with `Z`.
fn code_system(url: &str) -> Value {
    json!({
        "resourceType": "CodeSystem", "url": url, "version": "1.0.0",
        "name": "ReservedTest", "status": "active", "content": "complete",
        "language": "en", "caseSensitive": true,
        "extension": [space("X.+", None), space("Z.+", Some("Local Code"))],
        "concept": [
            {"code": "A1", "display": "Code A1"},
            {"code": "A2", "display": "Code A2"}
        ]
    })
}

fn supplement(url: &str, base: &str, global: bool, concepts: Value) -> Value {
    let mut cs = json!({
        "resourceType": "CodeSystem", "url": url, "version": "1.0.0",
        "status": "active", "content": "supplement",
        "supplements": format!("{base}|1.0.0"), "language": "en",
        "concept": concepts
    });
    if global {
        cs["extension"] = json!([{"url": GLOBAL, "valueBoolean": true}]);
    }
    cs
}

fn value_set(url: &str, compose: Value) -> Value {
    json!({
        "resourceType": "ValueSet", "url": url, "version": "1.0.0",
        "status": "active", "compose": compose
    })
}

/// The code system, a global supplement that defines `XG1` and a supplement
/// that defines `XL1` and is used only when a request refers to it.
struct Fixture {
    system: String,
    local: String,
    names: Canonicals,
}

async fn fixture(app: &App) -> Fixture {
    let names = Canonicals::new();
    let system = names.url("cs");
    let global = names.url("global");
    let local = names.url("local");
    app.import(bundle(vec![
        code_system(&system),
        supplement(
            &global,
            &system,
            true,
            json!([{"code": "XG1", "display": "Global Code One"}]),
        ),
        supplement(
            &local,
            &system,
            false,
            json!([{"code": "XL1", "display": "Local Code One"}]),
        ),
    ]))
    .await;
    Fixture {
        system,
        local,
        names,
    }
}

async fn lookup(
    app: &App,
    mut entries: Vec<Value>,
    system: &str,
    code: &str,
) -> (StatusCode, Value) {
    entries.push(json!({"name": "system", "valueUri": system}));
    entries.push(json!({"name": "code", "valueCode": code}));
    app.post("/CodeSystem/$lookup", parameters(json!(entries)))
        .await
}

// ── $lookup ──────────────────────────────────────────────────────────────────

async fn assert_lookup_contract(app: App) {
    let Fixture { system, local, .. } = fixture(&app).await;
    let use_local = || vec![json!({"name": "useSupplement", "valueCanonical": local})];

    // A code nothing defines has the default display of its space.
    for (code, display) in [("X99", "User-assigned"), ("Z1", "Local Code")] {
        let (status, response) = lookup(&app, vec![], &system, code).await;
        assert_eq!(status, StatusCode::OK, "{code}: {response}");
        assert_eq!(value(&response, "display"), display, "{code}");
        assert_eq!(value(&response, "name"), "ReservedTest");
        assert_eq!(value(&response, "version"), "1.0.0");
        let inactive = response["parameter"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| p["name"] == "property")
            .find(|p| p["part"][0]["valueCode"] == "inactive")
            .unwrap_or_else(|| panic!("an inactive property: {response}"));
        assert_eq!(inactive["part"][1]["valueBoolean"], false, "{code}");
        // The global supplement says nothing about the code.
        assert!(values(&response, "used-supplement").is_empty(), "{code}");
        // The second time comes from the cache, and is the same answer.
        let (status, again) = lookup(&app, vec![], &system, code).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(value(&again, "display"), display, "{code}");
    }

    // A global supplement defines the code for every request.
    let (status, response) = lookup(&app, vec![], &system, "XG1").await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(value(&response, "display"), "Global Code One");
    assert_eq!(values(&response, "used-supplement").len(), 1, "{response}");

    // Another supplement only for a request that refers to it.
    let (status, response) = lookup(&app, vec![], &system, "XL1").await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(value(&response, "display"), "User-assigned");
    let (status, response) = lookup(&app, use_local(), &system, "XL1").await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(value(&response, "display"), "Local Code One");

    // A named property that the code does not have is left out; the display
    // is still the answer.
    let property = vec![json!({"name": "property", "valueCode": "parent"})];
    let (status, response) = lookup(&app, property, &system, "X99").await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(value(&response, "display"), "User-assigned");
    assert!(
        !response["parameter"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "property"),
        "{response}"
    );

    // A pattern is matched against all of the code, and a code in no space
    // is unknown as before. `X` alone is not `X.+`.
    for code in ["B1", "X", "AX1", "a1"] {
        let (status, response) = lookup(&app, vec![], &system, code).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{code}: {response}");
    }
    // Another version of the code system than the stored one.
    let version = vec![json!({"name": "version", "valueString": "9.9.9"})];
    let (status, response) = lookup(&app, version, &system, "X99").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{response}");
}

// ── CodeSystem/$validate-code ────────────────────────────────────────────────

async fn validate_cs(app: &App, mut entries: Vec<Value>, system: &str, code: &str) -> Value {
    entries.push(json!({"name": "url", "valueUri": system}));
    entries.push(json!({"name": "code", "valueCode": code}));
    app.post_ok("/CodeSystem/$validate-code", parameters(json!(entries)))
        .await
}

fn display(text: &str) -> Value {
    json!({"name": "display", "valueString": text})
}

async fn assert_code_system_validation_contract(app: App) {
    let Fixture { system, local, .. } = fixture(&app).await;
    let use_local = || json!({"name": "useSupplement", "valueCanonical": local});
    let lenient = || json!({"name": "lenient-display-validation", "valueBoolean": true});

    // Valid, with the default display of the space.
    for (code, shown) in [("X99", "User-assigned"), ("Z1", "Local Code")] {
        let response = validate_cs(&app, vec![], &system, code).await;
        assert_eq!(value(&response, "result"), true, "{code}: {response}");
        assert_eq!(value(&response, "display"), shown, "{code}");
        assert_eq!(value(&response, "version"), "1.0.0", "{code}");
        assert!(issues(&response).is_empty(), "{code}: {response}");
        assert!(
            values(&response, "message").is_empty(),
            "{code}: {response}"
        );
        assert!(
            values(&response, "inactive").is_empty(),
            "{code}: {response}"
        );
    }

    // The default display is a placeholder: another one is not wrong, and
    // the answer says why it was not checked.
    for extra in [
        vec![],
        vec![json!({"name": "displayLanguage", "valueCode": "de"})],
    ] {
        let mut entries = vec![display("My own code")];
        entries.extend(extra);
        let response = validate_cs(&app, entries, &system, "X99").await;
        assert_eq!(value(&response, "result"), true, "{response}");
        assert_eq!(value(&response, "display"), "User-assigned");
        assert_eq!(
            issues(&response),
            [(
                "information".to_string(),
                "invalid-display".to_string(),
                "Display_Name_Not_Fixed_use_Supplement".to_string()
            )],
            "{response}"
        );
    }
    let response = validate_cs(&app, vec![display("User-assigned")], &system, "X99").await;
    assert_eq!(value(&response, "result"), true, "{response}");
    assert!(issues(&response).is_empty(), "{response}");

    // A global supplement defines the code as the code system would.
    let response = validate_cs(&app, vec![], &system, "XG1").await;
    assert_eq!(value(&response, "result"), true, "{response}");
    assert_eq!(value(&response, "display"), "Global Code One");
    let response = validate_cs(&app, vec![display("Global Code One")], &system, "XG1").await;
    assert_eq!(value(&response, "result"), true, "{response}");
    assert!(issues(&response).is_empty(), "{response}");
    let response = validate_cs(&app, vec![display("Other")], &system, "XG1").await;
    assert_eq!(value(&response, "result"), false, "{response}");
    assert_eq!(value(&response, "display"), "Global Code One");
    assert_eq!(
        issues(&response),
        [(
            "error".to_string(),
            "invalid-display".to_string(),
            "Display_Name_for__should_be_one_of__instead_of".to_string()
        )],
        "{response}"
    );
    let message = value(&response, "message").as_str().unwrap();
    assert!(
        message.contains("'Other'") && message.contains("Global Code One"),
        "{message}"
    );
    let response = validate_cs(&app, vec![display("Other"), lenient()], &system, "XG1").await;
    assert_eq!(value(&response, "result"), true, "{response}");
    assert_eq!(issues(&response)[0].0, "warning", "{response}");

    // A supplement the request refers to gives a display that is not the
    // only correct one.
    let response = validate_cs(&app, vec![use_local()], &system, "XL1").await;
    assert_eq!(value(&response, "result"), true, "{response}");
    assert_eq!(value(&response, "display"), "Local Code One");
    let entries = vec![use_local(), display("Local Code One")];
    let response = validate_cs(&app, entries, &system, "XL1").await;
    assert_eq!(value(&response, "result"), true, "{response}");
    assert!(issues(&response).is_empty(), "{response}");
    let response = validate_cs(&app, vec![use_local(), display("Other")], &system, "XL1").await;
    assert_eq!(value(&response, "result"), true, "{response}");
    assert_eq!(value(&response, "display"), "Local Code One");
    assert_eq!(
        issues(&response),
        [(
            "warning".to_string(),
            "invalid-display".to_string(),
            "Display_Name_for__should_be_one_of__instead_of".to_string()
        )],
        "{response}"
    );
    // Without the reference nothing defines the code.
    let response = validate_cs(&app, vec![], &system, "XL1").await;
    assert_eq!(value(&response, "result"), true, "{response}");
    assert_eq!(value(&response, "display"), "User-assigned");

    // The other input forms.
    let coding = |code: &str, shown: Option<&str>| {
        let mut coding = json!({"system": system, "code": code});
        if let Some(shown) = shown {
            coding["display"] = json!(shown);
        }
        coding
    };
    let response = app
        .post_ok(
            "/CodeSystem/$validate-code",
            parameters(json!([{"name": "coding", "valueCoding": coding("X99", Some("Mine"))}])),
        )
        .await;
    assert_eq!(value(&response, "result"), true, "{response}");
    assert_eq!(value(&response, "display"), "User-assigned");
    assert_eq!(issues(&response)[0].0, "information", "{response}");
    for (code, shown, result, severities) in [
        ("X99", None, true, vec![]),
        ("X99", Some("Mine"), true, vec!["information"]),
        ("XG1", Some("Global Code One"), true, vec![]),
        ("XG1", Some("Other"), false, vec!["error"]),
    ] {
        let response = app
            .post_ok(
                "/CodeSystem/$validate-code",
                parameters(json!([
                    {"name": "url", "valueUri": system},
                    {"name": "codeableConcept",
                     "valueCodeableConcept": {"coding": [coding(code, shown)]}}
                ])),
            )
            .await;
        assert_eq!(
            value(&response, "result"),
            result,
            "{code} {shown:?}: {response}"
        );
        let found: Vec<String> = issues(&response).into_iter().map(|i| i.0).collect();
        assert_eq!(found, severities, "{code} {shown:?}: {response}");
    }

    // A code in no reserved space is unknown, as before.
    for code in ["B1", "X", "AX1"] {
        let response = validate_cs(&app, vec![], &system, code).await;
        assert_eq!(value(&response, "result"), false, "{code}: {response}");
        assert!(
            issues(&response).iter().any(|i| i.1 == "invalid-code"),
            "{code}: {response}"
        );
    }
    // A code the code system defines is not looked at.
    let response = validate_cs(&app, vec![display("Other")], &system, "A1").await;
    assert_eq!(value(&response, "result"), false, "{response}");
}

// ── ValueSet/$validate-code ──────────────────────────────────────────────────

async fn assert_value_set_validation_contract(app: App) {
    let Fixture { system, names, .. } = fixture(&app).await;
    let include = |extra: Value| {
        let mut include = json!({"system": system});
        for (key, value) in extra.as_object().unwrap() {
            include[key] = value.clone();
        }
        include
    };
    let all = names.url("vs-all");
    let listed = names.url("vs-listed");
    let filtered = names.url("vs-filtered");
    let concept_in = names.url("vs-concept-in");
    let without = names.url("vs-without");
    let importing = names.url("vs-importing");
    let narrowed = names.url("vs-narrowed");
    let dangling = names.url("vs-dangling");
    app.import(bundle(vec![
        value_set(&all, json!({"include": [include(json!({}))]})),
        value_set(
            &listed,
            json!({"include": [include(json!({"concept": [{"code": "A1"}, {"code": "X99"}]}))]}),
        ),
        value_set(
            &filtered,
            json!({"include": [include(json!({"filter": [
                {"property": "code", "op": "regex", "value": "X.*"}]}))]}),
        ),
        value_set(
            &concept_in,
            json!({"include": [include(json!({"filter": [
                {"property": "concept", "op": "in", "value": "A1,X99"}]}))]}),
        ),
        value_set(
            &without,
            json!({
                "include": [include(json!({}))],
                "exclude": [include(json!({"concept": [{"code": "X99"}]}))]
            }),
        ),
        value_set(&importing, json!({"include": [{"valueSet": [all]}]})),
        value_set(
            &narrowed,
            json!({"include": [{"system": system, "valueSet": [listed]}]}),
        ),
        value_set(
            &dangling,
            json!({"include": [include(json!({})), {"valueSet": [names.url("vs-gone")]}]}),
        ),
    ]))
    .await;

    let validate = |url: &str, code: &str, shown: Option<&str>| {
        let mut coding = json!({"system": system, "code": code});
        if let Some(shown) = shown {
            coding["display"] = json!(shown);
        }
        app.post_ok(
            "/ValueSet/$validate-code",
            parameters(json!([
                {"name": "url", "valueUri": url},
                {"name": "coding", "valueCoding": coding}
            ])),
        )
    };
    let assert_member = |response: &Value, shown: &str| {
        assert_eq!(value(response, "result"), true, "{response}");
        assert_eq!(value(response, "display"), shown, "{response}");
        assert!(issues(response).is_empty(), "{response}");
    };
    // Not in the value set, and not an unknown code.
    let assert_not_member = |response: &Value| {
        assert_eq!(value(response, "result"), false, "{response}");
        let found = issues(response);
        assert_eq!(found.len(), 1, "{response}");
        assert_eq!(
            (found[0].0.as_str(), found[0].1.as_str()),
            ("error", "not-in-vs"),
            "{response}"
        );
    };

    // All of the code system holds every reserved code, defined or not.
    assert_member(&validate(&all, "X99", None).await, "User-assigned");
    assert_member(&validate(&all, "Z7", None).await, "Local Code");
    assert_member(&validate(&all, "XG1", None).await, "Global Code One");
    assert_member(&validate(&importing, "X99", None).await, "User-assigned");
    // A list holds the reserved codes it lists.
    assert_member(&validate(&listed, "X99", None).await, "User-assigned");
    assert_not_member(&validate(&listed, "X98", None).await);
    assert_member(&validate(&narrowed, "X99", None).await, "User-assigned");
    assert_not_member(&validate(&narrowed, "X98", None).await);
    // A filter never selects a reserved code, whatever it says.
    assert_not_member(&validate(&filtered, "X99", None).await);
    assert_not_member(&validate(&concept_in, "X99", None).await);
    // An exclude takes a listed code away, and no other.
    assert_not_member(&validate(&without, "X99", None).await);
    assert_member(&validate(&without, "X98", None).await, "User-assigned");

    // The display is judged as for the code system.
    let response = validate(&all, "X99", Some("Mine")).await;
    assert_eq!(value(&response, "result"), true, "{response}");
    assert_eq!(
        issues(&response),
        [(
            "information".to_string(),
            "invalid-display".to_string(),
            "Display_Name_Not_Fixed_use_Supplement".to_string()
        )],
        "{response}"
    );
    let response = validate(&all, "XG1", Some("Other")).await;
    assert_eq!(value(&response, "result"), false, "{response}");
    assert_eq!(issues(&response)[0].1, "invalid-display", "{response}");

    // The other input forms.
    let response = app
        .post_ok(
            "/ValueSet/$validate-code",
            parameters(json!([
                {"name": "url", "valueUri": listed},
                {"name": "system", "valueUri": system},
                {"name": "code", "valueCode": "X99"}
            ])),
        )
        .await;
    assert_member(&response, "User-assigned");
    for (url, code, result) in [
        (&listed, "X99", true),
        (&listed, "X98", false),
        (&all, "Z7", true),
    ] {
        let response = app
            .post_ok(
                "/ValueSet/$validate-code",
                parameters(json!([
                    {"name": "url", "valueUri": url},
                    {"name": "codeableConcept", "valueCodeableConcept": {
                        "coding": [{"system": system, "code": code}]}}
                ])),
            )
            .await;
        assert_eq!(
            value(&response, "result"),
            result,
            "{url} {code}: {response}"
        );
        assert!(
            !issues(&response).iter().any(|i| i.1 == "invalid-code"),
            "{url} {code}: {response}"
        );
    }

    // A value set the request supplies, which is answered from its expansion.
    let inline = |compose: Value, code: &str, shown: Option<&str>| {
        let mut coding = json!({"system": system, "code": code});
        if let Some(shown) = shown {
            coding["display"] = json!(shown);
        }
        app.post_ok(
            "/ValueSet/$validate-code",
            parameters(json!([
                {"name": "valueSet", "resource": {
                    "resourceType": "ValueSet", "status": "active", "compose": compose}},
                {"name": "coding", "valueCoding": coding}
            ])),
        )
    };
    let whole = json!({"include": [include(json!({}))]});
    let list = json!({"include": [include(json!({"concept": [{"code": "A1"}, {"code": "X99"}]}))]});
    let regex = json!({"include": [include(json!({"filter": [
        {"property": "code", "op": "regex", "value": "X.*"}]}))]});
    assert_member(&inline(whole.clone(), "X99", None).await, "User-assigned");
    assert_member(&inline(whole.clone(), "XG1", None).await, "Global Code One");
    assert_member(&inline(list.clone(), "X99", None).await, "User-assigned");
    for (compose, code) in [(&list, "X98"), (&regex, "X99")] {
        let response = inline(compose.clone(), code, None).await;
        assert_eq!(value(&response, "result"), false, "{code}: {response}");
        assert!(
            !issues(&response).iter().any(|i| i.1 == "invalid-code"),
            "{code}: {response}"
        );
    }
    let response = inline(whole.clone(), "X99", Some("Mine")).await;
    assert_eq!(value(&response, "result"), true, "{response}");
    assert_eq!(issues(&response)[0].0, "information", "{response}");
    let response = inline(whole, "XG1", Some("Other")).await;
    assert_eq!(value(&response, "result"), false, "{response}");
    assert_eq!(issues(&response)[0].1, "invalid-display", "{response}");

    // A code in no reserved space is unknown, as before.
    let response = validate(&all, "B1", None).await;
    assert_eq!(value(&response, "result"), false, "{response}");
    assert!(
        issues(&response).iter().any(|i| i.1 == "invalid-code"),
        "{response}"
    );
    // A value set that imports one the server does not have is not answered
    // from what is known of it.
    let (_, response) = app
        .post(
            "/ValueSet/$validate-code",
            parameters(json!([
                {"name": "url", "valueUri": dangling},
                {"name": "coding", "valueCoding": {"system": system, "code": "X99"}}
            ])),
        )
        .await;
    assert_ne!(values(&response, "result"), [&json!(true)], "{response}");
}

// ── $expand ──────────────────────────────────────────────────────────────────

async fn assert_expansion_contract(app: App) {
    let Fixture {
        system,
        local,
        names,
    } = fixture(&app).await;
    let all = names.url("vs-all");
    let listed = names.url("vs-listed");
    let filtered = names.url("vs-filtered");
    let importing = names.url("vs-importing");
    let without = names.url("vs-without");
    let only_reserved = names.url("vs-only-reserved");
    app.import(bundle(vec![
        value_set(&all, json!({"include": [{"system": system}]})),
        value_set(
            &listed,
            json!({"include": [{"system": system, "concept": [
                {"code": "A1"}, {"code": "X99"}, {"code": "XG1"}, {"code": "XL1"},
                {"code": "Z7"}, {"code": "X99"}, {"code": "B1"}]}]}),
        ),
        value_set(
            &filtered,
            json!({"include": [{"system": system, "filter": [
                {"property": "code", "op": "regex", "value": "(A|X).*"}]}]}),
        ),
        value_set(&importing, json!({"include": [{"valueSet": [listed]}]})),
        value_set(
            &without,
            json!({
                "include": [{"valueSet": [listed]}],
                "exclude": [{"system": system, "concept": [{"code": "X99"}, {"code": "A1"}]}]
            }),
        ),
        value_set(
            &only_reserved,
            json!({"include": [{"system": system, "concept": [{"code": "X1"}, {"code": "X2"}]}]}),
        ),
    ]))
    .await;
    let expand = |url: &str, extra: Vec<Value>| {
        let mut entries = vec![json!({"name": "url", "valueUri": url})];
        entries.extend(extra);
        app.post_ok("/ValueSet/$expand", parameters(json!(entries)))
    };
    let used_supplements = |response: &Value| -> usize {
        response["expansion"]["parameter"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|p| p["name"] == "used-supplement")
            .count()
    };

    // The reserved codes a value set lists are in its expansion, each once,
    // with the display a supplement in use gives them or the default one. A
    // listed code that is in no space and not defined is left out as before.
    let response = expand(&listed, vec![]).await;
    assert_eq!(
        entries(&response),
        [
            "A1 Code A1",
            "X99 User-assigned",
            "XG1 Global Code One",
            "XL1 User-assigned",
            "Z7 Local Code"
        ],
        "{response}"
    );
    assert_eq!(response["expansion"]["total"], 5, "{response}");
    // Every code it holds is listed: the expansion is closed.
    assert!(!is_unclosed(&response), "{response}");
    assert_eq!(used_supplements(&response), 1, "{response}");
    let use_local = json!({"name": "useSupplement", "valueCanonical": local});
    let response = expand(&listed, vec![use_local]).await;
    assert!(
        entries(&response).contains(&"XL1 Local Code One".to_string()),
        "{response}"
    );
    assert_eq!(used_supplements(&response), 2, "{response}");

    // Through an import, and less what an exclude lists.
    let response = expand(&importing, vec![]).await;
    assert_eq!(entries(&response).len(), 5, "{response}");
    let response = expand(&without, vec![]).await;
    assert_eq!(
        entries(&response),
        ["XG1 Global Code One", "XL1 User-assigned", "Z7 Local Code"],
        "{response}"
    );

    // All of the code system holds reserved codes nobody can list: the
    // expansion has the codes the code system defines, and is not closed.
    let response = expand(&all, vec![]).await;
    assert_eq!(
        entries(&response),
        ["A1 Code A1", "A2 Code A2"],
        "{response}"
    );
    assert!(is_unclosed(&response), "{response}");

    // A filter selects no reserved code, so its expansion is closed.
    let response = expand(&filtered, vec![]).await;
    assert_eq!(
        entries(&response),
        ["A1 Code A1", "A2 Code A2"],
        "{response}"
    );
    assert!(!is_unclosed(&response), "{response}");

    // Pages: the reserved codes follow the others, and count in the total.
    let page = |offset: u32, count: u32| {
        expand(
            &listed,
            vec![
                json!({"name": "offset", "valueInteger": offset}),
                json!({"name": "count", "valueInteger": count}),
            ],
        )
    };
    let mut paged: Vec<String> = Vec::new();
    for offset in [0, 2, 4, 6] {
        let response = page(offset, 2).await;
        assert_eq!(response["expansion"]["total"], 5, "{offset}: {response}");
        let found = entries(&response);
        assert!(found.len() <= 2, "{offset}: {response}");
        paged.extend(found);
    }
    paged.sort();
    assert_eq!(paged, entries(&expand(&listed, vec![]).await));
    let response = page(0, 0).await;
    assert_eq!(response["expansion"]["total"], 5, "{response}");
    assert!(entries(&response).is_empty(), "{response}");
    // A value set of reserved codes only.
    let response = expand(&only_reserved, vec![]).await;
    assert_eq!(
        entries(&response),
        ["X1 User-assigned", "X2 User-assigned"],
        "{response}"
    );

    // The text filter looks at the code and the display.
    let filter = |text: &str| {
        expand(
            &listed,
            vec![json!({"name": "filter", "valueString": text})],
        )
    };
    assert_eq!(entries(&filter("global").await), ["XG1 Global Code One"]);
    assert_eq!(
        entries(&filter("user").await),
        ["X99 User-assigned", "XL1 User-assigned"]
    );

    // An inline value set.
    let response = app
        .post_ok(
            "/ValueSet/$expand",
            parameters(json!([{"name": "valueSet", "resource": {
                "resourceType": "ValueSet", "status": "active",
                "compose": {"include": [{"system": system, "concept": [
                    {"code": "A2"}, {"code": "Z1"}]}]}
            }}])),
        )
        .await;
    assert_eq!(
        entries(&response),
        ["A2 Code A2", "Z1 Local Code"],
        "{response}"
    );
}

// ── A page is a page of the expansion ───────────────────────────────────────

/// `offset` and `count` cut pages out of the expansion an unpaged request
/// gets, whichever request comes first. (A page asked for before anything
/// else was once built from the codes as the value set lists them, and the
/// reserved codes were then added a second time.)
async fn assert_paged_expansion_contract(app: App) {
    let Fixture { system, names, .. } = fixture(&app).await;
    let listing = |codes: &[&str]| {
        json!({"include": [{"system": system, "concept":
            codes.iter().map(|code| json!({"code": code})).collect::<Vec<_>>()}]})
    };
    let expand = |url: &str, extra: Vec<Value>| {
        let mut entries = vec![json!({"name": "url", "valueUri": url})];
        entries.extend(extra);
        app.post_ok("/ValueSet/$expand", parameters(json!(entries)))
    };
    let page = |url: &str, offset: u32, count: u32| {
        expand(
            url,
            vec![
                json!({"name": "offset", "valueInteger": offset}),
                json!({"name": "count", "valueInteger": count}),
            ],
        )
    };
    let in_order = |response: &Value| -> Vec<String> {
        response["expansion"]["contains"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|entry| {
                format!(
                    "{} {}",
                    entry["code"].as_str().unwrap_or_default(),
                    entry["display"].as_str().unwrap_or_default()
                )
            })
            .collect()
    };

    // A defined code, two reserved ones, one that is neither (`Y1`), and a
    // reserved code a global supplement defines. Each value set is new, so
    // its first request is the paged one.
    let cases: [(&str, &[&str], &[&str]); 3] = [
        (
            "mixed",
            &["A1", "X1", "X2", "Y1", "XG1"],
            &[
                "A1 Code A1",
                "X1 User-assigned",
                "X2 User-assigned",
                "XG1 Global Code One",
            ],
        ),
        (
            "only-reserved",
            &["X1", "X2"],
            &["X1 User-assigned", "X2 User-assigned"],
        ),
        ("only-defined", &["A2", "A1"], &["A1 Code A1", "A2 Code A2"]),
    ];
    for (name, codes, expected) in cases {
        // One page that holds everything, as the first request.
        let whole = names.url(&format!("vs-page-whole-{name}"));
        app.import(bundle(vec![value_set(&whole, listing(codes))]))
            .await;
        let first = page(&whole, 0, 10).await;
        assert_eq!(entries(&first), expected, "{name}: {first}");
        assert_eq!(
            first["expansion"]["total"],
            expected.len(),
            "{name}: {first}"
        );
        let unpaged = expand(&whole, vec![]).await;
        assert_eq!(in_order(&first), in_order(&unpaged), "{name}");
        assert_eq!(
            unpaged["expansion"]["total"],
            expected.len(),
            "{name}: {unpaged}"
        );
        // The same page again, now that the expansion has been made.
        assert_eq!(
            in_order(&page(&whole, 0, 10).await),
            in_order(&unpaged),
            "{name}"
        );

        // Pages of one, as the first requests: together they are the
        // expansion, in its order, each code once.
        let single = names.url(&format!("vs-page-single-{name}"));
        app.import(bundle(vec![value_set(&single, listing(codes))]))
            .await;
        let mut paged: Vec<String> = Vec::new();
        for offset in 0..expected.len() as u32 + 2 {
            let response = page(&single, offset, 1).await;
            assert_eq!(
                response["expansion"]["total"],
                expected.len(),
                "{name} offset {offset}: {response}"
            );
            let found = in_order(&response);
            assert!(found.len() <= 1, "{name} offset {offset}: {response}");
            paged.extend(found);
        }
        assert_eq!(paged, in_order(&expand(&single, vec![]).await), "{name}");
    }

    // A code system that reserves nothing is not affected: the page of its
    // value set is still the codes of the list.
    let plain = names.url("plain-cs");
    let mut without = code_system(&plain);
    without.as_object_mut().unwrap().remove("extension");
    let plain_vs = names.url("vs-page-plain");
    app.import(bundle(vec![
        without,
        value_set(
            &plain_vs,
            json!({"include": [{"system": plain, "concept": [{"code": "A1"}, {"code": "A2"}]}]}),
        ),
    ]))
    .await;
    let response = page(&plain_vs, 0, 10).await;
    assert_eq!(
        entries(&response),
        ["A1 Code A1", "A2 Code A2"],
        "{response}"
    );
    assert_eq!(response["expansion"]["total"], 2, "{response}");
}

// ── An expansion with a text filter ─────────────────────────────────────────

/// A text `filter` is answered by its own route on SQLite, which lists the
/// codes as the compose writes them. The first request for each value set
/// here is the filtered one, so nothing is remembered of it yet.
async fn assert_filtered_expansion_contract(app: App) {
    let Fixture { system, names, .. } = fixture(&app).await;
    let listing = |codes: &[&str]| {
        json!({"include": [{"system": system, "concept":
            codes.iter().map(|code| json!({"code": code})).collect::<Vec<_>>()}]})
    };
    let filter = |text: &str| json!({"name": "filter", "valueString": text});
    let check = |response: Value, expected: &[&str], what: &str| {
        assert_eq!(entries(&response), expected, "{what}: {response}");
        assert_eq!(
            response["expansion"]["total"],
            expected.len(),
            "{what}: {response}"
        );
    };
    let reserved = ["X1 User-assigned", "X2 User-assigned"];
    let mixed = ["A1", "X1", "X2", "Q9"];

    // By the code and by the display, a short filter and a long one.
    for (at, text) in ["X", "user", "X1"].into_iter().enumerate() {
        let expected = if text == "X1" {
            &reserved[..1]
        } else {
            &reserved[..]
        };

        let stored = names.url(&format!("vs-filter-stored-{at}"));
        app.import(bundle(vec![value_set(&stored, listing(&mixed))]))
            .await;
        let by_url = || {
            app.post_ok(
                "/ValueSet/$expand",
                parameters(json!([{"name": "url", "valueUri": stored}, filter(text)])),
            )
        };
        check(by_url().await, expected, &format!("stored, {text}"));
        // With a page size, and again once the expansion has been made.
        let paged = app
            .post_ok(
                "/ValueSet/$expand",
                parameters(json!([
                    {"name": "url", "valueUri": stored},
                    filter(text),
                    {"name": "count", "valueInteger": 10}
                ])),
            )
            .await;
        check(paged, expected, &format!("stored and paged, {text}"));
        app.post_ok(
            "/ValueSet/$expand",
            parameters(json!([{"name": "url", "valueUri": stored}])),
        )
        .await;
        check(by_url().await, expected, &format!("stored, again, {text}"));

        let inline = json!({
            "resourceType": "ValueSet",
            "url": names.url(&format!("vs-filter-inline-{at}")),
            "status": "active",
            "compose": listing(&mixed)
        });
        let response = app
            .post_ok(
                "/ValueSet/$expand",
                parameters(json!([{"name": "valueSet", "resource": inline}, filter(text)])),
            )
            .await;
        check(response, expected, &format!("inline, {text}"));

        let passed = names.url(&format!("vs-filter-tx-{at}"));
        let response = app
            .post_ok(
                "/ValueSet/$expand",
                parameters(json!([
                    {"name": "url", "valueUri": passed},
                    {"name": "tx-resource", "resource": value_set(&passed, listing(&mixed))},
                    filter(text)
                ])),
            )
            .await;
        check(response, expected, &format!("tx-resource, {text}"));
    }

    // A value set that lists reserved codes only, before and after an
    // expansion without a filter.
    let only = names.url("vs-filter-only-reserved");
    app.import(bundle(vec![value_set(&only, listing(&["X1", "X2"]))]))
        .await;
    for round in 0..2 {
        let response = app
            .post_ok(
                "/ValueSet/$expand",
                parameters(json!([{"name": "url", "valueUri": only}, filter("X")])),
            )
            .await;
        check(
            response,
            &reserved,
            &format!("only reserved, round {round}"),
        );
        app.post_ok(
            "/ValueSet/$expand",
            parameters(json!([{"name": "url", "valueUri": only}])),
        )
        .await;
    }

    // A filter that matches a defined code only, and one that matches none.
    let stored = names.url("vs-filter-defined");
    app.import(bundle(vec![value_set(&stored, listing(&mixed))]))
        .await;
    for (text, expected) in [("A1", &["A1 Code A1"][..]), ("zzz", &[][..])] {
        let response = app
            .post_ok(
                "/ValueSet/$expand",
                parameters(json!([{"name": "url", "valueUri": stored}, filter(text)])),
            )
            .await;
        check(response, expected, text);
    }
}

// ── How many listed codes an expansion matches ──────────────────────────────

/// The listed codes of a code system that reserves code spaces are matched
/// against them, in a space or not, and an expansion matches 20,000 at most.
/// A code system that reserves nothing has no such limit.
async fn assert_matched_codes_contract(app: App) {
    let Fixture { system, names, .. } = fixture(&app).await;
    let plain = names.url("plain-cs-many");
    let mut without = code_system(&plain);
    without.as_object_mut().unwrap().remove("extension");
    app.import(bundle(vec![without])).await;

    // Codes in no space (`Q…`), with one reserved code and one defined code.
    let expand = |system: &str, listed: usize| {
        let mut concepts: Vec<Value> = vec![json!({"code": "A1"}), json!({"code": "X1"})];
        concepts.extend((concepts.len()..listed).map(|at| json!({"code": format!("Q{at}")})));
        app.post(
            "/ValueSet/$expand",
            parameters(json!([{"name": "valueSet", "resource": {
                "resourceType": "ValueSet", "status": "active",
                "compose": {"include": [{"system": system, "concept": concepts}]}}}])),
        )
    };

    let (status, response) = expand(&system, 20_000).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(
        entries(&response),
        ["A1 Code A1", "X1 User-assigned"],
        "{response}"
    );

    let (status, response) = expand(&system, 20_001).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{response}");
    assert_eq!(response["issue"][0]["code"], "too-costly", "{response}");

    let (status, response) = expand(&plain, 20_001).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(entries(&response), ["A1 Code A1"], "{response}");
}

// ── Two versions of a code system, one of which reserves the space ──────────

/// Version 1 reserves `X.+`, version 2 defines `X1`. A value set that lists
/// `X1` and `A1` of each holds four codes: the defined `X1` of version 2 is
/// not the reserved `X1` of version 1.
async fn assert_two_versions_contract(app: App) {
    let names = Canonicals::new();
    let system = names.url("mv");
    let mut first = code_system(&system);
    first["version"] = json!("1");
    first["concept"] = json!([{"code": "A1", "display": "A1 v1"}]);
    let mut second = code_system(&system);
    second["version"] = json!("2");
    second.as_object_mut().unwrap().remove("extension");
    second["concept"] = json!([
        {"code": "A1", "display": "A1 v2"},
        {"code": "X1", "display": "Defined X1 v2"}
    ]);
    app.import(bundle(vec![first, second])).await;
    let compose = json!({"include": [
        {"system": system, "version": "1", "concept": [{"code": "X1"}, {"code": "A1"}]},
        {"system": system, "version": "2", "concept": [{"code": "X1"}, {"code": "A1"}]}
    ]});
    // `code display|version` in the order of the answer.
    let listed = |response: &Value, versions: bool| -> Vec<String> {
        response["expansion"]["contains"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|entry| {
                let text = |name: &str| entry[name].as_str().unwrap_or_default().to_string();
                if versions {
                    format!("{} {}|{}", text("code"), text("display"), text("version"))
                } else {
                    format!("{} {}", text("code"), text("display"))
                }
            })
            .collect()
    };
    let sorted = |mut entries: Vec<String>| {
        entries.sort();
        entries
    };
    let all = [
        "A1 A1 v1|1",
        "A1 A1 v2|2",
        "X1 Defined X1 v2|2",
        "X1 User-assigned|1",
    ];
    let with_x = ["X1 Defined X1 v2|2", "X1 User-assigned|1"];

    // Each form is asked for with a value set of its own, so that the first
    // request for it is the one under test.
    let mut made = 0;
    let mut source = |stored: bool| -> (Vec<Value>, Option<Value>) {
        made += 1;
        let url = names.url(&format!("vs-mv-{made}"));
        if stored {
            (
                vec![json!({"name": "url", "valueUri": url})],
                Some(value_set(&url, compose.clone())),
            )
        } else {
            (
                vec![json!({"name": "valueSet", "resource": {
                    "resourceType": "ValueSet", "url": url, "status": "active",
                    "compose": compose.clone()}})],
                None,
            )
        }
    };
    for stored in [true, false] {
        for (filter, expected) in [(None, &all[..]), (Some("X"), &with_x[..])] {
            let what = format!("stored {stored}, filter {filter:?}");
            let mut fresh = async || {
                let (mut entries, resource) = source(stored);
                if let Some(resource) = resource {
                    app.import(bundle(vec![resource])).await;
                }
                if let Some(text) = filter {
                    entries.push(json!({"name": "filter", "valueString": text}));
                }
                entries
            };
            let ask = |mut entries: Vec<Value>, paging: Option<(usize, usize)>| {
                if let Some((offset, count)) = paging {
                    entries.push(json!({"name": "offset", "valueInteger": offset}));
                    entries.push(json!({"name": "count", "valueInteger": count}));
                }
                app.post_ok("/ValueSet/$expand", parameters(json!(entries)))
            };

            // The whole expansion, as the first request.
            let whole_source = fresh().await;
            let whole = ask(whole_source.clone(), None).await;
            assert_eq!(sorted(listed(&whole, true)), expected, "{what}: {whole}");
            assert_eq!(whole["expansion"]["total"], expected.len(), "{what}");
            let order = listed(&whole, false);
            assert_eq!(order.last().unwrap(), "X1 User-assigned", "{what}: {whole}");

            // One page that holds all of it, as the first request.
            let response = ask(fresh().await, Some((0, 10))).await;
            assert_eq!(
                sorted(listed(&response, true)),
                expected,
                "{what}: {response}"
            );
            assert_eq!(
                listed(&response, false).last(),
                order.last(),
                "{what}: {response}"
            );
            assert_eq!(response["expansion"]["total"], expected.len(), "{what}");

            // Pages of one, two and three, the first of them the first
            // request; then the same pages of the value set expanded above.
            for size in 1..=3usize {
                for entries in [fresh().await, whole_source.clone()] {
                    let mut paged: Vec<String> = Vec::new();
                    for offset in (0..expected.len() + size).step_by(size) {
                        let response = ask(entries.clone(), Some((offset, size))).await;
                        assert_eq!(
                            response["expansion"]["total"],
                            expected.len(),
                            "{what}, pages of {size}, offset {offset}: {response}"
                        );
                        let found = listed(&response, false);
                        let left = expected.len().saturating_sub(offset).min(size);
                        assert_eq!(
                            found.len(),
                            left,
                            "{what}, pages of {size}, offset {offset}: {response}"
                        );
                        paged.extend(found);
                    }
                    // The codes the code systems define come first, in the
                    // order of the store's route (which is not the same for
                    // every route when two versions are expanded); the
                    // reserved code follows them.
                    assert_eq!(paged.last(), order.last(), "{what}, pages of {size}");
                    assert_eq!(
                        sorted(paged),
                        sorted(order.clone()),
                        "{what}, pages of {size}"
                    );
                }
            }
        }
    }
}

// ── The codings of a CodeableConcept, in any order ──────────────────────────

async fn assert_codeable_concept_order_contract(app: App) {
    let Fixture { system, names, .. } = fixture(&app).await;
    let all = names.url("vs-cc-all");
    let listed = names.url("vs-cc-listed");
    app.import(bundle(vec![
        value_set(&all, json!({"include": [{"system": system}]})),
        value_set(
            &listed,
            json!({"include": [{"system": system, "concept": [{"code": "A1"}, {"code": "X1"}]}]}),
        ),
    ]))
    .await;
    let validate = |url: &str, codes: &[&str]| {
        let codings: Vec<Value> = codes
            .iter()
            .map(|code| json!({"system": system, "code": code}))
            .collect();
        app.post_ok(
            "/ValueSet/$validate-code",
            parameters(json!([
                {"name": "url", "valueUri": url},
                {"name": "codeableConcept", "valueCodeableConcept": {"coding": codings}}
            ])),
        )
    };
    let unknown = |response: &Value| issues(response).iter().any(|i| i.1 == "invalid-code");

    // Every coding is a code of the code system and in the value set: the
    // answer does not depend on which comes first.
    for codes in [
        &["A1", "X1"][..],
        &["X1", "A1"],
        &["X1", "X2"],
        &["X2", "X1"],
        &["X1"],
        &["A1", "X1", "A2", "Z9"],
        &["Z9", "A2", "X1", "A1"],
    ] {
        let response = validate(&all, codes).await;
        assert_eq!(value(&response, "result"), true, "{codes:?}: {response}");
        assert!(!unknown(&response), "{codes:?}: {response}");
    }
    // A reserved code the value set does not list, next to one it has: the
    // concept is in the value set, and the other coding is a note, not an
    // unknown code. In either order.
    for codes in [
        &["A1", "X9"][..],
        &["X9", "A1"],
        &["X1", "X9"],
        &["X9", "X1"],
    ] {
        let response = validate(&listed, codes).await;
        assert_eq!(value(&response, "result"), true, "{codes:?}: {response}");
        assert!(!unknown(&response), "{codes:?}: {response}");
    }
    // A code in no reserved space is unknown wherever it stands, as before.
    for codes in [
        &["A1", "B1"][..],
        &["B1", "A1"],
        &["X1", "B1"],
        &["B1", "X1"],
    ] {
        let response = validate(&all, codes).await;
        assert_eq!(value(&response, "result"), false, "{codes:?}: {response}");
        assert!(unknown(&response), "{codes:?}: {response}");
    }
    // Many reserved codings that the value set does not have.
    let many: Vec<String> = (0..40).map(|i| format!("X9-{i}")).collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    let response = validate(&listed, &many).await;
    assert_eq!(value(&response, "result"), false, "{response}");
    assert!(!unknown(&response), "{response}");
}

// ── Limits ───────────────────────────────────────────────────────────────────

/// A code is matched against the code spaces only up to 128 bytes, which is
/// what bounds the cost of a match: a longer code is in no space, for every
/// operation, with the costliest pattern there is as with a plain one.
async fn assert_limits_contract(app: App) {
    let names = Canonicals::new();
    let system = names.url("cs");
    let mut costly = code_system(&system);
    costly["extension"] = json!([space("[ab]*a[ab]{0,2000}", None), space("X.+", None)]);
    let listed = names.url("vs-long");
    let at_limit = format!("X{}", "a".repeat(127));
    let past_limit = format!("X{}", "a".repeat(128));
    // More codes than are matched in one go, most of them past the limit.
    let mut codes: Vec<String> = (0..60).map(|i| format!("{past_limit}{i}")).collect();
    codes.push(at_limit.clone());
    codes.push("A1".to_string());
    app.import(bundle(vec![
        costly,
        value_set(
            &listed,
            json!({"include": [{"system": system, "concept":
                codes.iter().map(|code| json!({"code": code})).collect::<Vec<_>>()}]}),
        ),
    ]))
    .await;
    for (code, valid) in [
        (&at_limit, true),
        (&past_limit, false),
        (&"a".repeat(128), true),
        (&"a".repeat(129), false),
    ] {
        let response = app
            .post_ok(
                "/CodeSystem/$validate-code",
                parameters(json!([
                    {"name": "url", "valueUri": system},
                    {"name": "code", "valueCode": code}
                ])),
            )
            .await;
        assert_eq!(
            value(&response, "result"),
            valid,
            "{} bytes: {response}",
            code.len()
        );
        let (status, _) = lookup(&app, vec![], &system, code).await;
        let expected = if valid {
            StatusCode::OK
        } else {
            StatusCode::NOT_FOUND
        };
        assert_eq!(status, expected, "{} bytes", code.len());
    }
    // In an expansion: the one listed code within the limit, and `A1`.
    let response = app
        .post_ok(
            "/ValueSet/$expand",
            parameters(json!([{"name": "url", "valueUri": listed}])),
        )
        .await;
    assert_eq!(response["expansion"]["total"], 2, "{response}");
    let mut found: Vec<&str> = response["expansion"]["contains"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["code"].as_str().unwrap())
        .collect();
    found.sort();
    assert_eq!(found, ["A1", at_limit.as_str()], "{response}");
}

// ── is-not-a on a code system with no hierarchy ──────────────────────────────

/// `version` in the answer for a bare code says which version the code is a
/// code of: a code in a reserved code space has one, a code that is in none
/// does not, unless the request named the version it asked about.
async fn assert_unknown_code_version_contract(app: App) {
    let Fixture { system, .. } = fixture(&app).await;
    let version = || json!({"name": "version", "valueString": "1.0.0"});
    let pin = || json!({"name": "system-version", "valueCanonical": format!("{system}|1.0.0")});

    for code in ["A1", "X1"] {
        let response = validate_cs(&app, vec![], &system, code).await;
        assert_eq!(value(&response, "result"), true, "{code}: {response}");
        assert_eq!(value(&response, "version"), "1.0.0", "{code}: {response}");
    }

    let response = validate_cs(&app, vec![], &system, "Y1").await;
    assert_eq!(value(&response, "result"), false, "{response}");
    assert_eq!(
        issues(&response),
        [(
            "error".to_string(),
            "invalid-code".to_string(),
            "Unknown_Code_in_Version".to_string()
        )],
        "{response}"
    );
    assert!(values(&response, "version").is_empty(), "{response}");
    assert!(
        value(&response, "message")
            .as_str()
            .is_some_and(|message| message.contains("1.0.0")),
        "the message names the version that was looked in: {response}"
    );

    for named in [version(), pin()] {
        let response = validate_cs(&app, vec![named.clone()], &system, "Y1").await;
        assert_eq!(value(&response, "result"), false, "{named}: {response}");
        assert_eq!(value(&response, "version"), "1.0.0", "{named}: {response}");
    }
}

/// `is-not-a` leaves out the code it names and what is below it. In a code
/// system with no hierarchy nothing is below it, and the code itself is
/// still left out. No reserved code is selected either.
async fn assert_is_not_a_contract(app: App) {
    let Fixture { system, names, .. } = fixture(&app).await;
    let url = names.url("vs-is-not-a");
    app.import(bundle(vec![value_set(
        &url,
        json!({"include": [{"system": system, "filter": [
            {"property": "concept", "op": "is-not-a", "value": "A1"}]}]}),
    )]))
    .await;
    let response = app
        .post_ok(
            "/ValueSet/$expand",
            parameters(json!([{"name": "url", "valueUri": url}])),
        )
        .await;
    assert_eq!(entries(&response), ["A2 Code A2"], "{response}");
    assert!(!is_unclosed(&response), "{response}");
    for (code, result) in [("A2", true), ("A1", false), ("X99", false)] {
        let response = app
            .post_ok(
                "/ValueSet/$validate-code",
                parameters(json!([
                    {"name": "url", "valueUri": url},
                    {"name": "coding", "valueCoding": {"system": system, "code": code}}
                ])),
            )
            .await;
        assert_eq!(value(&response, "result"), result, "{code}: {response}");
    }
}

// ── Code systems that change, and that reserve nothing ───────────────────────

async fn assert_definition_contract(app: App) {
    let names = Canonicals::new();
    let system = names.url("cs");
    let plain = names.url("plain");
    let any_case = names.url("any-case");
    let odd = names.url("odd");
    let mut insensitive = code_system(&any_case);
    insensitive["caseSensitive"] = json!(false);
    let mut unusable = code_system(&odd);
    // A pattern that is not a regular expression reserves nothing; the
    // other space of the code system still does.
    unusable["extension"] = json!([space("X(", None), space("Z.+", None)]);
    let mut without = code_system(&plain);
    without.as_object_mut().unwrap().remove("extension");
    app.import(bundle(vec![
        code_system(&system),
        without,
        insensitive,
        unusable,
    ]))
    .await;
    let valid = |system: &str, code: &str| {
        let body = parameters(json!([
            {"name": "url", "valueUri": system},
            {"name": "code", "valueCode": code}
        ]));
        async {
            let response = app.post_ok("/CodeSystem/$validate-code", body).await;
            value(&response, "result").as_bool().unwrap()
        }
    };

    assert!(valid(&system, "X99").await);
    // A code system that reserves nothing has the codes it defines.
    assert!(!valid(&plain, "X99").await);
    let (status, _) = lookup(&app, vec![], &plain, "X99").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // A code system that is not case sensitive reserves in any case.
    assert!(valid(&any_case, "x99").await);
    assert!(!valid(&system, "x99").await);
    // One pattern that cannot be used does not undo the other.
    assert!(!valid(&odd, "X99").await);
    assert!(valid(&odd, "Z1").await);

    // What a code system reserves is read again after a write: the code
    // space goes with the next version of the resource.
    let mut changed = code_system(&system);
    changed["extension"] = json!([space("Z.+", None)]);
    app.import(bundle(vec![changed])).await;
    assert!(!valid(&system, "X99").await);
    assert!(valid(&system, "Z1").await);
    let (status, response) = lookup(&app, vec![], &system, "Z1").await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(value(&response, "display"), "User-assigned");
}

#[cfg(feature = "sqlite")]
mod sqlite {
    use super::*;

    fn app() -> App {
        App::Sqlite(common::TestApp::with_resource_store())
    }

    #[tokio::test]
    async fn lookup() {
        assert_lookup_contract(app()).await;
    }

    #[tokio::test]
    async fn code_system_validation() {
        assert_code_system_validation_contract(app()).await;
    }

    #[tokio::test]
    async fn value_set_validation() {
        assert_value_set_validation_contract(app()).await;
    }

    #[tokio::test]
    async fn expansion() {
        assert_expansion_contract(app()).await;
    }

    #[tokio::test]
    async fn definition() {
        assert_definition_contract(app()).await;
    }

    #[tokio::test]
    async fn is_not_a() {
        assert_is_not_a_contract(app()).await;
    }

    #[tokio::test]
    async fn paged_expansion() {
        assert_paged_expansion_contract(app()).await;
    }

    #[tokio::test]
    async fn codeable_concept_order() {
        assert_codeable_concept_order_contract(app()).await;
    }

    #[tokio::test]
    async fn limits() {
        assert_limits_contract(app()).await;
    }

    #[tokio::test]
    async fn filtered_expansion() {
        assert_filtered_expansion_contract(app()).await;
    }

    #[tokio::test]
    async fn matched_codes() {
        assert_matched_codes_contract(app()).await;
    }

    #[tokio::test]
    async fn two_versions() {
        assert_two_versions_contract(app()).await;
    }

    #[tokio::test]
    async fn unknown_code_version() {
        assert_unknown_code_version_contract(app()).await;
    }
}

#[cfg(feature = "postgres")]
mod postgres {
    use super::*;

    async fn app() -> App {
        App::Postgres(common::TestAppPg::new().await)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn lookup() {
        assert_lookup_contract(app().await).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn code_system_validation() {
        assert_code_system_validation_contract(app().await).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn value_set_validation() {
        assert_value_set_validation_contract(app().await).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn expansion() {
        assert_expansion_contract(app().await).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn definition() {
        assert_definition_contract(app().await).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn is_not_a() {
        assert_is_not_a_contract(app().await).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn paged_expansion() {
        assert_paged_expansion_contract(app().await).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn codeable_concept_order() {
        assert_codeable_concept_order_contract(app().await).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn limits() {
        assert_limits_contract(app().await).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn filtered_expansion() {
        assert_filtered_expansion_contract(app().await).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn matched_codes() {
        assert_matched_codes_contract(app().await).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_versions() {
        assert_two_versions_contract(app().await).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unknown_code_version() {
        assert_unknown_code_version_contract(app().await).await;
    }
}
