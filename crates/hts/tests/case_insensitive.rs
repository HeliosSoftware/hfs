//! Code systems that are not case sensitive, through the same HTTP contract on
//! both stores (#4130).
//!
//! * `CodeSystem.caseSensitive = false`, or no `caseSensitive` at all, makes
//!   `ALPHA`, `Alpha` and `alpha` one code. Only `true` makes case count.
//! * Only the ASCII letters are folded: `Ä` and `ä` stay different codes.
//! * A request, a value set or a supplement may write a code in any case; an
//!   answer names the code the way the code system writes it, except where it
//!   echoes the request.
//! * A supplement has the case sensitivity of the code system it supplements
//!   and is refused when it states another one.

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

    async fn put(&self, path: &str, body: Value) -> (StatusCode, Value) {
        let body = body.to_string();
        match self {
            #[cfg(feature = "sqlite")]
            Self::Sqlite(app) => app.put_fhir(path, body).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(app) => app.put_fhir(path, body, None).await,
        }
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

/// The codes of an expansion in order, nested ones included.
fn codes(response: &Value) -> Vec<String> {
    fn collect(contains: &Value, into: &mut Vec<String>) {
        for entry in contains.as_array().into_iter().flatten() {
            into.push(entry["code"].as_str().unwrap_or_default().to_string());
            collect(&entry["contains"], into);
        }
    }
    let mut found = Vec::new();
    collect(&response["expansion"]["contains"], &mut found);
    found
}

fn sorted(mut list: Vec<String>) -> Vec<String> {
    list.sort();
    list
}

fn issue_text(outcome: &Value) -> String {
    outcome["issue"][0]["details"]["text"]
        .as_str()
        .or_else(|| outcome["issue"][0]["diagnostics"].as_str())
        .unwrap_or_default()
        .to_string()
}

/// The message ids of the issues of a `$validate-code` answer.
fn message_ids(response: &Value) -> Vec<String> {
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
        .flat_map(|issue| issue["extension"].as_array().cloned().unwrap_or_default())
        .filter_map(|ext| ext["valueString"].as_str().map(str::to_string))
        .collect()
}

/// The canonicals of one contract. PostgreSQL apps share a database, so every
/// contract has its own.
struct Canonicals {
    root: String,
}

impl Canonicals {
    fn new() -> Self {
        Self {
            root: format!("http://example.org/case/{}", uuid::Uuid::new_v4()),
        }
    }

    fn url(&self, name: &str) -> String {
        format!("{}/{name}", self.root)
    }
}

/// The concepts of every code system of the contract: `Alpha` with the
/// children `Beta` (which has a child `Delta`) and `Gamma`, and codes that
/// test the edges of folding.
fn concepts() -> Value {
    json!([
        {"code": "Alpha", "display": "Alpha display", "concept": [
            {"code": "Beta", "display": "Beta display",
             "designation": [{"language": "fr", "value": "Bêta"}],
             "concept": [{"code": "Delta", "display": "Delta display"}]},
            {"code": "Gamma", "display": "Gamma display"}
        ]},
        {"code": "lower", "display": "Lower display"},
        {"code": "UPPER-1", "display": "Upper display"},
        {"code": "12345", "display": "Digits"},
        {"code": "ÄB", "display": "Non-ASCII"},
        {"code": "Old", "display": "Old display",
         "property": [{"code": "inactive", "valueBoolean": true}]}
    ])
}

fn code_system(url: &str, case_sensitive: Option<bool>) -> Value {
    let mut cs = json!({
        "resourceType": "CodeSystem", "url": url, "version": "1.0.0",
        "name": "CaseTest", "status": "active", "content": "complete",
        "hierarchyMeaning": "is-a",
        "property": [{"code": "inactive", "type": "boolean",
                      "uri": "http://hl7.org/fhir/concept-properties#inactive"}],
        "concept": concepts()
    });
    if let Some(value) = case_sensitive {
        cs["caseSensitive"] = json!(value);
    }
    cs
}

fn value_set(url: &str, compose: Value) -> Value {
    json!({
        "resourceType": "ValueSet", "url": url, "version": "1.0.0",
        "status": "active", "compose": compose
    })
}

fn bundle(resources: Vec<Value>) -> Value {
    json!({
        "resourceType": "Bundle", "type": "collection",
        "entry": resources.into_iter().map(|r| json!({"resource": r})).collect::<Vec<_>>()
    })
}

async fn lookup(app: &App, system: &str, code: &str) -> (StatusCode, Value) {
    app.post(
        "/CodeSystem/$lookup",
        parameters(json!([
            {"name": "system", "valueUri": system},
            {"name": "code", "valueCode": code}
        ])),
    )
    .await
}

async fn validate_in_code_system(app: &App, system: &str, code: &str) -> Value {
    app.post_ok(
        "/CodeSystem/$validate-code",
        parameters(json!([
            {"name": "url", "valueUri": system},
            {"name": "code", "valueCode": code}
        ])),
    )
    .await
}

async fn validate_in_value_set(app: &App, value_set: &str, system: &str, code: &str) -> Value {
    app.post_ok(
        "/ValueSet/$validate-code",
        parameters(json!([
            {"name": "url", "valueUri": value_set},
            {"name": "coding", "valueCoding": {"system": system, "code": code}}
        ])),
    )
    .await
}

async fn expand(app: &App, value_set: &str) -> Value {
    app.post_ok(
        "/ValueSet/$expand",
        parameters(json!([{"name": "url", "valueUri": value_set}])),
    )
    .await
}

async fn expand_inline(app: &App, value_set: Value) -> Value {
    app.post_ok(
        "/ValueSet/$expand",
        parameters(json!([{"name": "valueSet", "resource": value_set}])),
    )
    .await
}

async fn subsumes(app: &App, system: &str, a: &str, b: &str) -> (StatusCode, Value) {
    app.post(
        "/CodeSystem/$subsumes",
        parameters(json!([
            {"name": "system", "valueUri": system},
            {"name": "codeA", "valueCode": a},
            {"name": "codeB", "valueCode": b}
        ])),
    )
    .await
}

/// `$lookup`, `$validate-code` on a code system and `$subsumes`.
async fn assert_code_system_contract(app: App) {
    let names = Canonicals::new();
    let ci = names.url("ci");
    let cs = names.url("cs");
    let unstated = names.url("unstated");
    app.import(bundle(vec![
        code_system(&ci, Some(false)),
        code_system(&cs, Some(true)),
        code_system(&unstated, None),
    ]))
    .await;

    // ── $lookup ────────────────────────────────────────────────────────────
    for system in [&ci, &unstated] {
        for code in ["Beta", "beta", "BETA", "bEtA"] {
            let (status, response) = lookup(&app, system, code).await;
            assert_eq!(status, StatusCode::OK, "{system} {code}: {response}");
            assert_eq!(value(&response, "display"), "Beta display", "{code}");
            // The parent is named the way the code system writes it.
            let parents: Vec<&Value> = response["parameter"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|p| p["name"] == "property" && p["part"][0]["valueCode"] == "parent")
                .map(|p| &p["part"][1]["valueCode"])
                .collect();
            assert_eq!(parents, vec!["Alpha"], "{code}: {response}");
            let designations: Vec<&Value> = response["parameter"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|p| p["name"] == "designation")
                .flat_map(|p| p["part"].as_array().unwrap())
                .filter(|part| part["name"] == "value")
                .map(|part| &part["valueString"])
                .collect();
            assert!(
                designations.contains(&&json!("Bêta")),
                "{code}: the designations of the stored concept are returned: {response}"
            );
        }
        for (asked, display) in [("LOWER", "Lower display"), ("upper-1", "Upper display")] {
            let (status, response) = lookup(&app, system, asked).await;
            assert_eq!(status, StatusCode::OK, "{asked}: {response}");
            assert_eq!(value(&response, "display"), display);
        }
        // Only the ASCII letters are folded.
        let (status, response) = lookup(&app, system, "Äb").await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(value(&response, "display"), "Non-ASCII");
        let (status, _) = lookup(&app, system, "äb").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "Ä and ä are different codes");
        let (status, _) = lookup(&app, system, "äB").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "Ä and ä are different codes");
        let (status, _) = lookup(&app, system, "nothing").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    // A case sensitive code system has the code as written only. Asking in
    // every case, in either order, gets the same answers (nothing remembered
    // for one spelling answers for another).
    for _ in 0..2 {
        let (status, _) = lookup(&app, &cs, "beta").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = lookup(&app, &cs, "Beta").await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = lookup(&app, &cs, "BETA").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = lookup(&app, &cs, "Äb").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    // ── CodeSystem/$validate-code ──────────────────────────────────────────
    for system in [&ci, &unstated] {
        let response = validate_in_code_system(&app, system, "gamma").await;
        assert_eq!(value(&response, "result"), true, "{response}");
        assert_eq!(value(&response, "code"), "gamma", "the request is echoed");
        assert_eq!(value(&response, "normalized-code"), "Gamma");
        assert_eq!(value(&response, "display"), "Gamma display");
        assert_eq!(message_ids(&response), vec!["CODE_CASE_DIFFERENCE"]);

        let response = validate_in_code_system(&app, system, "Gamma").await;
        assert_eq!(value(&response, "result"), true);
        assert!(
            values(&response, "normalized-code").is_empty(),
            "{response}"
        );
        assert!(message_ids(&response).is_empty(), "{response}");

        let response = validate_in_code_system(&app, system, "äb").await;
        assert_eq!(value(&response, "result"), false, "{response}");
    }
    let response = validate_in_code_system(&app, &cs, "gamma").await;
    assert_eq!(value(&response, "result"), false, "{response}");
    assert!(values(&response, "normalized-code").is_empty());

    // The display check, and what is known about the concept, use the stored
    // concept.
    let response = app
        .post_ok(
            "/CodeSystem/$validate-code",
            parameters(json!([
                {"name": "url", "valueUri": ci},
                {"name": "code", "valueCode": "BETA"},
                {"name": "display", "valueString": "Bêta"}
            ])),
        )
        .await;
    assert_eq!(
        value(&response, "result"),
        true,
        "a designation is a display: {response}"
    );
    let response = validate_in_code_system(&app, &ci, "OLD").await;
    assert_eq!(value(&response, "result"), true, "{response}");
    assert_eq!(value(&response, "inactive"), true, "{response}");

    // ── $subsumes ──────────────────────────────────────────────────────────
    for system in [&ci, &unstated] {
        for (a, b, outcome) in [
            ("alpha", "BETA", "subsumes"),
            ("ALPHA", "delta", "subsumes"),
            ("beta", "alpha", "subsumed-by"),
            ("beta", "BETA", "equivalent"),
            ("beta", "Beta", "equivalent"),
            ("gamma", "beta", "not-subsumed"),
        ] {
            let (status, response) = subsumes(&app, system, a, b).await;
            assert_eq!(status, StatusCode::OK, "{a} {b}: {response}");
            assert_eq!(value(&response, "outcome"), outcome, "{a} {b}");
        }
    }
    let (status, response) = subsumes(&app, &cs, "Alpha", "Beta").await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(value(&response, "outcome"), "subsumes");
    let (status, response) = subsumes(&app, &cs, "alpha", "Beta").await;
    assert!(
        status.is_client_error(),
        "alpha is not a code: {status} {response}"
    );
    assert!(issue_text(&response).contains("alpha"), "{response}");
}

/// `$expand` and `ValueSet/$validate-code`.
async fn assert_value_set_contract(app: App) {
    let names = Canonicals::new();
    let ci = names.url("ci");
    let cs = names.url("cs");
    let list = names.url("vs-list");
    let cs_list = names.url("vs-cs-list");
    let is_a = names.url("vs-is-a");
    let in_list = names.url("vs-in");
    let not_in = names.url("vs-not-in");
    let exclude = names.url("vs-exclude");
    let exclude_filter = names.url("vs-exclude-filter");
    let all = names.url("vs-all");
    app.import(bundle(vec![
        code_system(&ci, Some(false)),
        code_system(&cs, Some(true)),
        // The same code three times, in three spellings, and one that is
        // not a code in any case.
        value_set(
            &list,
            json!({"include": [{"system": ci, "concept": [
                {"code": "alpha"}, {"code": "ALPHA"}, {"code": "Alpha"},
                {"code": "BETA"}, {"code": "äb"}, {"code": "12345"}, {"code": "nothing"}
            ]}]}),
        ),
        value_set(
            &cs_list,
            json!({"include": [{"system": cs, "concept": [
                {"code": "alpha"}, {"code": "Beta"}
            ]}]}),
        ),
        value_set(
            &is_a,
            json!({"include": [{"system": ci, "filter": [
                {"property": "concept", "op": "is-a", "value": "BETA"}
            ]}]}),
        ),
        value_set(
            &in_list,
            json!({"include": [{"system": ci, "filter": [
                {"property": "concept", "op": "in", "value": "gamma,LOWER,nothing"}
            ]}]}),
        ),
        value_set(
            &not_in,
            json!({"include": [{"system": ci, "filter": [
                {"property": "concept", "op": "not-in", "value": "alpha,BETA,gamma,delta,old,äb"}
            ]}]}),
        ),
        value_set(
            &exclude,
            json!({
                "include": [{"system": ci}],
                "exclude": [{"system": ci, "concept": [{"code": "BETA"}, {"code": "lower"}]}]
            }),
        ),
        value_set(
            &exclude_filter,
            json!({
                "include": [{"system": ci}],
                "exclude": [{"system": ci, "filter": [
                    {"property": "concept", "op": "is-a", "value": "alpha"}
                ]}]
            }),
        ),
        value_set(&all, json!({"include": [{"system": ci}]})),
    ]))
    .await;

    // ── $expand: the codes are the code system's, each once ────────────────
    // Twice: the second answer may come from a cache.
    for _ in 0..2 {
        assert_eq!(
            sorted(codes(&expand(&app, &list).await)),
            ["12345", "Alpha", "Beta"]
        );
        assert_eq!(codes(&expand(&app, &cs_list).await), ["Beta"]);
        assert_eq!(sorted(codes(&expand(&app, &is_a).await)), ["Beta", "Delta"]);
        assert_eq!(
            sorted(codes(&expand(&app, &in_list).await)),
            ["Gamma", "lower"]
        );
        assert_eq!(
            sorted(codes(&expand(&app, &not_in).await)),
            ["12345", "UPPER-1", "lower", "ÄB"],
            "äb is not ÄB, so ÄB stays"
        );
        assert_eq!(
            sorted(codes(&expand(&app, &exclude).await)),
            ["12345", "Alpha", "Delta", "Gamma", "Old", "UPPER-1", "ÄB"]
        );
        assert_eq!(
            sorted(codes(&expand(&app, &exclude_filter).await)),
            ["12345", "Old", "UPPER-1", "lower", "ÄB"]
        );
    }

    // A page of an enumerated value set (which both stores build straight
    // from the compose) has the stored codes too.
    let response = app
        .post_ok(
            "/ValueSet/$expand",
            parameters(json!([
                {"name": "url", "valueUri": list},
                {"name": "count", "valueInteger": 2},
                {"name": "offset", "valueInteger": 0}
            ])),
        )
        .await;
    let page = codes(&response);
    assert_eq!(page.len(), 2, "{response}");
    assert!(
        page.iter()
            .all(|c| ["12345", "Alpha", "Beta"].contains(&c.as_str())),
        "{response}"
    );
    assert_eq!(response["expansion"]["total"], 3, "{response}");

    // An inline value set is read the same way.
    let inline = value_set(
        &names.url("inline"),
        json!({
            "include": [{"system": ci, "concept": [{"code": "gamma"}, {"code": "DELTA"}]}],
            "exclude": [{"system": ci, "concept": [{"code": "Delta"}]}]
        }),
    );
    assert_eq!(codes(&expand_inline(&app, inline).await), ["Gamma"]);
    let inline = value_set(
        &names.url("inline-filter"),
        json!({"include": [{"system": ci, "filter": [
            {"property": "concept", "op": "descendent-of", "value": "alpha"}
        ]}]}),
    );
    assert_eq!(
        sorted(codes(&expand_inline(&app, inline).await)),
        ["Beta", "Delta", "Gamma"]
    );
    // A case sensitive code system takes the filter value as written.
    let inline = value_set(
        &names.url("inline-cs"),
        json!({"include": [{"system": cs, "filter": [
            {"property": "concept", "op": "is-a", "value": "alpha"}
        ]}]}),
    );
    assert!(codes(&expand_inline(&app, inline).await).is_empty());

    // The implicit value set of a concept and its descendants: one value
    // set, whatever the case of the code in its URL.
    for root in ["Beta", "BETA", "beta"] {
        let implicit = format!("{ci}?fhir_vs=isa/{root}");
        for _ in 0..2 {
            assert_eq!(
                sorted(codes(&expand(&app, &implicit).await)),
                ["Beta", "Delta"],
                "{implicit}"
            );
        }
        for (code, valid) in [
            ("delta", true),
            ("Delta", true),
            ("BETA", true),
            ("gamma", false),
        ] {
            let response = validate_in_value_set(&app, &implicit, &ci, code).await;
            assert_eq!(
                value(&response, "result"),
                valid,
                "{implicit} {code}: {response}"
            );
        }
    }
    let all_of_ci = format!("{ci}?fhir_vs");
    let response = validate_in_value_set(&app, &all_of_ci, &ci, "upper-1").await;
    assert_eq!(value(&response, "result"), true, "{response}");
    let response = validate_in_value_set(&app, &all_of_ci, &ci, "äb").await;
    assert_eq!(value(&response, "result"), false, "{response}");
    let implicit = format!("{cs}?fhir_vs=isa/Beta");
    assert_eq!(
        sorted(codes(&expand(&app, &implicit).await)),
        ["Beta", "Delta"]
    );
    let response = validate_in_value_set(&app, &implicit, &cs, "delta").await;
    assert_eq!(value(&response, "result"), false, "{response}");
    let response = validate_in_value_set(&app, &implicit, &cs, "Delta").await;
    assert_eq!(value(&response, "result"), true, "{response}");
    let implicit = format!("{cs}?fhir_vs=isa/BETA");
    let response = validate_in_value_set(&app, &implicit, &cs, "Delta").await;
    assert_eq!(value(&response, "result"), false, "{response}");

    // ── ValueSet/$validate-code ────────────────────────────────────────────
    for (url, code, valid) in [
        (&list, "ALPHA", true),
        (&list, "beta", true),
        (&list, "Beta", true),
        (&list, "gamma", false),
        (&list, "ÄB", false),
        (&is_a, "delta", true),
        (&is_a, "BETA", true),
        (&is_a, "alpha", false),
        (&in_list, "GAMMA", true),
        (&in_list, "Lower", true),
        (&in_list, "beta", false),
        (&not_in, "upper-1", true),
        (&not_in, "Äb", true),
        (&not_in, "GAMMA", false),
        (&exclude, "beta", false),
        (&exclude, "LOWER", false),
        (&exclude, "gamma", true),
        (&exclude_filter, "delta", false),
        (&exclude_filter, "old", true),
        (&all, "upper-1", true),
        (&all, "äb", false),
    ] {
        let response = validate_in_value_set(&app, url, &ci, code).await;
        assert_eq!(
            value(&response, "result"),
            valid,
            "{url} {code}: {response}"
        );
        assert_eq!(value(&response, "code"), code, "the request is echoed");
    }
    // Case sensitive: only the code as written.
    let response = validate_in_value_set(&app, &cs_list, &cs, "beta").await;
    assert_eq!(value(&response, "result"), false, "{response}");
    let response = validate_in_value_set(&app, &cs_list, &cs, "Beta").await;
    assert_eq!(value(&response, "result"), true, "{response}");
    // `alpha` is listed but is not a code of the case sensitive code system.
    let response = validate_in_value_set(&app, &cs_list, &cs, "alpha").await;
    assert_eq!(value(&response, "result"), false, "{response}");
    let response = validate_in_value_set(&app, &cs_list, &cs, "Alpha").await;
    assert_eq!(value(&response, "result"), false, "{response}");

    // A code in another case is the stored concept: its display, and that it
    // is inactive.
    let response = validate_in_value_set(&app, &all, &ci, "gamma").await;
    assert_eq!(value(&response, "display"), "Gamma display", "{response}");
    assert_eq!(value(&response, "normalized-code"), "Gamma", "{response}");
    assert!(
        message_ids(&response).contains(&"CODE_CASE_DIFFERENCE".to_string()),
        "{response}"
    );
    let response = validate_in_value_set(&app, &all, &ci, "OLD").await;
    assert_eq!(value(&response, "result"), true, "{response}");
    assert_eq!(value(&response, "inactive"), true, "{response}");
    // A code that is in the code system, in another case, and not in the
    // value set is not reported as unknown to the code system.
    let response = validate_in_value_set(&app, &list, &ci, "GAMMA").await;
    assert_eq!(value(&response, "result"), false);
    assert!(
        !message_ids(&response)
            .iter()
            .any(|id| id.starts_with("Unknown_Code")),
        "{response}"
    );

    // ── $batch-validate-code ───────────────────────────────────────────────
    let response = app
        .post_ok(
            "/ValueSet/$batch-validate-code",
            parameters(json!([
                {"name": "validation", "resource": parameters(json!([
                    {"name": "url", "valueUri": list},
                    {"name": "coding", "valueCoding": {"system": ci, "code": "BETA"}}
                ]))},
                {"name": "validation", "resource": parameters(json!([
                    {"name": "url", "valueUri": list},
                    {"name": "coding", "valueCoding": {"system": ci, "code": "äb"}}
                ]))}
            ])),
        )
        .await;
    let results: Vec<&Value> = response["parameter"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["name"] == "validation")
        .map(|p| value(&p["resource"], "result"))
        .collect();
    assert_eq!(results, vec![&json!(true), &json!(false)], "{response}");
}

/// A code system that has codes of its own that differ only by case (`m` and
/// `M`, `pH` and `PH`), whether it states `caseSensitive: false` or nothing:
/// each code is found as written, a spelling that is neither is not a guess
/// among them, and `$expand` and `ValueSet/$validate-code` agree.
async fn assert_colliding_codes_contract(app: App) {
    let names = Canonicals::new();
    for (name, case_sensitive) in [("unstated", None), ("stated", Some(false))] {
        let system = names.url(name);
        let only_m = names.url(&format!("{name}-only-m"));
        let all = names.url(&format!("{name}-all"));
        let lists_ph = names.url(&format!("{name}-ph"));
        let mut resource = json!({
            "resourceType": "CodeSystem", "url": system, "version": "1.0.0",
            "status": "active", "content": "complete",
            "concept": [
                {"code": "m", "display": "metre"},
                {"code": "M", "display": "mega"},
                {"code": "pH", "display": "acidity"},
                {"code": "PH", "display": "pulmonary hypertension"},
                {"code": "Alpha", "display": "Alpha display"}
            ]
        });
        if let Some(value) = case_sensitive {
            resource["caseSensitive"] = json!(value);
        }
        app.import(bundle(vec![
            resource,
            value_set(
                &only_m,
                json!({"include": [{"system": system, "concept": [{"code": "m"}]}]}),
            ),
            value_set(&all, json!({"include": [{"system": system}]})),
            value_set(
                &lists_ph,
                json!({"include": [{"system": system, "concept": [
                    {"code": "ph"}, {"code": "ALPHA"}
                ]}]}),
            ),
        ]))
        .await;

        // The code system: every stored code is itself.
        for (code, display) in [
            ("m", "metre"),
            ("M", "mega"),
            ("pH", "acidity"),
            ("PH", "pulmonary hypertension"),
        ] {
            let (status, response) = lookup(&app, &system, code).await;
            assert_eq!(status, StatusCode::OK, "{name} {code}: {response}");
            assert_eq!(value(&response, "display"), display, "{name} {code}");
            let response = validate_in_code_system(&app, &system, code).await;
            assert_eq!(
                value(&response, "result"),
                true,
                "{name} {code}: {response}"
            );
            assert_eq!(value(&response, "display"), display, "{name} {code}");
            assert!(
                values(&response, "normalized-code").is_empty(),
                "{response}"
            );
        }
        // `ph` and `Ph` could be either concept: neither.
        for code in ["ph", "Ph"] {
            let (status, response) = lookup(&app, &system, code).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{name} {code}: {response}");
            let response = validate_in_code_system(&app, &system, code).await;
            assert_eq!(
                value(&response, "result"),
                false,
                "{name} {code}: {response}"
            );
            let (status, response) = subsumes(&app, &system, code, "pH").await;
            assert!(
                status.is_client_error(),
                "{name} {code}: {status} {response}"
            );
        }
        // A code with one other spelling is still found.
        let response = validate_in_code_system(&app, &system, "ALPHA").await;
        assert_eq!(value(&response, "result"), true, "{name}: {response}");
        assert_eq!(value(&response, "normalized-code"), "Alpha");

        // The value set that lists `m` has `m`, not `M`.
        for _ in 0..2 {
            assert_eq!(codes(&expand(&app, &only_m).await), ["m"], "{name}");
            let response = validate_in_value_set(&app, &only_m, &system, "m").await;
            assert_eq!(value(&response, "result"), true, "{name}: {response}");
            let response = validate_in_value_set(&app, &only_m, &system, "M").await;
            assert_eq!(value(&response, "result"), false, "{name}: {response}");
            assert!(
                values(&response, "normalized-code").is_empty(),
                "{response}"
            );
            assert!(
                !response.to_string().contains("metre"),
                "{name}: the answer is not about another concept: {response}"
            );
        }
        // A compose that writes `ph` selects neither `pH` nor `PH`.
        assert_eq!(codes(&expand(&app, &lists_ph).await), ["Alpha"], "{name}");

        // `$expand` and `ValueSet/$validate-code` agree on every spelling,
        // and the display is the one of the concept asked for.
        for (value_set, members) in [
            (&all, vec!["Alpha", "M", "PH", "m", "pH"]),
            (&only_m, vec!["m"]),
            (&lists_ph, vec!["Alpha"]),
        ] {
            assert_eq!(
                sorted(codes(&expand(&app, value_set).await)),
                members,
                "{name}"
            );
            for code in ["m", "M", "pH", "PH", "ph", "Ph", "alpha", "ALPHA", "Alpha"] {
                // The member the code means, if any: itself when it is a
                // code, else its one other spelling.
                let meant = if ["m", "M", "pH", "PH", "Alpha"].contains(&code) {
                    Some(code)
                } else if code.eq_ignore_ascii_case("alpha") {
                    Some("Alpha")
                } else {
                    None
                };
                let expected = meant.is_some_and(|stored| members.contains(&stored));
                let response = validate_in_value_set(&app, value_set, &system, code).await;
                assert_eq!(
                    value(&response, "result"),
                    expected,
                    "{name} {value_set} {code}: {response}"
                );
            }
        }
        let response = validate_in_value_set(&app, &all, &system, "M").await;
        assert_eq!(value(&response, "display"), "mega", "{name}: {response}");

        // A supplement entry is about the concept its code means in the code
        // system: `M` says nothing about `m`, `ph` nothing about `pH` or
        // `PH`, and `ALPHA` is `Alpha`.
        let supp = names.url(&format!("{name}-supp"));
        app.import(bundle(vec![json!({
            "resourceType": "CodeSystem", "url": supp, "version": "0.1.0",
            "status": "active", "content": "supplement", "supplements": system,
            "property": [{"code": "band", "type": "code"}],
            "concept": [
                {"code": "M", "display": "Mega (supplement)",
                 "designation": [{"language": "nl", "value": "mega-nl"}],
                 "property": [{"code": "band", "valueCode": "big"}]},
                {"code": "ph", "display": "Ph (supplement)",
                 "designation": [{"language": "nl", "value": "ph-nl"}],
                 "property": [{"code": "band", "valueCode": "unclear"}]},
                {"code": "ALPHA",
                 "designation": [{"language": "nl", "value": "alfa"}],
                 "property": [{"code": "band", "valueCode": "first"}]}
            ]
        })]))
        .await;
        for (code, designation, band) in [
            ("m", None, None),
            ("M", Some("mega-nl"), Some("big")),
            ("pH", None, None),
            ("PH", None, None),
            ("Alpha", Some("alfa"), Some("first")),
            ("alpha", Some("alfa"), Some("first")),
        ] {
            let (status, response) = app
                .post(
                    "/CodeSystem/$lookup",
                    parameters(json!([
                        {"name": "system", "valueUri": system},
                        {"name": "code", "valueCode": code},
                        {"name": "useSupplement", "valueCanonical": supp}
                    ])),
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{name} {code}: {response}");
            let text = response.to_string();
            for (other, _) in [("mega-nl", ()), ("ph-nl", ()), ("alfa", ())] {
                assert_eq!(
                    text.contains(other),
                    designation == Some(other),
                    "{name} {code} {other}: {response}"
                );
            }
            for other in ["big", "unclear", "first"] {
                assert_eq!(
                    text.contains(&format!("\"valueCode\":\"{other}\"")),
                    band == Some(other),
                    "{name} {code} {other}: {response}"
                );
            }
        }
        // The display the supplement gives `M` is not a display of `m`.
        for (code, valid) in [("M", true), ("m", false)] {
            let response = app
                .post_ok(
                    "/CodeSystem/$validate-code",
                    parameters(json!([
                        {"name": "url", "valueUri": system},
                        {"name": "code", "valueCode": code},
                        {"name": "display", "valueString": "Mega (supplement)"},
                        {"name": "useSupplement", "valueCanonical": supp}
                    ])),
                )
                .await;
            assert_eq!(
                value(&response, "result"),
                valid,
                "{name} {code}: {response}"
            );
        }
        for (code, display) in [("pH", "Ph (supplement)"), ("PH", "Ph (supplement)")] {
            let response = app
                .post_ok(
                    "/CodeSystem/$validate-code",
                    parameters(json!([
                        {"name": "url", "valueUri": system},
                        {"name": "code", "valueCode": code},
                        {"name": "display", "valueString": display},
                        {"name": "useSupplement", "valueCanonical": supp}
                    ])),
                )
                .await;
            assert_eq!(
                value(&response, "result"),
                false,
                "{name} {code}: {response}"
            );
        }
        // The same in an expansion with the supplement's designations and
        // properties.
        let response = app
            .post_ok(
                "/ValueSet/$expand",
                parameters(json!([
                    {"name": "url", "valueUri": all},
                    {"name": "useSupplement", "valueCanonical": supp},
                    {"name": "includeDesignations", "valueBoolean": true},
                    {"name": "property", "valueString": "band"}
                ])),
            )
            .await;
        let entries = response["expansion"]["contains"].as_array().unwrap();
        assert_eq!(entries.len(), 5, "{response}");
        for entry in entries {
            let code = entry["code"].as_str().unwrap();
            let text = entry.to_string();
            for (owner, said) in [
                ("M", "mega-nl"),
                ("M", "big"),
                ("Alpha", "alfa"),
                ("Alpha", "first"),
                ("", "ph-nl"),
                ("", "unclear"),
            ] {
                assert_eq!(
                    text.contains(&format!("\"{said}\"")),
                    code == owner,
                    "{name} {code} {said}: {response}"
                );
            }
        }
    }
}

/// The note about the case of a code names the version of the code system
/// that was validated, not the latest one.
async fn assert_the_note_names_the_version_validated(app: App) {
    let names = Canonicals::new();
    let ci = names.url("ci");
    let mut newer = code_system(&ci, Some(false));
    newer["version"] = json!("2.0.0");
    app.import(bundle(vec![code_system(&ci, Some(false)), newer]))
        .await;
    for version in ["1.0.0", "2.0.0"] {
        let response = app
            .post_ok(
                "/CodeSystem/$validate-code",
                parameters(json!([
                    {"name": "url", "valueUri": ci},
                    {"name": "version", "valueString": version},
                    {"name": "code", "valueCode": "beta"}
                ])),
            )
            .await;
        assert_eq!(value(&response, "result"), true, "{response}");
        let text = response.to_string();
        assert!(
            text.contains(&format!(
                "the code system '{ci}|{version}' is case insensitive"
            )),
            "{version}: {response}"
        );
    }
}

/// Every form of `$validate-code` input, and the answers for a version that
/// is not stored: a code written in another case gets the answer of the code
/// as the code system writes it, plus the note about its case when it is
/// valid.
async fn assert_every_input_form_contract(app: App) {
    let names = Canonicals::new();
    let ci = names.url("ci");
    let all = names.url("vs-all");
    app.import(bundle(vec![
        code_system(&ci, Some(false)),
        value_set(&all, json!({"include": [{"system": ci}]})),
    ]))
    .await;

    let note = "CODE_CASE_DIFFERENCE".to_string();
    let forms = |code: &str| -> Vec<(&'static str, &'static str, Value)> {
        let cc = json!({"coding": [
            {"system": ci, "code": code},
            {"system": ci, "code": "Gamma"}
        ]});
        vec![
            (
                "cs code",
                "/CodeSystem/$validate-code",
                json!([
                {"name": "url", "valueUri": ci}, {"name": "code", "valueCode": code}]),
            ),
            (
                "cs coding",
                "/CodeSystem/$validate-code",
                json!([
                {"name": "coding", "valueCoding": {"system": ci, "code": code}}]),
            ),
            (
                "cs codeableConcept",
                "/CodeSystem/$validate-code",
                json!([
                {"name": "url", "valueUri": ci}, {"name": "codeableConcept", "valueCodeableConcept": cc}]),
            ),
            (
                "cs code, version not stored",
                "/CodeSystem/$validate-code",
                json!([
                {"name": "url", "valueUri": ci}, {"name": "version", "valueString": "9.9.9"},
                {"name": "code", "valueCode": code}]),
            ),
            (
                "cs coding, version not stored",
                "/CodeSystem/$validate-code",
                json!([
                {"name": "coding", "valueCoding": {"system": ci, "version": "9.9.9", "code": code}}]),
            ),
            (
                "vs code",
                "/ValueSet/$validate-code",
                json!([
                {"name": "url", "valueUri": all}, {"name": "system", "valueUri": ci},
                {"name": "code", "valueCode": code}]),
            ),
            (
                "vs coding",
                "/ValueSet/$validate-code",
                json!([
                {"name": "url", "valueUri": all},
                {"name": "coding", "valueCoding": {"system": ci, "code": code}}]),
            ),
            (
                "vs codeableConcept",
                "/ValueSet/$validate-code",
                json!([
                {"name": "url", "valueUri": all},
                {"name": "codeableConcept", "valueCodeableConcept": cc}]),
            ),
            (
                "vs code, version not stored",
                "/ValueSet/$validate-code",
                json!([
                {"name": "url", "valueUri": all}, {"name": "system", "valueUri": ci},
                {"name": "systemVersion", "valueString": "9.9.9"},
                {"name": "code", "valueCode": code}]),
            ),
            (
                "vs coding, version not stored",
                "/ValueSet/$validate-code",
                json!([
                {"name": "url", "valueUri": all},
                {"name": "coding", "valueCoding": {"system": ci, "version": "9.9.9", "code": code}}]),
            ),
            (
                "vs code, system inferred",
                "/ValueSet/$validate-code",
                json!([
                {"name": "url", "valueUri": all}, {"name": "inferSystem", "valueBoolean": true},
                {"name": "code", "valueCode": code}]),
            ),
        ]
    };
    for other in ["beta", "BETA"] {
        for ((form, path, exact), (_, _, written)) in forms("Beta").into_iter().zip(forms(other)) {
            let (exact_status, exact) = app.post(path, parameters(exact)).await;
            let (status, answer) = app.post(path, parameters(written)).await;
            assert_eq!(status, exact_status, "{form} {other}: {answer}");
            if !status.is_success() {
                continue;
            }
            assert_eq!(
                values(&answer, "result"),
                values(&exact, "result"),
                "{form} {other}: {answer} instead of {exact}"
            );
            let mut ids = message_ids(&answer);
            ids.retain(|id| *id != note);
            assert_eq!(
                ids,
                message_ids(&exact),
                "{form} {other}: {answer} instead of {exact}"
            );
            if value(&answer, "result") == true {
                assert!(
                    message_ids(&answer).contains(&note),
                    "{form} {other}: the note is missing in {answer}"
                );
            }
        }
    }

    // The limit on the codings of one CodeableConcept is applied to codes in
    // any case alike.
    let many: Vec<Value> = (0..101)
        .map(|_| json!({"system": ci, "code": "beta"}))
        .collect();
    let (status, answer) = app
        .post(
            "/ValueSet/$validate-code",
            parameters(json!([
                {"name": "url", "valueUri": all},
                {"name": "codeableConcept", "valueCodeableConcept": {"coding": many}}
            ])),
        )
        .await;
    assert!(status.is_client_error(), "{status} {answer}");
}

/// Supplements of a code system that is not case sensitive.
async fn assert_supplement_contract(app: App) {
    let names = Canonicals::new();
    let ci = names.url("ci");
    let cs = names.url("cs");
    let supp = names.url("supp");
    let supp_cs = names.url("supp-cs");
    let supp_agrees = names.url("supp-agrees");
    let supp_wrong = names.url("supp-wrong");
    let supp_wrong_cs = names.url("supp-wrong-cs");
    let all = names.url("vs-all");
    let supplement = |url: &str, base: &str, case_sensitive: Option<bool>| {
        let mut resource = json!({
            "resourceType": "CodeSystem", "url": url, "version": "0.1.0",
            "status": "active", "content": "supplement", "supplements": base,
            "property": [{"code": "band", "type": "code"}],
            "concept": [
                {"code": "BETA",
                 "designation": [{"language": "nl", "value": "bèta"}],
                 "property": [{"code": "band", "valueCode": "second"}]},
                {"code": "gamma",
                 "designation": [{"language": "nl", "value": "gamma (nl)"}]}
            ]
        });
        if let Some(value) = case_sensitive {
            resource["caseSensitive"] = json!(value);
        }
        resource
    };
    app.import(bundle(vec![
        code_system(&ci, Some(false)),
        code_system(&cs, Some(true)),
        supplement(&supp, &ci, None),
        supplement(&supp_cs, &cs, None),
        supplement(&supp_agrees, &ci, Some(false)),
        supplement(&supp_wrong, &ci, Some(true)),
        supplement(&supp_wrong_cs, &cs, Some(false)),
        value_set(&all, json!({"include": [{"system": ci}]})),
    ]))
    .await;

    let lookup_with = |system: String, code: &'static str, supplement: String| {
        let app = &app;
        async move {
            app.post(
                "/CodeSystem/$lookup",
                parameters(json!([
                    {"name": "system", "valueUri": system},
                    {"name": "code", "valueCode": code},
                    {"name": "useSupplement", "valueCanonical": supplement}
                ])),
            )
            .await
        }
    };
    let designation_values = |response: &Value| -> Vec<String> {
        response["parameter"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| p["name"] == "designation")
            .flat_map(|p| p["part"].as_array().unwrap())
            .filter(|part| part["name"] == "value")
            .filter_map(|part| part["valueString"].as_str().map(str::to_string))
            .collect()
    };
    let band = |response: &Value| -> Vec<Value> {
        response["parameter"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| p["name"] == "property" && p["part"][0]["valueCode"] == "band")
            .map(|p| p["part"][1].clone())
            .collect()
    };

    // The supplement writes `BETA` and `gamma`; the code system `Beta` and
    // `Gamma`; the request anything.
    for supplement in [&supp, &supp_agrees] {
        for code in ["Beta", "beta", "BETA"] {
            let (status, response) = lookup_with(ci.clone(), code, supplement.clone()).await;
            assert_eq!(status, StatusCode::OK, "{code}: {response}");
            assert!(
                designation_values(&response).contains(&"bèta".to_string()),
                "{code}: {response}"
            );
            // The value keeps the type the supplement gives it.
            assert_eq!(
                band(&response),
                vec![json!({"name": "value", "valueCode": "second"})],
                "{code}: {response}"
            );
        }
        let (status, response) = lookup_with(ci.clone(), "GAMMA", supplement.clone()).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert!(designation_values(&response).contains(&"gamma (nl)".to_string()));
    }
    // A supplement of a case sensitive code system is matched as written:
    // `BETA` and `gamma` are not codes of that code system.
    let (status, response) = lookup_with(cs.clone(), "Beta", supp_cs.clone()).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert!(!designation_values(&response).contains(&"bèta".to_string()));
    assert!(band(&response).is_empty(), "{response}");

    // $expand with the supplement's designations.
    let response = app
        .post_ok(
            "/ValueSet/$expand",
            parameters(json!([
                {"name": "url", "valueUri": all},
                {"name": "useSupplement", "valueCanonical": supp},
                {"name": "includeDesignations", "valueBoolean": true}
            ])),
        )
        .await;
    let entry = |code: &str| -> Value {
        response["expansion"]["contains"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["code"] == code)
            .cloned()
            .unwrap_or_else(|| panic!("{code} missing in {response}"))
    };
    let designations_of = |code: &str| -> Vec<String> {
        entry(code)["designation"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|d| d["value"].as_str().map(str::to_string))
            .collect()
    };
    assert!(
        designations_of("Beta").contains(&"bèta".to_string()),
        "{response}"
    );
    assert!(
        designations_of("Gamma").contains(&"gamma (nl)".to_string()),
        "{response}"
    );

    // $validate-code with a display only the supplement has.
    let response = app
        .post_ok(
            "/CodeSystem/$validate-code",
            parameters(json!([
                {"name": "url", "valueUri": ci},
                {"name": "code", "valueCode": "beta"},
                {"name": "display", "valueString": "bèta"},
                {"name": "useSupplement", "valueCanonical": supp}
            ])),
        )
        .await;
    assert_eq!(value(&response, "result"), true, "{response}");
    assert_eq!(value(&response, "normalized-code"), "Beta", "{response}");
    assert!(
        message_ids(&response).contains(&"CODE_CASE_DIFFERENCE".to_string()),
        "{response}"
    );

    // A supplement that states another case sensitivity than its code system
    // is refused by every operation that is asked to use it.
    for (system, supplement, code) in [(&ci, &supp_wrong, "Beta"), (&cs, &supp_wrong_cs, "Beta")] {
        let (status, response) = lookup_with(system.clone(), code, supplement.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
        assert_eq!(response["resourceType"], "OperationOutcome");
        let text = issue_text(&response);
        assert!(text.contains(supplement.as_str()), "{text}");
        assert!(text.contains("caseSensitive"), "{text}");

        let (status, response) = app
            .post(
                "/ValueSet/$expand",
                parameters(json!([
                    {"name": "valueSet", "resource": value_set(
                        &names.url("inline"), json!({"include": [{"system": system}]}))},
                    {"name": "useSupplement", "valueCanonical": supplement}
                ])),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
        assert!(
            issue_text(&response).contains("caseSensitive"),
            "{response}"
        );

        let (status, response) = app
            .post(
                "/CodeSystem/$validate-code",
                parameters(json!([
                    {"name": "url", "valueUri": system},
                    {"name": "code", "valueCode": code},
                    {"name": "useSupplement", "valueCanonical": supplement}
                ])),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
        assert!(
            issue_text(&response).contains("caseSensitive"),
            "{response}"
        );
    }
}

/// A write that changes `caseSensitive` is seen at once: nothing remembered
/// about the code system or about an earlier answer outlives it.
async fn assert_a_write_changes_the_rule(app: App) {
    let names = Canonicals::new();
    let url = names.url("changing");
    let list = names.url("vs-list");
    let id = format!("case-{}", uuid::Uuid::new_v4().simple());
    let resource = |case_sensitive: bool| {
        let mut cs = code_system(&url, Some(case_sensitive));
        cs["id"] = json!(id);
        cs
    };
    let (status, response) = app.put(&format!("/CodeSystem/{id}"), resource(true)).await;
    assert!(status.is_success(), "{status} {response}");
    app.import(bundle(vec![value_set(
        &list,
        json!({"include": [{"system": url, "concept": [{"code": "beta"}]}]}),
    )]))
    .await;

    let (status, _) = lookup(&app, &url, "beta").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(codes(&expand(&app, &list).await).is_empty());
    let (status, response) = subsumes(&app, &url, "alpha", "beta").await;
    assert!(status.is_client_error(), "{status} {response}");

    let (status, response) = app.put(&format!("/CodeSystem/{id}"), resource(false)).await;
    assert!(status.is_success(), "{status} {response}");
    let (status, response) = lookup(&app, &url, "beta").await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(codes(&expand(&app, &list).await), ["Beta"]);
    let (status, response) = subsumes(&app, &url, "alpha", "beta").await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(value(&response, "outcome"), "subsumes");

    let (status, response) = app.put(&format!("/CodeSystem/{id}"), resource(true)).await;
    assert!(status.is_success(), "{status} {response}");
    let (status, _) = lookup(&app, &url, "beta").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(codes(&expand(&app, &list).await).is_empty());
    let (status, response) = subsumes(&app, &url, "alpha", "beta").await;
    assert!(status.is_client_error(), "{status} {response}");
}

/// `$closure`: a concept sent in another case is the concept the code system
/// has, and relates to the others as that concept does.
async fn assert_closure_contract(app: App) {
    let names = Canonicals::new();
    let ci = names.url("ci");
    let cs = names.url("cs");
    app.import(bundle(vec![
        code_system(&ci, Some(false)),
        code_system(&cs, Some(true)),
    ]))
    .await;
    let closure = |name: String, system: String, codes: Vec<&'static str>| {
        let app = &app;
        async move {
            let mut entries = vec![json!({"name": "name", "valueString": name})];
            entries.extend(codes.into_iter().map(
                |code| json!({"name": "concept", "valueCoding": {"system": system, "code": code}}),
            ));
            app.post_ok("/ConceptMap/$closure", parameters(Value::Array(entries)))
                .await
        }
    };
    let pairs = |response: &Value| -> Vec<(String, String)> {
        let mut found = Vec::new();
        for group in response["group"].as_array().into_iter().flatten() {
            for element in group["element"].as_array().into_iter().flatten() {
                for target in element["target"].as_array().into_iter().flatten() {
                    found.push((
                        element["code"].as_str().unwrap_or_default().to_string(),
                        target["code"].as_str().unwrap_or_default().to_string(),
                    ));
                }
            }
        }
        found.sort();
        found
    };

    let table = format!("case-{}", uuid::Uuid::new_v4().simple());
    closure(table.clone(), ci.clone(), vec![]).await;
    let response = closure(table.clone(), ci.clone(), vec!["ALPHA", "delta", "12345"]).await;
    assert_eq!(
        pairs(&response),
        vec![("Delta".to_string(), "Alpha".to_string())],
        "{response}"
    );
    // The same concepts again, in other spellings, add nothing.
    let response = closure(table.clone(), ci.clone(), vec!["alpha", "DELTA"]).await;
    assert!(pairs(&response).is_empty(), "{response}");
    let response = closure(table.clone(), ci.clone(), vec!["beta"]).await;
    assert_eq!(
        pairs(&response),
        vec![
            ("Beta".to_string(), "Alpha".to_string()),
            ("Delta".to_string(), "Beta".to_string())
        ],
        "{response}"
    );

    // Case sensitive: `alpha` is not `Alpha`.
    let table = format!("case-{}", uuid::Uuid::new_v4().simple());
    closure(table.clone(), cs.clone(), vec![]).await;
    let response = closure(table.clone(), cs.clone(), vec!["alpha", "Delta"]).await;
    assert!(pairs(&response).is_empty(), "{response}");
    let response = closure(table, cs, vec!["Alpha"]).await;
    assert_eq!(
        pairs(&response),
        vec![("Delta".to_string(), "Alpha".to_string())],
        "{response}"
    );
}

#[cfg(feature = "sqlite")]
mod sqlite {
    use super::*;

    fn app() -> App {
        // A database file, as a server has: what is remembered about a code
        // system is remembered per file.
        App::Sqlite(common::TestApp::with_resource_store())
    }

    #[tokio::test]
    async fn code_system_operations() {
        assert_code_system_contract(app()).await;
    }

    #[tokio::test]
    async fn value_set_operations() {
        assert_value_set_contract(app()).await;
    }

    #[tokio::test]
    async fn supplements() {
        assert_supplement_contract(app()).await;
    }

    #[tokio::test]
    async fn codes_that_differ_only_by_case() {
        assert_colliding_codes_contract(app()).await;
    }

    #[tokio::test]
    async fn every_input_form() {
        assert_every_input_form_contract(app()).await;
    }

    #[tokio::test]
    async fn the_note_names_the_version_validated() {
        assert_the_note_names_the_version_validated(app()).await;
    }

    #[tokio::test]
    async fn a_write_changes_the_rule() {
        assert_a_write_changes_the_rule(app()).await;
    }

    #[tokio::test]
    async fn closure() {
        assert_closure_contract(app()).await;
    }

    /// The in-memory store, which remembers nothing about a code system.
    #[tokio::test]
    async fn in_memory_store() {
        assert_code_system_contract(App::Sqlite(common::TestApp::new())).await;
        assert_value_set_contract(App::Sqlite(common::TestApp::new())).await;
    }
}

#[cfg(feature = "postgres")]
mod postgres {
    use super::*;

    async fn app() -> App {
        App::Postgres(common::TestAppPg::new().await)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn code_system_operations() {
        assert_code_system_contract(app().await).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn value_set_operations() {
        assert_value_set_contract(app().await).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn supplements() {
        assert_supplement_contract(app().await).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn codes_that_differ_only_by_case() {
        assert_colliding_codes_contract(app().await).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn every_input_form() {
        assert_every_input_form_contract(app().await).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_note_names_the_version_validated() {
        assert_the_note_names_the_version_validated(app().await).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_write_changes_the_rule() {
        assert_a_write_changes_the_rule(app().await).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn closure() {
        assert_closure_contract(app().await).await;
    }

    use helios_hts::backends::postgres::schema::{CODE_CASE_INDEX, CODE_CASE_PROBE_SQL};

    async fn raw_client(url: &str) -> tokio_postgres::Client {
        let (client, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls)
            .await
            .expect("connect to the test database");
        tokio::spawn(connection);
        client
    }

    /// Both branches of the statement that finds a stored spelling are index
    /// lookups: the planner can answer it without reading `concepts`.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_stored_spelling_is_found_through_indexes() {
        let url = common::TestAppPg::isolated_database_url().await;
        let _app = common::TestAppPg::connect(&url).await;
        let client = raw_client(&url).await;
        // An empty table is read sequentially whatever indexes it has; the
        // question is whether the indexes can serve the statement.
        client
            .batch_execute("SET enable_seqscan = off")
            .await
            .unwrap();
        let rows = client
            .query(
                &format!("EXPLAIN {CODE_CASE_PROBE_SQL}"),
                &[&"cs", &vec!["a".to_string()], &vec!["a".to_string()]],
            )
            .await
            .unwrap();
        let plan: Vec<String> = rows.iter().map(|row| row.get(0)).collect();
        let plan = plan.join("\n");
        assert!(plan.contains(CODE_CASE_INDEX), "{plan}");
        assert!(plan.contains("concepts_system_id_code_key"), "{plan}");
        assert!(!plan.contains("Seq Scan"), "{plan}");
    }

    /// A database from before the index: the first start builds it and drops
    /// the stored expansions, later starts do nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_index_is_built_once_on_an_existing_database() {
        let url = common::TestAppPg::isolated_database_url().await;
        let names = Canonicals::new();
        let ci = names.url("ci");
        let list = names.url("vs-list");
        let client = raw_client(&url).await;
        let index_exists = || async {
            client
                .query_one(
                    "SELECT EXISTS(SELECT 1 FROM pg_indexes WHERE indexname = $1)",
                    &[&CODE_CASE_INDEX],
                )
                .await
                .unwrap()
                .get::<_, bool>(0)
        };
        let stored_expansions = || async {
            client
                .query_one("SELECT COUNT(*) FROM value_set_expansions", &[])
                .await
                .unwrap()
                .get::<_, i64>(0)
        };

        {
            let app = App::Postgres(common::TestAppPg::connect(&url).await);
            assert!(index_exists().await);
            app.import(bundle(vec![
                code_system(&ci, Some(false)),
                value_set(
                    &list,
                    json!({"include": [{"system": ci, "concept": [{"code": "Alpha"}]}]}),
                ),
            ]))
            .await;
            assert_eq!(codes(&expand(&app, &list).await), ["Alpha"]);
            assert!(stored_expansions().await > 0, "the expansion was stored");
            // As an older release left it.
            client
                .batch_execute(&format!("DROP INDEX {CODE_CASE_INDEX}"))
                .await
                .unwrap();
        }
        {
            let app = App::Postgres(common::TestAppPg::connect(&url).await);
            assert!(index_exists().await);
            assert_eq!(stored_expansions().await, 0, "computed under the old rule");
            let (status, response) = lookup(&app, &ci, "ALPHA").await;
            assert_eq!(status, StatusCode::OK, "{response}");
            assert_eq!(codes(&expand(&app, &list).await), ["Alpha"]);
        }
        let before = stored_expansions().await;
        assert!(before > 0);
        {
            let _app = common::TestAppPg::connect(&url).await;
            assert!(index_exists().await);
            assert_eq!(
                stored_expansions().await,
                before,
                "nothing is dropped again"
            );
        }
    }
}
