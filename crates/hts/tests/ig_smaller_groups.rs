//! Behaviour the tx-ecosystem IG asks for in its smaller groups (#4132),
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

fn bundle(resources: &[Value]) -> Value {
    json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": resources.iter().map(|r| json!({"resource": r})).collect::<Vec<_>>(),
    })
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

/// `(message id, severity, issue code, tx-issue-type, text)` of each issue.
fn issues(outcome: &Value) -> Vec<(String, String, String, String, String)> {
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    outcome["issue"]
        .as_array()
        .unwrap_or_else(|| panic!("not an OperationOutcome: {outcome}"))
        .iter()
        .map(|issue| {
            (
                text(&issue["extension"][0]["valueString"]),
                text(&issue["severity"]),
                text(&issue["code"]),
                text(&issue["details"]["coding"][0]["code"]),
                text(&issue["details"]["text"]),
            )
        })
        .collect()
}

fn validation_issues(response: &Value) -> Vec<(String, String, String, String, String)> {
    value(response, "issues").map(issues).unwrap_or_default()
}

fn code_system(url: &str, version: &str, concepts: Value) -> Value {
    json!({
        "resourceType": "CodeSystem",
        "url": url,
        "version": version,
        "status": "active",
        "caseSensitive": true,
        "content": "complete",
        "concept": concepts,
    })
}

fn enumerating(url: &str, system: &str, codes: &[&str]) -> Value {
    json!({
        "resourceType": "ValueSet",
        "url": url,
        "version": "1.0.0",
        "status": "active",
        "compose": {"include": [{
            "system": system,
            "concept": codes.iter().map(|c| json!({"code": c})).collect::<Vec<_>>(),
        }]},
    })
}

// ── regex filters ────────────────────────────────────────────────────────────

/// A regex filter that does not compile is refused, on `$expand` and on
/// `$validate-code`, with a text that names the pattern.
async fn assert_invalid_regex_is_named(app: App) {
    let system = "http://example.org/4132/regex/cs";
    app.import(bundle(&[code_system(
        system,
        "1",
        json!([{"code": "a", "display": "A"}]),
    )]))
    .await;
    let value_set = json!({
        "resourceType": "ValueSet",
        "url": "http://example.org/4132/regex/vs",
        "status": "active",
        "compose": {"include": [{
            "system": system,
            "filter": [{"property": "code", "op": "regex", "value": "[unclosed(regex"}],
        }]},
    });
    for (path, extra) in [
        ("/ValueSet/$expand", json!([])),
        (
            "/ValueSet/$validate-code",
            json!([{"name": "system", "valueUri": system}, {"name": "code", "valueCode": "a"}]),
        ),
    ] {
        let mut entries = vec![json!({"name": "valueSet", "resource": value_set})];
        entries.extend(extra.as_array().expect("array").iter().cloned());
        let (status, outcome) = app.post(path, parameters(Value::Array(entries))).await;
        assert!(status.is_client_error(), "{path}: {status} {outcome}");
        let found = issues(&outcome);
        assert_eq!(found[0].3, "vs-invalid", "{path}: {outcome}");
        assert!(
            found[0]
                .4
                .contains("The regex '[unclosed(regex' is not valid"),
            "{path}: {outcome}"
        );
    }
}

// ── circular value set references ────────────────────────────────────────────

/// Value sets that import each other are refused with the chain of
/// references, whichever of them is asked for, on `$expand` and
/// `$validate-code`, stored or contained.
async fn assert_circular_references_are_refused(app: App) {
    let system = "http://example.org/4132/circle/cs";
    let a = "http://example.org/4132/circle/a";
    let b = "http://example.org/4132/circle/b";
    let importing = |url: &str, other: &str| {
        json!({
            "resourceType": "ValueSet",
            "url": url,
            "status": "active",
            "compose": {"include": [{"valueSet": [other]}]},
        })
    };
    app.import(bundle(&[
        code_system(system, "1", json!([{"code": "a", "display": "A"}])),
        importing(a, b),
        importing(b, a),
    ]))
    .await;

    let circular = |status: StatusCode, outcome: &Value, what: &str| {
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{what}: {outcome}"
        );
        let found = issues(outcome);
        assert_eq!(found.len(), 1, "{what}: {outcome}");
        let (id, severity, code, tx, text) = &found[0];
        assert_eq!(
            (id.as_str(), severity.as_str(), code.as_str(), tx.as_str()),
            (
                "VALUESET_CIRCULAR_REFERENCE",
                "error",
                "processing",
                "vs-invalid"
            ),
            "{what}: {outcome}"
        );
        assert!(
            text.starts_with("Cyclic reference detected between ValueSets: ["),
            "{what}: {outcome}"
        );
        assert!(text.contains(a) && text.contains(b), "{what}: {outcome}");
    };

    let (status, outcome) = app
        .post(
            "/ValueSet/$expand",
            parameters(json!([{"name": "url", "valueUri": a}])),
        )
        .await;
    circular(status, &outcome, "$expand");

    let (status, outcome) = app
        .post(
            "/ValueSet/$validate-code",
            parameters(json!([
                {"name": "url", "valueUri": a},
                {"name": "system", "valueUri": system},
                {"name": "code", "valueCode": "a"}
            ])),
        )
        .await;
    circular(status, &outcome, "$validate-code");

    // Contained value sets that import each other.
    let contained = json!({
        "resourceType": "ValueSet",
        "url": "http://example.org/4132/circle/contained",
        "status": "active",
        "contained": [
            {"resourceType": "ValueSet", "id": "x", "status": "active",
             "compose": {"include": [{"valueSet": ["#y"]}]}},
            {"resourceType": "ValueSet", "id": "y", "status": "active",
             "compose": {"include": [{"valueSet": ["#x"]}]}}
        ],
        "compose": {"include": [{"valueSet": ["#x"]}]},
    });
    let (status, outcome) = app
        .post(
            "/ValueSet/$expand",
            parameters(json!([{"name": "valueSet", "resource": contained}])),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{outcome}");
    let found = issues(&outcome);
    assert_eq!(found[0].0, "VALUESET_CIRCULAR_REFERENCE", "{outcome}");
    assert!(found[0].4.contains("#x, #y, #x"), "{outcome}");
}

// ── $lookup ──────────────────────────────────────────────────────────────────

fn lookup_names(response: &Value) -> Vec<String> {
    response["parameter"]
        .as_array()
        .expect("Parameters")
        .iter()
        .map(|p| {
            let name = p["name"].as_str().unwrap_or_default();
            match p["part"][0]["valueCode"].as_str() {
                Some(code) if name == "property" => format!("property:{code}"),
                _ => name.to_string(),
            }
        })
        .collect()
}

