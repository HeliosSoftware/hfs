//! Which CodeSystem supplements are in use, through the same HTTP contract on
//! both stores (#4120).
//!
//! * `CodeSystem.supplements` is a canonical: with a version, the supplement
//!   applies to that version of the code system only.
//! * A global supplement (`codesystem-supplement-global` = `true`) is used
//!   whether or not anything refers to it; any other only when referenced.
//! * A display or designation a supplement in use has in the language asked
//!   for is the display, unless the code system has its own.

mod common;

use axum::http::StatusCode;
use serde_json::{Value, json};

enum SupplementApp {
    #[cfg(feature = "sqlite")]
    Sqlite(common::TestApp),
    #[cfg(feature = "postgres")]
    Postgres(common::TestAppPg),
}

impl SupplementApp {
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

const GLOBAL: &str = "http://hl7.org/fhir/StructureDefinition/codesystem-supplement-global";
const SUPPLEMENT_TYPE: &str = "http://hl7.org/fhir/StructureDefinition/codesystem-supplement-type";
const STANDARDS_STATUS: &str =
    "http://hl7.org/fhir/StructureDefinition/structuredefinition-standards-status";

fn parameters(entries: Value) -> Value {
    json!({"resourceType": "Parameters", "parameter": entries})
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

/// The `(language, value, source)` of each designation of a `$lookup`.
fn designations(response: &Value) -> Vec<(String, String, String)> {
    let text = |parts: &[Value], name: &str| -> String {
        parts
            .iter()
            .find(|part| part["name"] == name)
            .and_then(|part| {
                part.as_object()?
                    .iter()
                    .find(|(key, _)| key.starts_with("value"))
                    .and_then(|(_, value)| value.as_str())
            })
            .unwrap_or_default()
            .to_string()
    };
    response["parameter"]
        .as_array()
        .expect("lookup Parameters")
        .iter()
        .filter(|p| p["name"] == "designation")
        .map(|p| {
            let parts = p["part"].as_array().expect("designation parts");
            (
                text(parts, "language"),
                text(parts, "value"),
                text(parts, "source"),
            )
        })
        .collect()
}

fn issue_text(outcome: &Value) -> String {
    outcome["issue"][0]["details"]["text"]
        .as_str()
        .or_else(|| outcome["issue"][0]["diagnostics"].as_str())
        .unwrap_or_default()
        .to_string()
}

/// The `(code, display)` of each entry of an expansion.
fn expansion_displays(response: &Value) -> Vec<(String, String)> {
    response["expansion"]["contains"]
        .as_array()
        .unwrap_or_else(|| panic!("no expansion.contains in {response}"))
        .iter()
        .map(|c| {
            (
                c["code"].as_str().unwrap_or_default().to_string(),
                c["display"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect()
}

fn expansion_parameters<'a>(response: &'a Value, name: &str) -> Vec<&'a str> {
    response["expansion"]["parameter"]
        .as_array()
        .map(|list| {
            list.iter()
                .filter(|p| p["name"] == name)
                .filter_map(|p| p["valueUri"].as_str())
                .collect()
        })
        .unwrap_or_default()
}

async fn assert_supplement_contract(app: SupplementApp) {
    // PostgreSQL apps share a database; each contract uses its own canonicals.
    let root = format!("http://example.org/supplement-use/{}", uuid::Uuid::new_v4());
    let base = format!("{root}/base");
    let value_set = format!("{root}/all");
    let supp_nl = format!("{root}/supp-nl");
    let pack_de = format!("{root}/pack-de");
    let pack_fr_old = format!("{root}/pack-fr-old");
    let supp_any = format!("{root}/supp-any");
    let lang_pack = json!({"url": SUPPLEMENT_TYPE, "valueCode": "lang-pack"});
    let global = json!({"url": GLOBAL, "valueBoolean": true});

    app.import(json!({
        "resourceType": "Bundle", "type": "collection",
        "entry": [
            {"resource": {
                "resourceType": "CodeSystem", "url": base, "version": "1.0.0",
                "name": "Base", "status": "active", "content": "complete",
                "language": "en", "caseSensitive": true,
                "concept": [
                    {"code": "c1", "display": "One"},
                    {"code": "c2", "display": "Two",
                     "designation": [{"language": "de", "value": "Zwei (CS)"}]},
                    {"code": "c3", "display": "Three",
                     "designation": [{"language": "de", "value": "Drei (alt)", "extension": [
                         {"url": STANDARDS_STATUS, "valueCode": "withdrawn"}
                     ]}]}
                ]
            }},
            // Not global, for this version of the code system.
            {"resource": {
                "resourceType": "CodeSystem", "url": supp_nl, "version": "1.0.0",
                "status": "active", "content": "supplement", "language": "en",
                "supplements": format!("{base}|1.0.0"),
                "extension": [lang_pack],
                "concept": [
                    {"code": "c1", "designation": [{"language": "nl", "value": "Een"}]}
                ]
            }},
            // Global, for this version of the code system.
            {"resource": {
                "resourceType": "CodeSystem", "url": pack_de, "version": "1.0.0",
                "status": "active", "content": "supplement",
                "supplements": format!("{base}|1.0.0"),
                "extension": [lang_pack, global],
                "concept": [
                    {"code": "c1", "designation": [{"language": "de", "value": "Eins"}]},
                    {"code": "c2", "designation": [{"language": "de", "value": "Zwei"}]}
                ]
            }},
            // Global, for a version of the code system that is not stored.
            {"resource": {
                "resourceType": "CodeSystem", "url": pack_fr_old, "version": "1.0.0",
                "status": "active", "content": "supplement",
                "supplements": format!("{base}|0.9.0"),
                "extension": [lang_pack, global],
                "concept": [
                    {"code": "c1", "designation": [{"language": "fr", "value": "Un"}]}
                ]
            }},
            // Not global, no language of its own, for every version.
            {"resource": {
                "resourceType": "CodeSystem", "url": supp_any, "version": "1.0.0",
                "status": "active", "content": "supplement",
                "supplements": base,
                "concept": [
                    {"code": "c1", "display": "Uno",
                     "designation": [{"language": "fr", "value": "Premier"}]}
                ]
            }},
            {"resource": {
                "resourceType": "ValueSet", "url": value_set, "version": "1.0.0",
                "status": "active",
                "compose": {"include": [{"system": base}]}
            }}
        ]
    }))
    .await;

    // ── $lookup ──────────────────────────────────────────────────────────────
    // A referenced supplement whose `supplements` canonical has a version.
    let response = app
        .post_ok(
            "/CodeSystem/$lookup",
            parameters(json!([
                {"name": "system", "valueUri": base},
                {"name": "code", "valueCode": "c1"},
                {"name": "useSupplement", "valueCanonical": supp_nl}
            ])),
        )
        .await;
    let found = designations(&response);
    assert!(
        found.contains(&("nl".into(), "Een".into(), format!("{supp_nl}|1.0.0"))),
        "{response}"
    );
    // The global pack contributes its designation without being referenced.
    assert!(
        found.contains(&("de".into(), "Eins".into(), format!("{pack_de}|1.0.0"))),
        "{response}"
    );
    let used: Vec<_> = values(&response, "used-supplement");
    assert!(
        used.contains(&&json!(format!("{supp_nl}|1.0.0"))),
        "{response}"
    );
    assert!(
        used.contains(&&json!(format!("{pack_de}|1.0.0"))),
        "{response}"
    );
    // Not the pack for another version, nor the supplement nobody referred to.
    assert_eq!(used.len(), 2, "{response}");
    assert!(
        !found
            .iter()
            .any(|(_, value, _)| value == "Un" || value == "Uno"),
        "{response}"
    );

    // The global pack's designation is the display in its language.
    let response = app
        .post_ok(
            "/CodeSystem/$lookup",
            parameters(json!([
                {"name": "system", "valueUri": base},
                {"name": "code", "valueCode": "c1"},
                {"name": "displayLanguage", "valueCode": "de"}
            ])),
        )
        .await;
    assert_eq!(value(&response, "display"), "Eins", "{response}");
    assert_eq!(
        values(&response, "used-supplement"),
        vec![&json!(format!("{pack_de}|1.0.0"))],
        "{response}"
    );
    assert!(values(&response, "warning").is_empty(), "{response}");

    // The code system's own designation wins over the pack's, and its own
    // display stays the designation in its own language.
    let response = app
        .post_ok(
            "/CodeSystem/$lookup",
            parameters(json!([
                {"name": "system", "valueUri": base},
                {"name": "code", "valueCode": "c2"},
                {"name": "displayLanguage", "valueCode": "de"}
            ])),
        )
        .await;
    assert_eq!(value(&response, "display"), "Zwei (CS)", "{response}");
    let found = designations(&response);
    assert!(
        found.contains(&("en".into(), "Two".into(), String::new())),
        "{response}"
    );
    assert!(
        found.contains(&("de".into(), "Zwei".into(), format!("{pack_de}|1.0.0"))),
        "{response}"
    );

    // The pack for version 0.9.0 is not used on 1.0.0: no French display, and
    // the response says so.
    let response = app
        .post_ok(
            "/CodeSystem/$lookup",
            parameters(json!([
                {"name": "system", "valueUri": base},
                {"name": "code", "valueCode": "c1"},
                {"name": "displayLanguage", "valueCode": "fr"}
            ])),
        )
        .await;
    assert_eq!(value(&response, "display"), "One", "{response}");
    let warning = value(&response, "warning").as_str().unwrap_or_default();
    assert!(warning.contains("'fr'"), "{response}");
    assert!(
        !values(&response, "used-supplement").contains(&&json!(format!("{pack_fr_old}|1.0.0"))),
        "{response}"
    );

    // Required, it fails the request.
    let (status, outcome) = app
        .post(
            "/CodeSystem/$lookup",
            parameters(json!([
                {"name": "system", "valueUri": base},
                {"name": "code", "valueCode": "c1"},
                {"name": "useSupplement", "valueCanonical": pack_fr_old}
            ])),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{outcome}");
    assert!(issue_text(&outcome).contains(&pack_fr_old), "{outcome}");

    // ── CodeSystem/$validate-code ────────────────────────────────────────────
    let validate = |display: &str, language: &str, supplement: Option<&str>| {
        let mut entries = vec![
            json!({"name": "url", "valueUri": base}),
            json!({"name": "code", "valueCode": "c1"}),
            json!({"name": "display", "valueString": display}),
            json!({"name": "displayLanguage", "valueCode": language}),
        ];
        if let Some(supplement) = supplement {
            entries.push(json!({"name": "useSupplement", "valueCanonical": supplement}));
        }
        parameters(Value::Array(entries))
    };
    // The global pack's display is valid without a reference to the pack.
    let response = app
        .post_ok("/CodeSystem/$validate-code", validate("Eins", "de", None))
        .await;
    assert_eq!(value(&response, "result"), true, "{response}");
    assert_eq!(value(&response, "display"), "Eins", "{response}");
    // A supplement that is not global only counts when it is referenced.
    let response = app
        .post_ok("/CodeSystem/$validate-code", validate("Een", "nl", None))
        .await;
    assert_eq!(value(&response, "result"), false, "{response}");
    let response = app
        .post_ok(
            "/CodeSystem/$validate-code",
            validate("Een", "nl", Some(&supp_nl)),
        )
        .await;
    assert_eq!(value(&response, "result"), true, "{response}");
    assert!(values(&response, "issues").is_empty(), "{response}");
    // The display of a supplement that has no language is valid in any.
    let response = app
        .post_ok(
            "/CodeSystem/$validate-code",
            validate("Uno", "de", Some(&supp_any)),
        )
        .await;
    assert_eq!(value(&response, "result"), true, "{response}");
    assert!(values(&response, "issues").is_empty(), "{response}");
    // Its French designation is not a German display.
    let response = app
        .post_ok(
            "/CodeSystem/$validate-code",
            validate("Premier", "de", Some(&supp_any)),
        )
        .await;
    assert_eq!(value(&response, "result"), false, "{response}");
    // A required supplement for another version fails the request.
    let (status, outcome) = app
        .post(
            "/CodeSystem/$validate-code",
            validate("Un", "fr", Some(&pack_fr_old)),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{outcome}");
    assert!(issue_text(&outcome).contains(&pack_fr_old), "{outcome}");

    // A designation that was withdrawn is a wrong display: an error, or a
    // warning with lenient display validation. The text names its status.
    for (lenient, severity) in [(false, "error"), (true, "warning")] {
        let response = app
            .post_ok(
                "/CodeSystem/$validate-code",
                parameters(json!([
                    {"name": "url", "valueUri": base},
                    {"name": "code", "valueCode": "c3"},
                    {"name": "display", "valueString": "Drei (alt)"},
                    {"name": "lenient-display-validation", "valueBoolean": lenient}
                ])),
            )
            .await;
        assert_eq!(value(&response, "result"), lenient, "{response}");
        assert_eq!(value(&response, "display"), "Three", "{response}");
        let issues = response["parameter"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "issues")
            .unwrap_or_else(|| panic!("no issues in {response}"));
        let issue = &issues["resource"]["issue"][0];
        assert_eq!(issue["severity"], severity, "{response}");
        let text = issue["details"]["text"].as_str().unwrap_or_default();
        assert!(text.contains("(status = withdrawn)"), "{response}");
        assert!(
            text.contains("The correct display is 'Three'"),
            "{response}"
        );
    }

    // ── ValueSet/$validate-code ──────────────────────────────────────────────
    // The pack's display stays valid for a code that has its own in the
    // language; the display returned is the code system's own.
    let response = app
        .post_ok(
            "/ValueSet/$validate-code",
            parameters(json!([
                {"name": "url", "valueUri": value_set},
                {"name": "coding", "valueCoding": {"system": base, "code": "c2", "display": "Zwei"}},
                {"name": "displayLanguage", "valueCode": "de"}
            ])),
        )
        .await;
    assert_eq!(value(&response, "result"), true, "{response}");
    assert_eq!(value(&response, "display"), "Zwei (CS)", "{response}");

    // ── $expand ──────────────────────────────────────────────────────────────
    let response = app
        .post_ok(
            "/ValueSet/$expand",
            parameters(json!([
                {"name": "url", "valueUri": value_set},
                {"name": "displayLanguage", "valueCode": "de"}
            ])),
        )
        .await;
    let displays = expansion_displays(&response);
    assert!(
        displays.contains(&("c1".into(), "Eins".into())),
        "{response}"
    );
    assert!(
        displays.contains(&("c2".into(), "Zwei (CS)".into())),
        "{response}"
    );
    assert_eq!(
        expansion_parameters(&response, "used-supplement"),
        vec![format!("{pack_de}|1.0.0")],
        "{response}"
    );
    // Designations were not asked for, so the display that was replaced is
    // not listed as one.
    for entry in response["expansion"]["contains"].as_array().unwrap() {
        assert!(entry.get("designation").is_none(), "{response}");
    }

    // The pack for another version is not used, and not reported.
    let response = app
        .post_ok(
            "/ValueSet/$expand",
            parameters(json!([
                {"name": "url", "valueUri": value_set},
                {"name": "displayLanguage", "valueCode": "fr"}
            ])),
        )
        .await;
    assert!(
        expansion_displays(&response).contains(&("c1".into(), "One".into())),
        "{response}"
    );
    assert!(
        expansion_parameters(&response, "used-supplement").is_empty(),
        "{response}"
    );

    // A referenced supplement that is not global gives the display too.
    let response = app
        .post_ok(
            "/ValueSet/$expand",
            parameters(json!([
                {"name": "url", "valueUri": value_set},
                {"name": "displayLanguage", "valueCode": "nl"},
                {"name": "useSupplement", "valueCanonical": supp_nl}
            ])),
        )
        .await;
    assert!(
        expansion_displays(&response).contains(&("c1".into(), "Een".into())),
        "{response}"
    );
    assert_eq!(
        expansion_parameters(&response, "used-supplement"),
        vec![format!("{supp_nl}|1.0.0")],
        "{response}"
    );

    // Required, the pack for another version fails the expansion.
    let (status, outcome) = app
        .post(
            "/ValueSet/$expand",
            parameters(json!([
                {"name": "url", "valueUri": value_set},
                {"name": "displayLanguage", "valueCode": "fr"},
                {"name": "useSupplement", "valueCanonical": pack_fr_old}
            ])),
        )
        .await;
    assert!(status.is_client_error(), "{status}: {outcome}");
    assert!(issue_text(&outcome).contains(&pack_fr_old), "{outcome}");

    // ── A global supplement stored later is picked up ────────────────────────
    let pack_es = format!("{root}/pack-es");
    app.import(json!({
        "resourceType": "Bundle", "type": "collection",
        "entry": [{"resource": {
            "resourceType": "CodeSystem", "url": pack_es, "version": "2",
            "status": "active", "content": "supplement", "language": "es",
            "supplements": base,
            "extension": [global],
            "concept": [{"code": "c1", "display": "Uno (es)"}]
        }}]
    }))
    .await;
    let response = app
        .post_ok(
            "/CodeSystem/$lookup",
            parameters(json!([
                {"name": "system", "valueUri": base},
                {"name": "code", "valueCode": "c1"},
                {"name": "displayLanguage", "valueCode": "es"}
            ])),
        )
        .await;
    // The display a supplement gives a concept is a designation in the
    // language of the supplement.
    assert_eq!(value(&response, "display"), "Uno (es)", "{response}");
    assert!(
        designations(&response).contains(&("es".into(), "Uno (es)".into(), format!("{pack_es}|2"))),
        "{response}"
    );
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn supplements_in_use_sqlite() {
    assert_supplement_contract(SupplementApp::Sqlite(common::TestApp::new())).await;
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn supplements_in_use_postgres() {
    assert_supplement_contract(SupplementApp::Postgres(common::TestAppPg::new().await)).await;
}