/// `$lookup` returns what `property` asks for: definition and designations
/// only when asked for (or when nothing is asked for), and `abstract`
/// with the `notSelectable` property of a concept that is not selectable.
async fn assert_lookup_returns_what_is_asked_for(app: App) {
    let system = "http://example.org/4132/lookup/cs";
    let mut cs = code_system(
        system,
        "1",
        json!([
            {"code": "a", "display": "A", "definition": "The letter A",
             "designation": [{"value": "Ah"}]},
            {"code": "g", "display": "Group",
             "property": [{"code": "notSelectable", "valueBoolean": true}]}
        ]),
    );
    cs["language"] = json!("en");
    cs["property"] = json!([{"code": "notSelectable", "type": "boolean"}]);
    app.import(bundle(&[cs])).await;

    let lookup = |code: &'static str, properties: &'static [&'static str]| {
        let app = &app;
        async move {
            let mut entries = vec![
                json!({"name": "system", "valueUri": system}),
                json!({"name": "code", "valueCode": code}),
            ];
            entries.extend(
                properties
                    .iter()
                    .map(|p| json!({"name": "property", "valueCode": p})),
            );
            app.post_ok("/CodeSystem/$lookup", parameters(Value::Array(entries)))
                .await
        }
    };

    // Nothing asked for: everything, and the designation is in the code
    // system's language.
    let all = lookup("a", &[]).await;
    let names = lookup_names(&all);
    assert!(names.contains(&"definition".to_string()), "{all}");
    assert!(names.contains(&"designation".to_string()), "{all}");
    let designation = all["parameter"]
        .as_array()
        .expect("parameters")
        .iter()
        .find(|p| p["name"] == "designation")
        .expect("designation");
    assert!(
        designation["part"]
            .as_array()
            .expect("parts")
            .iter()
            .any(|part| part["name"] == "language" && part["valueCode"] == "en"),
        "{all}"
    );

    // A property that the code system does not have: neither definition nor
    // designations come back in its place.
    let other = lookup("a", &["unknown-property"]).await;
    let names = lookup_names(&other);
    assert!(!names.contains(&"definition".to_string()), "{other}");
    assert!(!names.contains(&"designation".to_string()), "{other}");
    assert_eq!(value(&other, "display"), Some(&json!("A")), "{other}");

    let asked = lookup("a", &["definition", "designation"]).await;
    let names = lookup_names(&asked);
    assert!(names.contains(&"definition".to_string()), "{asked}");
    assert!(names.contains(&"designation".to_string()), "{asked}");

    // A concept that is not selectable says so, whatever is asked for.
    for properties in [&[][..], &["unknown-property"][..]] {
        let group = lookup("g", properties).await;
        assert_eq!(value(&group, "abstract"), Some(&json!(true)), "{group}");
        assert!(
            lookup_names(&group).contains(&"property:notSelectable".to_string()),
            "{group}"
        );
    }
    // A selectable one only when asked.
    let plain = lookup("a", &["unknown-property"]).await;
    assert!(value(&plain, "abstract").is_none(), "{plain}");
    let asked = lookup("a", &["notSelectable"]).await;
    assert_eq!(value(&asked, "abstract"), Some(&json!(false)), "{asked}");
}

// ── a supplement with the url of its code system ─────────────────────────────

/// A supplement that has the url of the code system it supplements makes
/// every use of that url an error that names the supplement, whatever
/// version is asked for.
async fn assert_supplement_with_code_system_url_is_refused(app: App) {
    let system = "http://example.org/4132/supplement-url/cs";
    let v1 = "http://example.org/4132/supplement-url/v1";
    let v2 = "http://example.org/4132/supplement-url/v2";
    let pinned = |url: &str, version: &str| {
        let mut vs = enumerating(url, system, &["a"]);
        vs["compose"]["include"][0]["version"] = json!(version);
        vs
    };
    let base = code_system(system, "1.0.0", json!([{"code": "a", "display": "A"}]));
    app.import(bundle(&[base, pinned(v1, "1.0.0"), pinned(v2, "2.0.0")]))
        .await;

    // Usable until the supplement is there.
    app.post_ok(
        "/ValueSet/$expand",
        parameters(json!([{"name": "url", "valueUri": v1}])),
    )
    .await;

    app.import(bundle(&[json!({
        "resourceType": "CodeSystem",
        "url": system,
        "version": "2.0.0",
        "status": "active",
        "content": "supplement",
        "supplements": system,
        "concept": [{"code": "a", "designation": [{"language": "da", "value": "Aa"}]}],
    })]))
    .await;

    let coding = |version: &str| json!({"name": "coding", "valueCoding": {"system": system, "version": version, "code": "a"}});
    let requests = [
        (
            "/ValueSet/$expand",
            json!([{"name": "url", "valueUri": v1}]),
        ),
        (
            "/ValueSet/$expand",
            json!([{"name": "url", "valueUri": v2}]),
        ),
        (
            "/ValueSet/$expand",
            json!([{"name": "url", "valueUri": v1},
                   {"name": "useSupplement", "valueCanonical": format!("{system}|2.0.0")}]),
        ),
        (
            "/ValueSet/$validate-code",
            json!([{"name": "url", "valueUri": v1}, coding("1.0.0")]),
        ),
        (
            "/ValueSet/$validate-code",
            json!([{"name": "url", "valueUri": v2}, coding("2.0.0")]),
        ),
        (
            "/CodeSystem/$validate-code",
            json!([{"name": "url", "valueUri": system}, {"name": "version", "valueString": "1.0.0"},
                   {"name": "code", "valueCode": "a"}]),
        ),
        (
            "/CodeSystem/$lookup",
            json!([{"name": "system", "valueUri": system}, {"name": "code", "valueCode": "a"}]),
        ),
    ];
    for (path, entries) in requests {
        let (status, outcome) = app.post(path, parameters(entries.clone())).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{path} {entries}: {outcome}"
        );
        let found = issues(&outcome);
        assert_eq!(found.len(), 1, "{path}: {outcome}");
        let (id, severity, code, tx, text) = &found[0];
        assert_eq!(
            (id.as_str(), severity.as_str(), code.as_str(), tx.as_str()),
            (
                "CODESYSTEM_CS_SUPP_SAME_URL",
                "error",
                "invalid",
                "version-error"
            ),
            "{path}: {outcome}"
        );
        assert!(
            text.contains(&format!("{system}|2.0.0")),
            "{path}: {outcome}"
        );
    }
}

// ── a display for a code that has none ───────────────────────────────────────

/// A code with no display, only synonyms: a display that is none of them is
/// an error that says there is no known display and names the synonyms, on
/// every path; a synonym is accepted.
async fn assert_no_known_display_is_reported(app: App) {
    let system = "http://example.org/4132/no-display/cs";
    let value_set = "http://example.org/4132/no-display/vs";
    let synonym = |value: &str| {
        json!({"language": "de", "value": value,
               "use": {"system": "http://snomed.info/sct", "code": "900000000000013009"}})
    };
    app.import(bundle(&[
        code_system(
            system,
            "1.0.0",
            json!([
                {"code": "syn", "designation": [synonym("Eins")]},
                {"code": "syn2", "designation": [synonym("Zwei a"), synonym("Zwei b")]},
                {"code": "out", "designation": [synonym("Draussen")]},
                {"code": "alt", "designation": [{"value": "Alt", "use": {
                    "system": "http://terminology.hl7.org/CodeSystem/designation-usage",
                    "code": "display"}}]},
                {"code": "ok", "display": "Has a display"}
            ]),
        ),
        enumerating(value_set, system, &["syn", "syn2", "alt", "ok"]),
    ]))
    .await;

    let cs_code = |code: &str, display: &str| {
        (
            "/CodeSystem/$validate-code",
            json!([{"name": "url", "valueUri": system}, {"name": "code", "valueCode": code},
                   {"name": "display", "valueString": display}]),
            "display".to_string(),
        )
    };
    let cs_coding = |code: &str, display: &str| {
        (
            "/CodeSystem/$validate-code",
            json!([{"name": "coding", "valueCoding": {"system": system, "code": code, "display": display}}]),
            "Coding.display".to_string(),
        )
    };
    let cs_concept = |code: &str, display: &str| {
        (
            "/CodeSystem/$validate-code",
            json!([{"name": "codeableConcept", "valueCodeableConcept": {"coding": [
                {"system": system, "code": code, "display": display}]}}]),
            "CodeableConcept.coding[0].display".to_string(),
        )
    };
    let vs_code = |code: &str, display: &str| {
        (
            "/ValueSet/$validate-code",
            json!([{"name": "url", "valueUri": value_set}, {"name": "system", "valueUri": system},
                   {"name": "code", "valueCode": code}, {"name": "display", "valueString": display}]),
            "display".to_string(),
        )
    };
    let vs_coding = |code: &str, display: &str| {
        (
            "/ValueSet/$validate-code",
            json!([{"name": "url", "valueUri": value_set},
                   {"name": "coding", "valueCoding": {"system": system, "code": code, "display": display}}]),
            "Coding.display".to_string(),
        )
    };
    let vs_concept = |code: &str, display: &str| {
        (
            "/ValueSet/$validate-code",
            json!([{"name": "url", "valueUri": value_set},
                   {"name": "codeableConcept", "valueCodeableConcept": {"coding": [
                       {"system": system, "code": code, "display": display}]}}]),
            "CodeableConcept.coding[0].display".to_string(),
        )
    };

    for (path, entries, expression) in [
        cs_code("syn", "Wrong"),
        cs_coding("syn", "Wrong"),
        cs_concept("syn", "Wrong"),
        vs_code("syn", "Wrong"),
        vs_coding("syn", "Wrong"),
        vs_concept("syn", "Wrong"),
    ] {
        let response = app.post_ok(path, parameters(entries.clone())).await;
        assert_eq!(
            value(&response, "result"),
            Some(&json!(false)),
            "{path} {entries}: {response}"
        );
        let found = validation_issues(&response);
        assert_eq!(found.len(), 1, "{path} {entries}: {response}");
        let (id, severity, code, tx, text) = &found[0];
        assert_eq!(
            (id.as_str(), severity.as_str(), code.as_str(), tx.as_str()),
            ("NO_KNOWN_DISPLAY", "error", "invalid", "invalid-display"),
            "{path} {entries}: {response}"
        );
        assert!(
            text.contains("'Wrong'") && text.contains("#syn") && text.contains("'Eins' (de)"),
            "{path}: {response}"
        );
        let outcome = value(&response, "issues").expect("issues");
        assert_eq!(
            outcome["issue"][0]["expression"][0],
            json!(expression),
            "{path}: {response}"
        );
        // The display that was found wrong is not given back as the code's.
        assert_ne!(
            value(&response, "display"),
            Some(&json!("Wrong")),
            "{path}: {response}"
        );
    }

    // Both synonyms are named.
    let (path, entries, _) = vs_coding("syn2", "Wrong");
    let response = app.post_ok(path, parameters(entries)).await;
    let found = validation_issues(&response);
    assert!(
        found[0].4.contains("'Zwei a' (de)") && found[0].4.contains("'Zwei b' (de)"),
        "{response}"
    );

    // A synonym is accepted.
    for (path, entries, _) in [
        cs_code("syn", "Eins"),
        cs_concept("syn", "Eins"),
        vs_coding("syn", "Eins"),
    ] {
        let response = app.post_ok(path, parameters(entries.clone())).await;
        assert_eq!(
            value(&response, "result"),
            Some(&json!(true)),
            "{path} {entries}: {response}"
        );
        assert!(
            validation_issues(&response).is_empty(),
            "{path}: {response}"
        );
    }

    // Not in the value set, and the display is wrong as well: both errors.
    let (path, entries, _) = vs_coding("out", "Wrong");
    let response = app.post_ok(path, parameters(entries)).await;
    assert_eq!(
        value(&response, "result"),
        Some(&json!(false)),
        "{response}"
    );
    let found = validation_issues(&response);
    let ids: Vec<&str> = found.iter().map(|i| i.0.as_str()).collect();
    assert_eq!(
        ids,
        [
            "None_of_the_provided_codes_are_in_the_value_set_one",
            "NO_KNOWN_DISPLAY"
        ],
        "{response}"
    );
    let message = value(&response, "message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(
        message.contains("Draussen") && message.contains("was not found"),
        "{response}"
    );
    assert_ne!(
        value(&response, "display"),
        Some(&json!("Wrong")),
        "{response}"
    );

    // A designation that is a display is one: the usual error names it.
    for (path, entries, _) in [
        cs_coding("alt", "Wrong"),
        vs_coding("alt", "Wrong"),
        cs_concept("alt", "Wrong"),
    ] {
        let response = app.post_ok(path, parameters(entries.clone())).await;
        assert_eq!(
            value(&response, "result"),
            Some(&json!(false)),
            "{path} {entries}: {response}"
        );
        let found = validation_issues(&response);
        assert_eq!(
            found[0].0, "Display_Name_for__should_be_one_of__instead_of",
            "{path}: {response}"
        );
        assert!(found[0].4.contains("'Alt'"), "{path}: {response}");
    }

    // A CodeableConcept is checked against the display the code has, as a
    // Coding is.
    let (path, entries, _) = cs_concept("ok", "Wrong");
    let response = app.post_ok(path, parameters(entries)).await;
    assert_eq!(
        value(&response, "result"),
        Some(&json!(false)),
        "{response}"
    );
    assert_eq!(
        validation_issues(&response)[0].0,
        "Display_Name_for__should_be_one_of__instead_of",
        "{response}"
    );
    let (path, entries, _) = cs_concept("ok", "Has a display");
    let response = app.post_ok(path, parameters(entries)).await;
    assert_eq!(value(&response, "result"), Some(&json!(true)), "{response}");
}

// ── draft content, and codings outside the value set ─────────────────────────

/// A draft code system used from an active value set is reported with the
/// value set it is used from; from a draft value set it is not reported.
async fn assert_draft_is_relative_to_the_value_set(app: App) {
    let system = "http://example.org/4132/draft/cs";
    let active = "http://example.org/4132/draft/active";
    let draft = "http://example.org/4132/draft/draft";
    let mut cs = code_system(
        system,
        "1.0.0",
        json!([{"code": "a", "display": "A"}, {"code": "b", "display": "B"}]),
    );
    cs["status"] = json!("draft");
    let mut draft_vs = enumerating(draft, system, &["a"]);
    draft_vs["status"] = json!("draft");
    app.import(bundle(&[cs, enumerating(active, system, &["a"]), draft_vs]))
        .await;

    let validate = |url: &'static str| {
        let app = &app;
        async move {
            app.post_ok(
                "/ValueSet/$validate-code",
                parameters(json!([
                    {"name": "url", "valueUri": url},
                    {"name": "coding", "valueCoding": {"system": system, "code": "a"}}
                ])),
            )
            .await
        }
    };
    let response = validate(active).await;
    assert_eq!(value(&response, "result"), Some(&json!(true)), "{response}");
    let found = validation_issues(&response);
    assert_eq!(found.len(), 1, "{response}");
    assert_eq!(found[0].0, "MSG_DRAFT_SRC_STATUS", "{response}");
    assert_eq!(
        found[0].4,
        format!("Reference to draft CodeSystem {system}|1.0.0 from active ValueSet {active}|1.0.0"),
        "{response}"
    );

    let response = validate(draft).await;
    assert_eq!(value(&response, "result"), Some(&json!(true)), "{response}");
    assert!(validation_issues(&response).is_empty(), "{response}");

    // A CodeableConcept that is valid by one coding says which of its other
    // codings are not in the value set.
    let response = app
        .post_ok(
            "/ValueSet/$validate-code",
            parameters(json!([
                {"name": "url", "valueUri": draft},
                {"name": "codeableConcept", "valueCodeableConcept": {"coding": [
                    {"system": system, "code": "b"},
                    {"system": system, "code": "a"}
                ]}}
            ])),
        )
        .await;
    assert_eq!(value(&response, "result"), Some(&json!(true)), "{response}");
    let found = validation_issues(&response);
    let outside: Vec<_> = found
        .iter()
        .filter(|i| i.3 == "this-code-not-in-vs")
        .collect();
    assert_eq!(outside.len(), 1, "{response}");
    assert_eq!(outside[0].1, "information", "{response}");
    assert!(outside[0].4.contains("#b"), "{response}");
}

// ── code systems the server does not have ────────────────────────────────────

/// A value set that includes all of a code system the server does not have:
/// the system of a code cannot be inferred from it, and a coding of that
/// system is reported as of an unknown system, with the version it came
/// with, and not as an unknown code.
async fn assert_unknown_system_is_not_guessed_around(app: App) {
    let known = "http://example.org/4132/unknown/cs";
    let unknown = "http://example.org/4132/unknown/not-here";
    let direct = "http://example.org/4132/unknown/direct";
    let importing = "http://example.org/4132/unknown/importing";
    let all_known = "http://example.org/4132/unknown/all-known";
    let value_set = |url: &str, include: Value| {
        json!({"resourceType": "ValueSet", "url": url, "version": "1.0.0", "status": "active",
               "compose": {"include": include}})
    };
    app.import(bundle(&[
        code_system(known, "1", json!([{"code": "a", "display": "A"}])),
        value_set(all_known, json!([{"system": known}])),
        value_set(direct, json!([{"system": known}, {"system": unknown}])),
        value_set(
            importing,
            json!([{"valueSet": [all_known]}, {"system": unknown}]),
        ),
    ]))
    .await;

    let infer = |url: &'static str| {
        parameters(json!([
            {"name": "url", "valueUri": url},
            {"name": "code", "valueCode": "a"},
            {"name": "inferSystem", "valueBoolean": true}
        ]))
    };
    for url in [direct, importing] {
        let (status, outcome) = app.post("/ValueSet/$validate-code", infer(url)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{url}: {outcome}");
        let found = issues(&outcome);
        assert_eq!(found.len(), 1, "{url}: {outcome}");
        assert_eq!(
            (found[0].2.as_str(), found[0].3.as_str()),
            ("not-found", "not-found"),
            "{outcome}"
        );
        assert!(found[0].4.contains(unknown), "{url}: {outcome}");
    }
    // Every system known: inferred.
    let response = app
        .post_ok("/ValueSet/$validate-code", infer(all_known))
        .await;
    assert_eq!(value(&response, "result"), Some(&json!(true)), "{response}");
    assert_eq!(
        value(&response, "system"),
        Some(&json!(known)),
        "{response}"
    );
    // A code system the server knows without a stored resource (MIME types)
    // is not an unknown one: the value set is still used to infer.
    let mime = "http://example.org/4132/unknown/mime";
    app.import(bundle(&[value_set(
        mime,
        json!([{"system": known}, {"system": "urn:ietf:bcp:13"}]),
    )]))
    .await;
    let response = app
        .post_ok(
            "/ValueSet/$validate-code",
            parameters(json!([
                {"name": "url", "valueUri": mime},
                {"name": "code", "valueCode": "a"},
                {"name": "inferSystem", "valueBoolean": true}
            ])),
        )
        .await;
    assert_eq!(value(&response, "result"), Some(&json!(true)), "{response}");
    assert_eq!(
        value(&response, "system"),
        Some(&json!(known)),
        "{response}"
    );

    // The system given: nothing to infer, and the code is in the value set.
    let response = app
        .post_ok(
            "/ValueSet/$validate-code",
            parameters(json!([
                {"name": "url", "valueUri": direct},
                {"name": "system", "valueUri": known},
                {"name": "code", "valueCode": "a"}
            ])),
        )
        .await;
    assert_eq!(value(&response, "result"), Some(&json!(true)), "{response}");

    // A coding of the unknown system, with a version.
    let response = app
        .post_ok(
            "/ValueSet/$validate-code",
            parameters(json!([
                {"name": "url", "valueUri": direct},
                {"name": "coding", "valueCoding": {"system": unknown, "version": "1.0", "code": "a"}}
            ])),
        )
        .await;
    assert_eq!(
        value(&response, "result"),
        Some(&json!(false)),
        "{response}"
    );
    let found = validation_issues(&response);
    let ids: Vec<&str> = found.iter().map(|i| i.0.as_str()).collect();
    assert_eq!(ids, ["UNKNOWN_CODESYSTEM"], "{response}");
    assert_eq!(
        value(&response, "version"),
        Some(&json!("1.0")),
        "{response}"
    );
    assert_eq!(
        value(&response, "x-caused-by-unknown-system"),
        Some(&json!(unknown)),
        "{response}"
    );
}

/// What `inferSystem` looks up is bounded: a value set that names more code
/// systems to look for than the limit is refused, whatever the request
/// supplies, and a code system named many times counts once.
async fn assert_infer_system_lookups_are_bounded(app: App) {
    let known = "http://example.org/4132/bound/cs";
    let importing = "http://example.org/4132/bound/importing";
    let supplied = "http://example.org/4132/bound/supplied";
    app.import(bundle(&[
        code_system(known, "1", json!([{"code": "a", "display": "A"}])),
        json!({"resourceType": "ValueSet", "url": importing, "version": "1.0.0",
               "status": "active",
               "compose": {"include": [{"system": known}, {"valueSet": [supplied]}]}}),
        json!({"resourceType": "ValueSet", "url": supplied, "version": "1.0.0",
               "status": "active", "compose": {"include": [{"system": known}]}}),
    ]))
    .await;
    // The request sends its own copy of the imported value set, which is
    // the one that is looked at, and names `systems` in it.
    let infer = |systems: Vec<String>| {
        let include: Vec<Value> = systems.iter().map(|s| json!({"system": s})).collect();
        parameters(json!([
            {"name": "url", "valueUri": importing},
            {"name": "code", "valueCode": "a"},
            {"name": "inferSystem", "valueBoolean": true},
            {"name": "tx-resource", "resource": {
                "resourceType": "ValueSet", "url": supplied, "status": "active",
                "compose": {"include": include}}}
        ]))
    };
    let unknown = |n: usize| format!("http://example.org/4132/bound/unknown-{n}");

    // More code systems than are looked up: refused as too costly.
    let (status, outcome) = app
        .post(
            "/ValueSet/$validate-code",
            infer((0..200).map(unknown).collect()),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{outcome}");
    let found = issues(&outcome);
    assert_eq!(found.len(), 1, "{outcome}");
    assert_eq!(
        (found[0].2.as_str(), found[0].3.as_str()),
        ("too-costly", ""),
        "{outcome}"
    );
    assert!(found[0].4.contains("give the system"), "{outcome}");
    assert!(!found[0].4.contains("  "), "{outcome}");

    // Within the limit they are looked up, and the first unknown one named.
    let (status, outcome) = app
        .post(
            "/ValueSet/$validate-code",
            infer((0..20).map(unknown).collect()),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{outcome}");
    assert!(issues(&outcome)[0].4.contains(&unknown(0)), "{outcome}");

    // One code system named many times is one code system.
    let (status, outcome) = app
        .post("/ValueSet/$validate-code", infer(vec![unknown(7); 500]))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{outcome}");
    assert!(issues(&outcome)[0].4.contains(&unknown(7)), "{outcome}");
}

// ── value sets that refer to codes their code system does not have ──────────

/// `(message id, severity, issue code, tx-issue-type, text)` of the issues
/// an expansion points to with `expansion-issue`.
fn expansion_issues(response: &Value) -> Vec<(String, String, String, String, String)> {
    let references: Vec<&str> = response["expansion"]["extension"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| e["url"] == "http://hl7.org/fhir/StructureDefinition/expansion-issue")
        .filter_map(|e| e["valueReference"]["reference"].as_str())
        .collect();
    response["contained"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| {
            let id = format!("#{}", c["id"].as_str().unwrap_or_default());
            references.contains(&id.as_str())
        })
        .flat_map(issues)
        .collect()
}

fn expanded_codes(response: &Value) -> Vec<&str> {
    response["expansion"]["contains"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["code"].as_str())
        .collect()
}

/// A value set that lists a code, or filters on the hierarchy of a code,
/// that its code system does not have is still expanded: the code adds
/// nothing, and an `expansion-issue` warning names it. Validating against it
/// says that the value set is not valid when the code is not in it.
async fn assert_unknown_codes_in_a_definition_are_reported(app: App) {
    let system = "http://example.org/4132/invalid/cs";
    let listed = "http://example.org/4132/invalid/listed";
    let is_a = "http://example.org/4132/invalid/is-a";
    let is_not_a = "http://example.org/4132/invalid/is-not-a";
    let sound = "http://example.org/4132/invalid/sound";
    let filtering = |url: &str, op: &str, value: &str| {
        json!({
            "resourceType": "ValueSet",
            "url": url,
            "version": "1.0.0",
            "status": "active",
            "compose": {"include": [
                {"system": system, "concept": [{"code": "a"}]},
                {"system": system, "filter": [{"property": "concept", "op": op, "value": value}]},
            ]},
        })
    };
    app.import(bundle(&[
        code_system(
            system,
            "1",
            json!([
                {"code": "a", "display": "A"},
                {"code": "b", "display": "B", "concept": [{"code": "b1", "display": "B1"}]}
            ]),
        ),
        enumerating(listed, system, &["a", "nope"]),
        filtering(is_a, "is-a", "nope"),
        filtering(is_not_a, "is-not-a", "nope"),
        filtering(sound, "is-not-a", "b"),
    ]))
    .await;
    let expand = |url: &'static str| {
        app.post_ok(
            "/ValueSet/$expand",
            parameters(json!([{"name": "url", "valueUri": url}])),
        )
    };

    // Expansion: the codes that exist, and a warning for the one that does not.
    for (url, id) in [
        (listed, "VALUESET_EXPANSION_INCLUDE_UNKNOWN_CODE"),
        (is_a, "VALUESET_EXPANSION_FILTER_UNKNOWN_CODE"),
        (is_not_a, "VALUESET_EXPANSION_FILTER_UNKNOWN_CODE"),
    ] {
        let response = expand(url).await;
        assert_eq!(expanded_codes(&response), ["a"], "{url}: {response}");
        let found = expansion_issues(&response);
        assert_eq!(found.len(), 1, "{url}: {response}");
        let (message_id, severity, code, kind, text) = &found[0];
        assert_eq!(
            (
                message_id.as_str(),
                severity.as_str(),
                code.as_str(),
                kind.as_str()
            ),
            (id, "warning", "code-invalid", "invalid-code"),
            "{url}: {response}"
        );
        assert!(text.contains("'nope'") && text.contains(system), "{text}");
    }
    // A definition whose codes all exist says nothing.
    let response = expand(sound).await;
    assert_eq!(expanded_codes(&response), ["a"], "{response}");
    assert!(expansion_issues(&response).is_empty(), "{response}");
    assert!(response.get("contained").is_none(), "{response}");

    // Validation: a code that is not in such a value set.
    let validate = |url: &'static str, code: &'static str| {
        app.post_ok(
            "/ValueSet/$validate-code",
            parameters(json!([
                {"name": "url", "valueUri": url},
                {"name": "system", "valueUri": system},
                {"name": "code", "valueCode": code}
            ])),
        )
    };
    for (url, code, ids) in [
        (
            listed,
            "nope",
            vec![
                "None_of_the_provided_codes_are_in_the_value_set_one",
                "Unknown_Code_in_Version",
                "VALUESET_INVALID_FOR_VALIDATION",
            ],
        ),
        (
            is_a,
            "other",
            vec![
                "None_of_the_provided_codes_are_in_the_value_set_one",
                "Unknown_Code_in_Version",
                "VALUESET_INVALID_FOR_VALIDATION",
            ],
        ),
        // `is-not-a` an unknown code selects nothing, so `b` is not in it.
        (
            is_not_a,
            "b",
            vec![
                "None_of_the_provided_codes_are_in_the_value_set_one",
                "VALUESET_INVALID_FOR_VALIDATION",
            ],
        ),
    ] {
        let response = validate(url, code).await;
        assert_eq!(
            value(&response, "result"),
            Some(&json!(false)),
            "{url}: {response}"
        );
        let found = validation_issues(&response);
        let found_ids: Vec<&str> = found.iter().map(|i| i.0.as_str()).collect();
        assert_eq!(found_ids, ids, "{url}: {response}");
        let invalid = found.last().expect("an issue");
        assert_eq!(
            (invalid.1.as_str(), invalid.2.as_str(), invalid.3.as_str()),
            ("error", "invalid", "vs-invalid"),
            "{url}: {response}"
        );
        assert!(
            invalid.4.contains(url) && invalid.4.contains("'nope'"),
            "{url}: {response}"
        );
        let message = value(&response, "message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(message.contains(&invalid.4), "{url}: {response}");
    }
    // A code that is in the value set is valid, and nothing is said.
    let response = validate(listed, "a").await;
    assert_eq!(value(&response, "result"), Some(&json!(true)), "{response}");
    assert!(validation_issues(&response).is_empty(), "{response}");
    // A code that is not in a sound value set gets no such issue.
    let response = validate(sound, "b1").await;
    assert_eq!(
        value(&response, "result"),
        Some(&json!(false)),
        "{response}"
    );
    let found = validation_issues(&response);
    let found_ids: Vec<&str> = found.iter().map(|i| i.0.as_str()).collect();
    assert_eq!(
        found_ids,
        ["None_of_the_provided_codes_are_in_the_value_set_one"],
        "{response}"
    );
}

/// The unknown-code check looks the codes of a code system up together, in
/// whatever case they are written, and confirms one by one only what that
/// does not find: at most 20 codes, after which it ends.
async fn assert_unknown_code_confirmations_are_bounded(app: App) {
    // Codes written in another case than a code system that is not case
    // sensitive are found by the lookup: none of them is confirmed, so the
    // unknown code after 30 of them is still reached.
    let folding = "http://example.org/4132/confirm/cs";
    let other_case = "http://example.org/4132/confirm/other-case";
    let mut insensitive = code_system(
        folding,
        "1",
        Value::Array(
            (0..30)
                .map(|n| json!({"code": format!("CODE{n}")}))
                .collect(),
        ),
    );
    insensitive["caseSensitive"] = json!(false);
    let written: Vec<String> = (0..30).map(|n| format!("code{n}")).collect();
    let mut listed: Vec<&str> = written.iter().map(String::as_str).collect();
    listed.push("nope");

    // A code system with a grammar accepts codes it does not list, and those
    // are confirmed one by one. UCUM stores its atoms; a unit composed of
    // them is valid without being listed.
    let ucum = "http://unitsofmeasure.org";
    let units: Vec<String> = ["m", "k", "u", "n", "d", "c"]
        .iter()
        .flat_map(|mass| ["m", "d", "u", "n", "c"].map(|volume| format!("{mass}g/{volume}L")))
        .collect();
    let within = "http://example.org/4132/confirm/within";
    let beyond = "http://example.org/4132/confirm/beyond";
    let composed = |url: &str, valid: usize| {
        let mut codes: Vec<&str> = units.iter().take(valid).map(String::as_str).collect();
        codes.push("no such unit");
        let mut value_set = enumerating(url, ucum, &codes);
        value_set["compose"]["include"][0]["version"] = json!("4132");
        value_set
    };
    app.import(bundle(&[
        insensitive,
        enumerating(other_case, folding, &listed),
        code_system(ucum, "4132", json!([{"code": "g"}, {"code": "L"}])),
        composed(within, 19),
        composed(beyond, 20),
    ]))
    .await;
    let expand = |url: &'static str| {
        app.post_ok(
            "/ValueSet/$expand",
            parameters(json!([{"name": "url", "valueUri": url}])),
        )
    };
    let unknown = |response: &Value| -> Vec<String> {
        expansion_issues(response)
            .into_iter()
            .map(|(_, _, _, _, text)| text)
            .collect()
    };

    let found = unknown(&expand(other_case).await);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("'nope'"), "{found:?}");

    // 19 valid units and the unknown one: 20 confirmations, the last finds it.
    let found = unknown(&expand(within).await);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("'no such unit'"), "{found:?}");
    // 20 valid units use the confirmations up: the 21st code is not looked at.
    assert_eq!(unknown(&expand(beyond).await), Vec::<String>::new());
}

// ── text filter, in the language asked for ───────────────────────────────────

fn expansion_parameters<'a>(response: &'a Value, name: &str) -> Vec<&'a Value> {
    response["expansion"]["parameter"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| p["name"] == name)
        .filter_map(|p| {
            p.as_object()?
                .iter()
                .find(|(key, _)| key.starts_with("value"))
                .map(|(_, value)| value)
        })
        .collect()
}

/// A text filter is matched against the designations in the language the
/// request asks for, where the codes have that language, and against the
/// designations of the supplements in use; with no language asked for, in
/// the code system's own language.
async fn assert_text_filter_searches_the_language_asked_for(app: App) {
    let system = "http://example.org/4132/search/cs";
    let all = "http://example.org/4132/search/all";
    let listed = "http://example.org/4132/search/listed";
    let below = "http://example.org/4132/search/below";
    let french = "http://example.org/4132/search/fr";
    let mut concepts = code_system(
        system,
        "1",
        json!([
            {"code": "sum", "display": "Summary",
             "designation": [{"language": "de", "value": "Zusammenfassung"}]},
            {"code": "exch", "display": "Data Exchange",
             "designation": [{"language": "de", "value": "Datenaustausch"}],
             "concept": [{"code": "exch1", "display": "Data Exchange One"}]},
            {"code": "list", "display": "Subject List"}
        ]),
    );
    concepts["language"] = json!("en");
    concepts["hierarchyMeaning"] = json!("is-a");
    app.import(bundle(&[
        concepts,
        json!({"resourceType": "CodeSystem", "url": french, "version": "1",
               "status": "active", "content": "supplement", "supplements": system,
               "concept": [{"code": "sum",
                            "designation": [{"language": "fr", "value": "Sommaire"}]}]}),
        json!({"resourceType": "ValueSet", "url": all, "version": "1", "status": "active",
               "compose": {"include": [{"system": system}]}}),
        enumerating(listed, system, &["sum", "exch"]),
        json!({"resourceType": "ValueSet", "url": below, "version": "1", "status": "active",
               "compose": {"include": [{"system": system, "filter": [
                   {"property": "concept", "op": "is-a", "value": "exch"}]}]}}),
    ]))
    .await;
    let search = |url: &'static str, text: &'static str, extra: Value| {
        let mut entries = vec![
            json!({"name": "url", "valueUri": url}),
            json!({"name": "filter", "valueString": text}),
        ];
        entries.extend(extra.as_array().expect("array").iter().cloned());
        app.post_ok("/ValueSet/$expand", parameters(Value::Array(entries)))
    };
    let german = || json!([{"name": "displayLanguage", "valueCode": "de"}]);

    // The German designation matches when German is asked for, in a value
    // set of the whole code system, one that lists the code and one with a
    // filter; the display shown is the German one.
    for (url, text, code, display) in [
        (all, "zusammenfassung", "sum", "Zusammenfassung"),
        (listed, "datenaustausch", "exch", "Datenaustausch"),
        (below, "datenaustausch", "exch", "Datenaustausch"),
    ] {
        let response = search(url, text, german()).await;
        assert_eq!(expanded_codes(&response), [code], "{url}: {response}");
        assert_eq!(
            response["expansion"]["contains"][0]["display"], display,
            "{url}: {response}"
        );
        assert_eq!(response["expansion"]["total"], 1, "{url}: {response}");
    }
    // Not when no language is asked for, nor when English is.
    for extra in [
        json!([]),
        json!([{"name": "displayLanguage", "valueCode": "en"}]),
    ] {
        let response = search(all, "zusammenfassung", extra).await;
        assert!(expanded_codes(&response).is_empty(), "{response}");
    }
    // German is searched, so the English display is not.
    let response = search(all, "subject", german()).await;
    assert!(expanded_codes(&response).is_empty(), "{response}");
    let response = search(all, "subject", json!([])).await;
    assert_eq!(expanded_codes(&response), ["list"], "{response}");
    // A language no code has: the code system's own is searched.
    let dutch = json!([{"name": "displayLanguage", "valueCode": "nl"}]);
    let response = search(all, "subject", dutch).await;
    assert_eq!(expanded_codes(&response), ["list"], "{response}");

    // The designations of a supplement in use are searched in its language.
    let with_supplement = |language: Option<&str>| {
        let mut extra = vec![json!({"name": "useSupplement", "valueCanonical": french})];
        extra.extend(language.map(|l| json!({"name": "displayLanguage", "valueCode": l})));
        Value::Array(extra)
    };
    let response = search(all, "sommaire", with_supplement(Some("fr"))).await;
    assert_eq!(expanded_codes(&response), ["sum"], "{response}");
    assert_eq!(
        expansion_parameters(&response, "used-supplement"),
        [&json!(format!("{french}|1"))],
        "{response}"
    );
    let response = search(all, "sommaire", with_supplement(None)).await;
    assert!(expanded_codes(&response).is_empty(), "{response}");
    // Without the supplement there is no French to search.
    let response = search(
        all,
        "sommaire",
        json!([{"name": "displayLanguage", "valueCode": "fr"}]),
    )
    .await;
    assert!(expanded_codes(&response).is_empty(), "{response}");

    // The matches are counted and paged as an expansion is.
    let response = search(
        all,
        "a",
        json!([{"name": "displayLanguage", "valueCode": "de"},
               {"name": "count", "valueInteger": 1}, {"name": "offset", "valueInteger": 1}]),
    )
    .await;
    assert_eq!(expanded_codes(&response), ["exch"], "{response}");
    assert_eq!(response["expansion"]["total"], 2, "{response}");
}

// ── expansion parameters a value set declares on its compose ────────────────

fn compose_parameter(name: &str, key: &str, value: Value) -> Value {
    json!({"url": "http://hl7.org/fhir/StructureDefinition/valueset-expansion-parameter",
           "extension": [{"url": "name", "valueCode": name}, {"url": "value", key: value}]})
}

/// `system-version`, `versionsMatch` and `useSupplement` declared on a
/// compose apply to `$expand` and to `$validate-code` of that value set.
async fn assert_compose_expansion_parameters_apply(app: App) {
    let system = "http://example.org/4132/compose/cs";
    let dutch = "http://example.org/4132/compose/nl";
    let defaulted = "http://example.org/4132/compose/defaulted";
    let merged = "http://example.org/4132/compose/merged";
    let unmerged = "http://example.org/4132/compose/unmerged";
    let supplemented = "http://example.org/4132/compose/supplemented";
    let plain = "http://example.org/4132/compose/plain";
    let value_set = |url: &str, compose: Value| {
        json!({"resourceType": "ValueSet", "url": url, "version": "1", "status": "active",
               "compose": compose})
    };
    let both_versions = json!([
        {"system": system, "version": "1.0.0"},
        {"system": system, "version": "2.0.0"}
    ]);
    let excluding = json!([{"system": system, "version": "1.0.0", "concept": [{"code": "b"}]}]);
    app.import(bundle(&[
        code_system(
            system,
            "1.0.0",
            json!([{"code": "a", "display": "A"}, {"code": "b", "display": "B"},
                   {"code": "c", "display": "C"}]),
        ),
        code_system(
            system,
            "2.0.0",
            json!([{"code": "a", "display": "A"}, {"code": "b", "display": "B two"},
                   {"code": "d", "display": "D"}]),
        ),
        json!({"resourceType": "CodeSystem", "url": dutch, "version": "1",
               "status": "active", "content": "supplement", "supplements": system,
               "concept": [{"code": "a",
                            "designation": [{"language": "nl", "value": "Aa"}]}]}),
        value_set(
            defaulted,
            json!({"extension": [compose_parameter(
                       "system-version", "valueCanonical", json!(format!("{system}|1.0.0")))],
                   "include": [{"system": system}]}),
        ),
        value_set(
            merged,
            json!({"extension": [compose_parameter("versionsMatch", "valueString", json!("true"))],
                   "include": both_versions, "exclude": excluding}),
        ),
        value_set(unmerged, json!({"include": both_versions, "exclude": excluding})),
        value_set(
            supplemented,
            json!({"extension": [compose_parameter("useSupplement", "valueCanonical", json!(dutch))],
                   "include": [{"system": system, "version": "2.0.0"}]}),
        ),
        value_set(plain, json!({"include": [{"system": system, "version": "2.0.0"}]})),
    ]))
    .await;
    let expand = |url: &'static str, extra: Value| {
        let mut entries = vec![json!({"name": "url", "valueUri": url})];
        entries.extend(extra.as_array().expect("array").iter().cloned());
        app.post_ok("/ValueSet/$expand", parameters(Value::Array(entries)))
    };
    let validate = |url: &'static str, coding: Value| {
        app.post_ok(
            "/ValueSet/$validate-code",
            parameters(json!([
                {"name": "url", "valueUri": url},
                {"name": "coding", "valueCoding": coding}
            ])),
        )
    };

    // system-version: the value set's default decides the version of an
    // include that names none, and is echoed; the request's own wins.
    let response = expand(defaulted, json!([])).await;
    assert_eq!(expanded_codes(&response), ["a", "b", "c"], "{response}");
    assert_eq!(
        expansion_parameters(&response, "used-codesystem"),
        [&json!(format!("{system}|1.0.0"))],
        "{response}"
    );
    assert_eq!(
        response["expansion"]["parameter"]
            .as_array()
            .expect("parameters")
            .iter()
            .find(|p| p["name"] == "system-version"),
        Some(&json!({"name": "system-version", "valueUri": format!("{system}|1.0.0")})),
        "{response}"
    );
    let response = expand(
        defaulted,
        json!([{"name": "system-version", "valueUri": format!("{system}|2.0.0")}]),
    )
    .await;
    assert_eq!(expanded_codes(&response), ["a", "b", "d"], "{response}");

    // versionsMatch=true: the exclusion of `b` from version 1 takes it out
    // of version 2 too, in the expansion and in validation. Without it the
    // exclusion is of that version only.
    let response = expand(merged, json!([])).await;
    assert!(!expanded_codes(&response).contains(&"b"), "{response}");
    let response = validate(merged, json!({"system": system, "code": "b"})).await;
    assert_eq!(
        value(&response, "result"),
        Some(&json!(false)),
        "{response}"
    );
    let response = expand(unmerged, json!([])).await;
    assert!(expanded_codes(&response).contains(&"b"), "{response}");
    let response = validate(unmerged, json!({"system": system, "code": "b"})).await;
    assert_eq!(value(&response, "result"), Some(&json!(true)), "{response}");

    // useSupplement: the supplement is used, so its display is a valid one
    // and the expansion reports it.
    let dutch_display = json!({"system": system, "code": "a", "display": "Aa"});
    let response = validate(supplemented, dutch_display.clone()).await;
    assert_eq!(value(&response, "result"), Some(&json!(true)), "{response}");
    let response = validate(plain, dutch_display).await;
    assert_eq!(
        value(&response, "result"),
        Some(&json!(false)),
        "{response}"
    );
    let in_dutch = || json!([{"name": "displayLanguage", "valueCode": "nl"}]);
    let response = expand(supplemented, in_dutch()).await;
    assert_eq!(
        response["expansion"]["contains"][0]["display"], "Aa",
        "{response}"
    );
    assert_eq!(
        expansion_parameters(&response, "used-supplement"),
        [&json!(format!("{dutch}|1"))],
        "{response}"
    );
    assert!(
        expansion_parameters(&response, "useSupplement").is_empty(),
        "{response}"
    );
    let response = expand(plain, in_dutch()).await;
    assert_eq!(
        response["expansion"]["contains"][0]["display"], "A",
        "{response}"
    );
}

// ── supplements that imported value sets ask for ─────────────────────────────

/// A supplement an imported value set asks for applies to a value set that
/// has the codes of the supplemented code system only through that import,
/// and not to one that also includes the code system itself.
async fn assert_supplements_apply_through_imports(app: App) {
    let system = "http://example.org/4132/scope/cs";
    let dutch = "http://example.org/4132/scope/nl";
    let asking = "http://example.org/4132/scope/asking";
    let only_imports = "http://example.org/4132/scope/only-imports";
    let two_levels = "http://example.org/4132/scope/two-levels";
    let also_direct = "http://example.org/4132/scope/also-direct";
    let value_set = |url: &str, include: Value| {
        json!({"resourceType": "ValueSet", "url": url, "version": "1", "status": "active",
               "compose": {"include": include}})
    };
    let mut asks = value_set(asking, json!([{"system": system}]));
    asks["extension"] = json!([{
        "url": "http://hl7.org/fhir/StructureDefinition/valueset-supplement",
        "valueCanonical": dutch
    }]);
    app.import(bundle(&[
        code_system(system, "1", json!([{"code": "a", "display": "A"}])),
        json!({"resourceType": "CodeSystem", "url": dutch, "version": "1",
               "status": "active", "content": "supplement", "supplements": system,
               "concept": [{"code": "a",
                            "designation": [{"language": "nl", "value": "Aa"}]}]}),
        asks,
        value_set(only_imports, json!([{"valueSet": [asking]}])),
        value_set(two_levels, json!([{"valueSet": [only_imports]}])),
        value_set(
            also_direct,
            json!([{"system": system}, {"valueSet": [asking]}]),
        ),
    ]))
    .await;
    let expand = |url: &'static str| {
        app.post_ok(
            "/ValueSet/$expand",
            parameters(json!([
                {"name": "url", "valueUri": url},
                {"name": "displayLanguage", "valueCode": "nl"}
            ])),
        )
    };
    let validate = |url: &'static str| {
        app.post_ok(
            "/ValueSet/$validate-code",
            parameters(json!([
                {"name": "url", "valueUri": url},
                {"name": "coding",
                 "valueCoding": {"system": system, "code": "a", "display": "Aa"}}
            ])),
        )
    };
    for url in [asking, only_imports, two_levels] {
        let response = expand(url).await;
        assert_eq!(
            response["expansion"]["contains"][0]["display"], "Aa",
            "{url}: {response}"
        );
        assert_eq!(
            expansion_parameters(&response, "used-supplement"),
            [&json!(format!("{dutch}|1"))],
            "{url}: {response}"
        );
        let response = validate(url).await;
        assert_eq!(
            value(&response, "result"),
            Some(&json!(true)),
            "{url}: {response}"
        );
    }
    // Its own include of the code system does not get the supplement.
    let response = expand(also_direct).await;
    assert_eq!(
        response["expansion"]["contains"][0]["display"], "A",
        "{response}"
    );
    assert!(
        expansion_parameters(&response, "used-supplement").is_empty(),
        "{response}"
    );
    let response = validate(also_direct).await;
    assert_eq!(
        value(&response, "result"),
        Some(&json!(false)),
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
            // A database of its own: what is refused is known store-wide.
            $contract(App::Postgres(common::TestAppPg::new_isolated().await)).await;
        }
    )*};
}

on_both_stores! {
    assert_invalid_regex_is_named => invalid_regex_is_named_sqlite, invalid_regex_is_named_postgres;
    assert_circular_references_are_refused => circular_references_are_refused_sqlite, circular_references_are_refused_postgres;
    assert_lookup_returns_what_is_asked_for => lookup_returns_what_is_asked_for_sqlite, lookup_returns_what_is_asked_for_postgres;
    assert_supplement_with_code_system_url_is_refused => supplement_with_code_system_url_is_refused_sqlite, supplement_with_code_system_url_is_refused_postgres;
    assert_no_known_display_is_reported => no_known_display_is_reported_sqlite, no_known_display_is_reported_postgres;
    assert_draft_is_relative_to_the_value_set => draft_is_relative_to_the_value_set_sqlite, draft_is_relative_to_the_value_set_postgres;
    assert_unknown_system_is_not_guessed_around => unknown_system_is_not_guessed_around_sqlite, unknown_system_is_not_guessed_around_postgres;
    assert_infer_system_lookups_are_bounded => infer_system_lookups_are_bounded_sqlite, infer_system_lookups_are_bounded_postgres;
    assert_unknown_codes_in_a_definition_are_reported => unknown_codes_in_a_definition_are_reported_sqlite, unknown_codes_in_a_definition_are_reported_postgres;
    assert_unknown_code_confirmations_are_bounded => unknown_code_confirmations_are_bounded_sqlite, unknown_code_confirmations_are_bounded_postgres;
    assert_text_filter_searches_the_language_asked_for => text_filter_searches_the_language_asked_for_sqlite, text_filter_searches_the_language_asked_for_postgres;
    assert_compose_expansion_parameters_apply => compose_expansion_parameters_apply_sqlite, compose_expansion_parameters_apply_postgres;
    assert_supplements_apply_through_imports => supplements_apply_through_imports_sqlite, supplements_apply_through_imports_postgres;
}
