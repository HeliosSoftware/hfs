//! A CodeSystem (or supplement) sent with a request as `tx-resource` is used
//! for that request by every operation, as `CodeSystemAsParameter` in the
//! terminology capabilities says, and by that request only (issue #4179).
//!
//! The same scenarios run on SQLite and, with `--features postgres`, on
//! PostgreSQL:
//!   `cargo test -p helios-hts --features postgres --test supplied_code_systems`

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use helios_hts::backends::supplied::{
    MAX_SUPPLIED_CODE_SYSTEMS, MAX_SUPPLIED_CONCEPTS, MAX_SUPPLIED_WORK, Overlay, REFERENCE_WORK,
    Supplied,
};
use helios_hts::traits::{TerminologyBackend, ValueSetOperations};
use helios_hts::types::ValidateCodeRequest;
use helios_persistence::tenant::TenantContext;
use serde_json::{Value, json};

/// What the scenarios need of a test application.
trait App {
    async fn post(&self, path: &str, body: String) -> (StatusCode, Value);
    async fn get(&self, path: &str) -> (StatusCode, Value);
    async fn import(&self, bundle: &str);
}

#[cfg(feature = "sqlite")]
impl App for common::TestApp {
    async fn post(&self, path: &str, body: String) -> (StatusCode, Value) {
        self.post_fhir(path, body).await
    }
    async fn get(&self, path: &str) -> (StatusCode, Value) {
        self.get_fhir(path).await
    }
    async fn import(&self, bundle: &str) {
        self.import_bundle_ok(bundle).await;
    }
}

#[cfg(feature = "postgres")]
impl App for common::TestAppPg {
    async fn post(&self, path: &str, body: String) -> (StatusCode, Value) {
        self.post_fhir(path, body).await
    }
    async fn get(&self, path: &str) -> (StatusCode, Value) {
        self.get_fhir(path).await
    }
    async fn import(&self, bundle: &str) {
        self.import_bundle_ok(bundle).await;
    }
}

/// The supplied code system: `a`, the inactive `b`, the abstract `c` with
/// `c1` under it, and `d`.
fn code_system(url: &str, version: &str) -> Value {
    json!({
        "resourceType": "CodeSystem",
        "url": url,
        "version": version,
        "name": "Supplied",
        "status": "active",
        "content": "complete",
        "caseSensitive": true,
        "hierarchyMeaning": "is-a",
        "property": [
            {"code": "inactive", "type": "boolean",
             "uri": "http://hl7.org/fhir/concept-properties#inactive"},
            {"code": "notSelectable", "type": "boolean",
             "uri": "http://hl7.org/fhir/concept-properties#notSelectable"},
            {"code": "weight", "type": "string"},
        ],
        "concept": [
            {"code": "a", "display": "Alpha", "definition": "The first",
             "designation": [{"language": "de", "value": "Alfa"}],
             "property": [{"code": "weight", "valueString": "light"}]},
            {"code": "b", "display": "Beta",
             "property": [{"code": "inactive", "valueBoolean": true}]},
            {"code": "c", "display": "Gamma",
             "property": [{"code": "notSelectable", "valueBoolean": true}],
             "concept": [{"code": "c1", "display": "Gamma one",
                          "property": [{"code": "weight", "valueString": "heavy"}]}]},
            {"code": "d", "display": "Delta"},
        ],
    })
}

fn bundle(resources: &[Value]) -> String {
    let entries: Vec<Value> = resources.iter().map(|r| json!({"resource": r})).collect();
    json!({"resourceType": "Bundle", "type": "collection", "entry": entries}).to_string()
}

fn value_set(url: &str, include: Value) -> Value {
    json!({"resourceType": "ValueSet", "url": url, "version": "1.0.0", "status": "active",
           "compose": {"include": include}})
}

fn parameters(entries: Vec<Value>) -> String {
    json!({"resourceType": "Parameters", "parameter": entries}).to_string()
}

fn tx(resource: &Value) -> Value {
    json!({"name": "tx-resource", "resource": resource})
}

fn uri(name: &str, value: &str) -> Value {
    json!({"name": name, "valueUri": value})
}

fn code(name: &str, value: &str) -> Value {
    json!({"name": name, "valueCode": value})
}

/// The codes of an expansion, a `>` for every level they are nested.
fn codes(response: &Value) -> Vec<String> {
    fn walk(entries: &Value, depth: usize, out: &mut Vec<String>) {
        for entry in entries.as_array().into_iter().flatten() {
            out.push(format!(
                "{}{}",
                ">".repeat(depth),
                entry["code"].as_str().unwrap_or("?")
            ));
            walk(&entry["contains"], depth + 1, out);
        }
    }
    let mut out = Vec::new();
    walk(&response["expansion"]["contains"], 0, &mut out);
    out
}

fn param<'a>(response: &'a Value, name: &str) -> Option<&'a Value> {
    response["parameter"]
        .as_array()?
        .iter()
        .find(|p| p["name"] == name)
}

fn result(response: &Value) -> Option<bool> {
    param(response, "result")?["valueBoolean"].as_bool()
}

/// `$expand` of a value set whose only code system comes with the request:
/// inline, and stored (by url and by id).
async fn expands_a_value_set_over_a_supplied_code_system(app: &impl App, base: &str) {
    let cs_url = format!("{base}/cs");
    let vs_url = format!("{base}/vs");
    let supplied = code_system(&cs_url, "1.0.0");
    app.import(&bundle(&[value_set(&vs_url, json!([{"system": cs_url}]))]))
        .await;

    let inline = json!({"resourceType": "ValueSet", "status": "active",
                        "compose": {"include": [{"system": cs_url}]}});
    for target in [
        json!({"name": "valueSet", "resource": inline}),
        uri("url", &vs_url),
    ] {
        let (status, body) = app
            .post(
                "/ValueSet/$expand",
                parameters(vec![target.clone(), tx(&supplied)]),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        // An inline compose over an is-a hierarchy is nested by default, a
        // value set named by its url is not: as for stored code systems.
        let nested = target["name"] == "valueSet";
        let expected: &[&str] = if nested {
            &["a", "b", "c", ">c1", "d"]
        } else {
            &["a", "b", "c", "c1", "d"]
        };
        assert_eq!(codes(&body), expected, "{body}");
        assert_eq!(body["expansion"]["total"], 5, "{body}");
        let contains = body["expansion"]["contains"].as_array().unwrap();
        assert_eq!(contains[0]["display"], "Alpha", "{body}");
        assert_eq!(contains[1]["inactive"], true, "{body}");
        assert_eq!(contains[2]["abstract"], true, "{body}");
        let used = body["expansion"]["parameter"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "used-codesystem" && p["valueUri"] == format!("{cs_url}|1.0.0"));
        assert!(used, "{body}");

        // Restrictions, the text filter and paging apply to the codes of
        // the supplied code system as to stored ones.
        let (status, body) = app
            .post(
                "/ValueSet/$expand",
                parameters(vec![
                    target.clone(),
                    tx(&supplied),
                    json!({"name": "activeOnly", "valueBoolean": true}),
                    json!({"name": "excludeNested", "valueBoolean": true}),
                ]),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(codes(&body), ["a", "c", "c1", "d"], "{body}");
        assert_eq!(body["expansion"]["total"], 4, "{body}");

        let (status, body) = app
            .post(
                "/ValueSet/$expand",
                parameters(vec![
                    target.clone(),
                    tx(&supplied),
                    json!({"name": "excludeNested", "valueBoolean": true}),
                    json!({"name": "offset", "valueInteger": 1}),
                    json!({"name": "count", "valueInteger": 2}),
                ]),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(codes(&body), ["b", "c"], "{body}");
        assert_eq!(body["expansion"]["total"], 5, "{body}");

        let (status, body) = app
            .post(
                "/ValueSet/$expand",
                parameters(vec![
                    target,
                    tx(&supplied),
                    json!({"name": "filter", "valueString": "gamma"}),
                    json!({"name": "excludeNested", "valueBoolean": true}),
                ]),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(codes(&body), ["c", "c1"], "{body}");
    }

    // A filter of the value set is answered from the supplied hierarchy.
    let below_c = json!({"resourceType": "ValueSet", "status": "active", "compose": {"include": [
        {"system": cs_url, "filter": [{"property": "concept", "op": "is-a", "value": "c"}]}]}});
    let (status, body) = app
        .post(
            "/ValueSet/$expand",
            parameters(vec![
                json!({"name": "valueSet", "resource": below_c}),
                tx(&supplied),
                json!({"name": "excludeNested", "valueBoolean": true}),
            ]),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(codes(&body), ["c", "c1"], "{body}");
}

type Answer = (StatusCode, Value);

/// The four operations on a value set and its code system, with nothing
/// supplied.
async fn alone(app: &impl App, vs_url: &str, cs_url: &str) -> (Answer, Answer, Answer, Answer) {
    let expand = parameters(vec![uri("url", vs_url)]);
    let validate = parameters(vec![
        uri("url", vs_url),
        uri("system", cs_url),
        code("code", "a"),
    ]);
    let lookup = parameters(vec![uri("system", cs_url), code("code", "a")]);
    // Without what differs between any two expansions.
    let mut expansion = app.post("/ValueSet/$expand", expand).await;
    if let Some(made) = expansion.1["expansion"].as_object_mut() {
        made.remove("identifier");
        made.remove("timestamp");
    }
    (
        expansion,
        app.post("/ValueSet/$validate-code", validate).await,
        app.post("/CodeSystem/$validate-code", lookup.clone()).await,
        app.post("/CodeSystem/$lookup", lookup).await,
    )
}

/// The display and version `$lookup` of code `a` gives.
async fn looked_up(
    app: &impl App,
    cs_url: &str,
    version: Option<&str>,
    supplied: Vec<Value>,
) -> (String, String) {
    let mut entries = vec![uri("system", cs_url), code("code", "a")];
    if let Some(version) = version {
        entries.push(json!({"name": "version", "valueString": version}));
    }
    entries.extend(supplied.iter().map(tx));
    let (status, body) = app.post("/CodeSystem/$lookup", parameters(entries)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let text = |name: &str| {
        param(&body, name).unwrap()["valueString"]
            .as_str()
            .unwrap()
            .to_string()
    };
    (text("display"), text("version"))
}

/// A request that supplies a code system leaves nothing behind: the next
/// request, which supplies nothing, is answered as before it.
async fn a_supplied_code_system_is_gone_after_the_request(app: &impl App, base: &str) {
    let cs_url = format!("{base}/cs");
    let vs_url = format!("{base}/vs");
    let supplied = code_system(&cs_url, "1.0.0");
    app.import(&bundle(&[value_set(&vs_url, json!([{"system": cs_url}]))]))
        .await;

    let before = alone(app, &vs_url, &cs_url).await;
    assert_ne!(before.3.0, StatusCode::OK, "{:?}", before.3);
    assert_ne!(result(&before.1.1), Some(true), "{:?}", before.1);

    // The same requests, with the code system. Twice: the second time the
    // answers could come from a cache.
    for _ in 0..2 {
        let with = |mut body: Vec<Value>| {
            body.push(tx(&supplied));
            parameters(body)
        };
        let (status, body) = app
            .post("/ValueSet/$expand", with(vec![uri("url", &vs_url)]))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["expansion"]["total"], 5, "{body}");
        for (path, url) in [
            ("/ValueSet/$validate-code", &vs_url),
            ("/CodeSystem/$validate-code", &cs_url),
        ] {
            let (status, body) = app
                .post(
                    path,
                    with(vec![
                        uri("url", url),
                        uri("system", &cs_url),
                        code("code", "a"),
                    ]),
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{path}: {body}");
            assert_eq!(result(&body), Some(true), "{path}: {body}");
        }
        let (status, body) = app
            .post(
                "/CodeSystem/$lookup",
                with(vec![uri("system", &cs_url), code("code", "a")]),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    let after = alone(app, &vs_url, &cs_url).await;
    assert_eq!(before, after, "a request without tx-resource changed");

    // And nothing was stored.
    let (status, body) = app.get(&format!("/CodeSystem?url={cs_url}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 0, "{body}");
}

/// `$lookup`, `$validate-code` and `$subsumes` on a supplied code system.
async fn code_system_operations_use_a_supplied_code_system(app: &impl App, base: &str) {
    let cs_url = format!("{base}/cs");
    let supplied = code_system(&cs_url, "1.0.0");

    let (status, body) = app
        .post(
            "/CodeSystem/$lookup",
            parameters(vec![
                uri("system", &cs_url),
                code("code", "c1"),
                code("property", "parent"),
                code("property", "weight"),
                tx(&supplied),
            ]),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(param(&body, "display").unwrap()["valueString"], "Gamma one");
    assert_eq!(param(&body, "version").unwrap()["valueString"], "1.0.0");
    let properties: Vec<(String, String)> = body["parameter"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["name"] == "property")
        .map(|p| {
            let part = |name: &str| {
                p["part"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|part| part["name"] == name)
                    .cloned()
                    .unwrap_or_default()
            };
            let value = part("value");
            (
                part("code")["valueCode"].as_str().unwrap().to_string(),
                value["valueCode"]
                    .as_str()
                    .or(value["valueString"].as_str())
                    .unwrap_or_default()
                    .to_string(),
            )
        })
        .collect();
    assert!(
        properties.contains(&("parent".into(), "c".into())),
        "{body}"
    );
    assert!(
        properties.contains(&("weight".into(), "heavy".into())),
        "{body}"
    );

    let validate = |code_value: &str, display: Option<&str>| {
        let mut entries = vec![uri("url", &cs_url), code("code", code_value), tx(&supplied)];
        if let Some(display) = display {
            entries.push(json!({"name": "display", "valueString": display}));
        }
        parameters(entries)
    };
    let (status, body) = app
        .post("/CodeSystem/$validate-code", validate("a", Some("Alpha")))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(result(&body), Some(true), "{body}");
    assert_eq!(param(&body, "version").unwrap()["valueString"], "1.0.0");
    let (_, body) = app
        .post("/CodeSystem/$validate-code", validate("a", Some("Wrong")))
        .await;
    assert_eq!(result(&body), Some(false), "{body}");
    let (_, body) = app
        .post("/CodeSystem/$validate-code", validate("zz", None))
        .await;
    assert_eq!(result(&body), Some(false), "{body}");
    assert!(
        param(&body, "message").unwrap()["valueString"]
            .as_str()
            .unwrap()
            .contains("Unknown code 'zz'"),
        "{body}"
    );

    for (a, b, outcome) in [
        ("c", "c1", "subsumes"),
        ("c1", "c", "subsumed-by"),
        ("a", "c1", "not-subsumed"),
        ("a", "a", "equivalent"),
    ] {
        let (status, body) = app
            .post(
                "/CodeSystem/$subsumes",
                parameters(vec![
                    uri("system", &cs_url),
                    code("codeA", a),
                    code("codeB", b),
                    tx(&supplied),
                ]),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            param(&body, "outcome").unwrap()["valueCode"],
            outcome,
            "{a} {b}: {body}"
        );
    }

    // In a batch the code system is sent once, for all the validations.
    let (status, body) = app
        .post(
            "/CodeSystem/$batch-validate-code",
            parameters(vec![
                tx(&supplied),
                json!({"name": "validation", "resource": {"resourceType": "Parameters",
                    "parameter": [uri("url", &cs_url), code("code", "d")]}}),
                json!({"name": "validation", "resource": {"resourceType": "Parameters",
                    "parameter": [uri("url", &cs_url), code("code", "zz")]}}),
            ]),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let results: Vec<Option<bool>> = body["parameter"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["name"] == "validation")
        .map(|p| result(&p["resource"]))
        .collect();
    assert_eq!(results, [Some(true), Some(false)], "{body}");
}

/// What a reference means when the code system is both supplied and stored:
/// the store answers for the versions it holds, the request adds versions.
async fn the_request_adds_to_the_store(app: &impl App, base: &str) {
    let cs_url = format!("{base}/cs");
    let stored = |version: &str, display: &str| {
        json!({"resourceType": "CodeSystem", "url": cs_url, "version": version,
               "status": "active", "content": "complete",
               "concept": [{"code": "a", "display": display}]})
    };
    app.import(&bundle(&[
        stored("1.0.0", "Stored one"),
        stored("2.0.0", "Stored two"),
    ]))
    .await;
    let pair = |d: &str, v: &str| (d.to_string(), v.to_string());

    // Nothing supplied: the store.
    assert_eq!(
        looked_up(app, &cs_url, None, vec![]).await,
        pair("Stored two", "2.0.0")
    );
    // A url and version the store holds, with other content: the stored one
    // answers. A request does not redefine stored content.
    let other = stored("2.0.0", "Supplied two");
    assert_eq!(
        looked_up(app, &cs_url, Some("2.0.0"), vec![other.clone()]).await,
        pair("Stored two", "2.0.0")
    );
    assert_eq!(
        looked_up(app, &cs_url, None, vec![other.clone()]).await,
        pair("Stored two", "2.0.0")
    );
    assert_eq!(
        looked_up(app, &cs_url, Some("1.0.0"), vec![other]).await,
        pair("Stored one", "1.0.0")
    );
    // A version the store does not hold is the supplied one, by its version
    // and without one.
    let newer = stored("3.0.0", "Supplied three");
    assert_eq!(
        looked_up(app, &cs_url, Some("3.0.0"), vec![newer.clone()]).await,
        pair("Supplied three", "3.0.0")
    );
    assert_eq!(
        looked_up(app, &cs_url, None, vec![newer.clone()]).await,
        pair("Supplied three", "3.0.0")
    );
    assert_eq!(
        looked_up(app, &cs_url, Some("1.0.0"), vec![newer]).await,
        pair("Stored one", "1.0.0")
    );
    // Without a version, the highest version supplied, also when the store
    // has a higher one.
    let older = stored("1.5.0", "Supplied one and a half");
    assert_eq!(
        looked_up(app, &cs_url, None, vec![older]).await,
        pair("Supplied one and a half", "1.5.0")
    );
    // A copy of what is stored adds nothing: the store answers as without it.
    assert_eq!(
        looked_up(app, &cs_url, None, vec![stored("1.0.0", "Stored one")]).await,
        pair("Stored two", "2.0.0")
    );
    // Many versions of one url cost one read of the store, not one each: more
    // than the request's budget of store reads are answered.
    let many: Vec<Value> = (0..100)
        .map(|n| stored(&format!("0.{n}.0"), "Old"))
        .collect();
    assert_eq!(
        looked_up(app, &cs_url, None, many).await,
        pair("Old", "0.99.0")
    );
    // And the store is what it was.
    assert_eq!(
        looked_up(app, &cs_url, None, vec![]).await,
        pair("Stored two", "2.0.0")
    );

    // One version supplied twice with different content is refused.
    let (status, body) = app
        .post(
            "/CodeSystem/$lookup",
            parameters(vec![
                uri("system", &cs_url),
                code("code", "a"),
                tx(&stored("3.0.0", "One")),
                tx(&stored("3.0.0", "Another")),
            ]),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

/// A value set over a stored and a supplied code system: one expansion, with
/// one total, paged through in one order; and a code of either is validated.
async fn a_value_set_mixes_stored_and_supplied_code_systems(app: &impl App, base: &str) {
    let stored_url = format!("{base}/stored");
    let cs_url = format!("{base}/cs");
    let vs_url = format!("{base}/vs");
    let supplied = code_system(&cs_url, "1.0.0");
    let stored = json!({"resourceType": "CodeSystem", "url": stored_url, "version": "1.0.0",
        "status": "active", "content": "complete",
        "concept": [{"code": "s1", "display": "Stored one"}, {"code": "s2", "display": "Stored two"},
                    {"code": "s3", "display": "Stored three"}]});
    app.import(&bundle(&[
        stored,
        value_set(
            &vs_url,
            json!([{"system": cs_url, "concept": [{"code": "a"}, {"code": "d"}]},
                   {"system": stored_url},
                   {"system": cs_url, "filter": [
                       {"property": "concept", "op": "is-a", "value": "c"}]}]),
        ),
    ]))
    .await;
    let all = ["a", "d", "s1", "s2", "s3", "c", "c1"];
    let expand = |extra: Vec<Value>| {
        let mut entries = vec![
            uri("url", &vs_url),
            tx(&supplied),
            json!({"name": "excludeNested", "valueBoolean": true}),
        ];
        entries.extend(extra);
        parameters(entries)
    };
    let (status, body) = app.post("/ValueSet/$expand", expand(vec![])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(codes(&body), all, "{body}");
    assert_eq!(body["expansion"]["total"], 7, "{body}");

    // Every page of two, from every offset, is that list cut at the offset.
    for offset in 0..=7usize {
        let (status, body) = app
            .post(
                "/ValueSet/$expand",
                expand(vec![
                    json!({"name": "offset", "valueInteger": offset}),
                    json!({"name": "count", "valueInteger": 2}),
                ]),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let page: Vec<&str> = all.iter().skip(offset).take(2).copied().collect();
        assert_eq!(codes(&body), page, "offset {offset}: {body}");
        assert_eq!(body["expansion"]["total"], 7, "offset {offset}: {body}");
    }

    for (system, value, expected) in [
        (&cs_url, "c1", true),
        (&cs_url, "b", false),
        (&stored_url, "s2", true),
        (&stored_url, "zz", false),
    ] {
        let (status, body) = app
            .post(
                "/ValueSet/$validate-code",
                parameters(vec![
                    uri("url", &vs_url),
                    uri("system", system),
                    code("code", value),
                    tx(&supplied),
                ]),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(result(&body), Some(expected), "{system} {value}: {body}");
    }
}

/// A supplement sent with the request is the one the request uses, also
/// when another version of it is stored.
async fn a_supplied_supplement_is_used(app: &impl App, base: &str) {
    let cs_url = format!("{base}/cs");
    let supplement_url = format!("{base}/supplement");
    let supplement = |version: &str, value: &str| {
        json!({"resourceType": "CodeSystem", "url": supplement_url, "version": version,
               "status": "active", "content": "supplement", "supplements": cs_url,
               "concept": [{"code": "a", "designation": [{"language": "nl", "value": value}]}]})
    };
    app.import(&bundle(&[
        code_system(&cs_url, "1.0.0"),
        supplement("1.0.0", "opgeslagen"),
    ]))
    .await;
    let inline = json!({"resourceType": "ValueSet", "status": "active",
        "compose": {"include": [{"system": cs_url, "concept": [{"code": "a"}]}]}});
    let expand = |canonical: String, supplied: Option<Value>| {
        let mut entries = vec![
            json!({"name": "valueSet", "resource": inline}),
            json!({"name": "useSupplement", "valueCanonical": canonical}),
            code("displayLanguage", "nl"),
        ];
        entries.extend(supplied.iter().map(tx));
        parameters(entries)
    };
    let shown = |body: &Value| {
        let used: Vec<String> = body["expansion"]["parameter"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| p["name"] == "used-supplement")
            .map(|p| p["valueUri"].as_str().unwrap().to_string())
            .collect();
        (
            body["expansion"]["contains"][0]["display"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            used,
        )
    };

    let (status, body) = app
        .post("/ValueSet/$expand", expand(supplement_url.clone(), None))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        shown(&body),
        (
            "opgeslagen".to_string(),
            vec![format!("{supplement_url}|1.0.0")]
        )
    );

    let sent = supplement("0.9.0-request", "meegestuurd");
    for canonical in [
        supplement_url.clone(),
        format!("{supplement_url}|0.9.0-request"),
    ] {
        let (status, body) = app
            .post("/ValueSet/$expand", expand(canonical, Some(sent.clone())))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            shown(&body),
            (
                "meegestuurd".to_string(),
                vec![format!("{supplement_url}|0.9.0-request")]
            ),
            "{body}"
        );
    }

    // The next request, without it, gets the stored one again.
    let (_, body) = app
        .post("/ValueSet/$expand", expand(supplement_url.clone(), None))
        .await;
    assert_eq!(shown(&body).0, "opgeslagen", "{body}");

    // `$lookup` lists the designation of the supplied supplement.
    let (status, body) = app
        .post(
            "/CodeSystem/$lookup",
            parameters(vec![
                uri("system", &cs_url),
                code("code", "a"),
                json!({"name": "useSupplement", "valueCanonical": supplement_url}),
                tx(&sent),
            ]),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.to_string().contains("meegestuurd"), "{body}");
    assert!(!body.to_string().contains("opgeslagen"), "{body}");
}

/// What a request may supply is bounded by count.
async fn what_a_request_supplies_is_bounded(app: &impl App, base: &str) {
    let lookup = |supplied: Vec<Value>| {
        let mut entries = vec![uri("system", &format!("{base}/cs/0")), code("code", "c0")];
        entries.extend(supplied.iter().map(tx));
        parameters(entries)
    };
    let small = |i: usize| {
        json!({"resourceType": "CodeSystem", "url": format!("{base}/cs/{i}"),
               "content": "complete", "concept": [{"code": "c0"}]})
    };
    let at: Vec<Value> = (0..MAX_SUPPLIED_CODE_SYSTEMS).map(small).collect();
    let (status, body) = app.post("/CodeSystem/$lookup", lookup(at.clone())).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut over = at;
    over.push(small(MAX_SUPPLIED_CODE_SYSTEMS));
    let (status, body) = app.post("/CodeSystem/$lookup", lookup(over)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["issue"][0]["code"], "too-costly", "{body}");

    let large = |concepts: usize| {
        let concepts: Vec<Value> = (0..concepts)
            .map(|i| json!({"code": format!("c{i}")}))
            .collect();
        vec![
            json!({"resourceType": "CodeSystem", "url": format!("{base}/cs/0"),
                    "content": "complete", "concept": concepts}),
        ]
    };
    let (status, body) = app
        .post("/CodeSystem/$lookup", lookup(large(MAX_SUPPLIED_CONCEPTS)))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for path in ["/CodeSystem/$lookup", "/CodeSystem/$validate-code"] {
        let (status, body) = app
            .post(path, lookup(large(MAX_SUPPLIED_CONCEPTS + 1)))
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}: {body}");
        assert_eq!(body["issue"][0]["code"], "too-costly", "{path}: {body}");
    }
}

/// A supplied code system with a modifier extension the server does not
/// understand is refused when a stored value set leads to it, too.
async fn an_unusable_supplied_code_system_is_refused(app: &impl App, base: &str) {
    let cs_url = format!("{base}/cs");
    let vs_url = format!("{base}/vs");
    let mut supplied = code_system(&cs_url, "1.0.0");
    supplied["modifierExtension"] =
        json!([{"url": "http://hts.test/unknown-modifier", "valueBoolean": true}]);
    app.import(&bundle(&[value_set(&vs_url, json!([{"system": cs_url}]))]))
        .await;
    let (status, body) = app
        .post(
            "/ValueSet/$expand",
            parameters(vec![uri("url", &vs_url), tx(&supplied)]),
        )
        .await;
    assert!(status.is_client_error(), "{status}: {body}");
    assert!(
        body.to_string().contains("unknown-modifier"),
        "{status}: {body}"
    );
}

/// A filter selects from a supplied code system what it selects from the
/// same code system when it is stored, also when the code system is not
/// case sensitive and when the filter names a code it does not have.
async fn filters_select_what_they_select_from_a_stored_code_system(app: &impl App, base: &str) {
    let stored_url = format!("{base}/stored");
    let supplied_url = format!("{base}/cs");
    let build = |url: &str| {
        let mut cs = code_system(url, "1.0.0");
        cs["caseSensitive"] = json!(false);
        cs
    };
    app.import(&bundle(&[build(&stored_url)])).await;
    let supplied = build(&supplied_url);

    let filters = [
        // Not `concept = a` and `concept != a`: the stored backends select
        // nothing and everything for those, a supplied code system the code.
        ("concept", "child-of", "c"),
        ("concept", "generalizes", "c1"),
        ("concept", "descendent-leaf", "c"),
        ("concept", "in", "A,c1"),
        ("concept", "not-in", "A,C1"),
        ("concept", "is-a", "C"),
        ("concept", "descendent-of", "c"),
        ("concept", "is-not-a", "c"),
        ("concept", "is-a", "nothing"),
        ("concept", "is-not-a", "nothing"),
        ("concept", "regex", "c.*"),
        ("weight", "=", "heavy"),
        ("weight", "exists", "true"),
        ("weight", "exists", "false"),
        ("inactive", "=", "true"),
        ("notSelectable", "=", "true"),
    ];
    let mut differences: Vec<String> = Vec::new();
    for (property, op, value) in filters {
        let mut answers = Vec::new();
        for (url, sent) in [(&stored_url, None), (&supplied_url, Some(&supplied))] {
            let inline = json!({"resourceType": "ValueSet", "status": "active", "compose": {
                "include": [{"system": url, "filter": [
                    {"property": property, "op": op, "value": value}]}]}});
            let mut entries = vec![
                json!({"name": "valueSet", "resource": inline}),
                json!({"name": "excludeNested", "valueBoolean": true}),
            ];
            entries.extend(sent.map(tx));
            let (status, body) = app.post("/ValueSet/$expand", parameters(entries)).await;
            let mut found = codes(&body);
            found.sort();
            answers.push((status, found, body["expansion"]["total"].clone()));
        }
        if answers[0] != answers[1] {
            differences.push(format!(
                "{property} {op} {value}: stored {:?}, supplied {:?}",
                answers[0], answers[1]
            ));
        }
    }
    assert!(differences.is_empty(), "{differences:#?}");
}

/// A stored code system keeps its reserved code spaces on a request that
/// supplies code systems; a supplied code system reserves nothing.
async fn reserved_code_spaces_are_those_of_stored_code_systems(app: &impl App, base: &str) {
    let build = |url: &str| {
        let mut cs = code_system(url, "1.0.0");
        cs["extension"] = json!([{
            "url": "http://hl7.org/fhir/StructureDefinition/codesystem-reservedCodeSpace",
            "extension": [{"url": "reservedCodeSpace", "valueString": "X.+"}]}]);
        cs
    };
    let stored_url = format!("{base}/stored");
    let supplied_url = format!("{base}/cs");
    app.import(&bundle(&[build(&stored_url)])).await;
    let supplied = build(&supplied_url);
    let valid = |url: String, with: bool| {
        let supplied = supplied.clone();
        async move {
            let mut entries = vec![uri("url", &url), code("code", "X1")];
            if with {
                entries.push(tx(&supplied));
            }
            let (status, body) = app
                .post("/CodeSystem/$validate-code", parameters(entries))
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            result(&body)
        }
    };
    assert_eq!(valid(stored_url.clone(), false).await, Some(true));
    assert_eq!(valid(stored_url, true).await, Some(true));
    assert_eq!(valid(supplied_url, true).await, Some(false));
}

/// `$validate-code` of a value set: the status and `result`.
async fn valid(app: &impl App, entries: Vec<Value>) -> (StatusCode, Option<bool>, Value) {
    let (status, body) = app
        .post("/ValueSet/$validate-code", parameters(entries))
        .await;
    (status, result(&body), body)
}

fn concepts(codes: &[&str]) -> Value {
    codes.iter().map(|code| json!({"code": code})).collect()
}

/// An exclude applies to the codes of all the includes, also to codes of a
/// stored code system that come in through a value set that uses a supplied
/// one.
async fn an_exclude_applies_to_the_whole_value_set(app: &impl App, base: &str) {
    let stored = format!("{base}/stored");
    let supplied = format!("{base}/supplied");
    let imported = format!("{base}/imported");
    let banned = format!("{base}/banned");
    let mut old = code_system(&stored, "1");
    old["concept"] = json!([
        {"code": "keep"}, {"code": "banned", "property": [{"code": "weight", "valueString": "x"}]},
    ]);
    let mut new = code_system(&supplied, "1");
    new["concept"] = concepts(&["n1", "n2"]);

    let excludes: [(&str, Value, &[&str]); 7] = [
        (
            "listed",
            json!({"system": stored, "concept": [{"code": "banned"}]}),
            &["keep", "n1", "n2"],
        ),
        (
            "listed-version",
            json!({"system": stored, "version": "1", "concept": [{"code": "banned"}]}),
            &["keep", "n1", "n2"],
        ),
        (
            "listed-other-version",
            json!({"system": stored, "version": "2", "concept": [{"code": "banned"}]}),
            &["keep", "banned", "n1", "n2"],
        ),
        (
            "filtered",
            json!({"system": stored, "filter": [
                {"property": "weight", "op": "=", "value": "x"}]}),
            &["keep", "n1", "n2"],
        ),
        (
            "imported",
            json!({"valueSet": [banned]}),
            &["keep", "n1", "n2"],
        ),
        ("whole", json!({"system": stored}), &["n1", "n2"]),
        (
            "supplied",
            json!({"system": supplied, "concept": [{"code": "n2"}]}),
            &["keep", "banned", "n1"],
        ),
    ];
    let mut resources = vec![
        old,
        value_set(
            &banned,
            json!([{"system": stored, "concept": [{"code": "banned"}]}]),
        ),
        value_set(&imported, json!([{"system": stored}, {"system": supplied}])),
    ];
    let mut value_sets = Vec::new();
    for (name, exclude, left) in &excludes {
        // Alone, and next to the stored code system itself.
        for (shape, include) in [
            ("import", json!([{"valueSet": [imported]}])),
            (
                "both",
                json!([{"system": stored}, {"valueSet": [imported]}]),
            ),
            (
                "both-after",
                json!([{"valueSet": [imported]}, {"system": stored}]),
            ),
        ] {
            let mut top = value_set(&format!("{base}/{name}-{shape}"), include);
            top["compose"]["exclude"] = json!([exclude]);
            resources.push(top.clone());
            value_sets.push((top, *left));
        }
    }
    app.import(&bundle(&resources)).await;

    for (top, left) in value_sets {
        let url = top["url"].as_str().unwrap();
        for target in [
            uri("url", url),
            json!({"name": "valueSet", "resource": top}),
        ] {
            let ask = |mut entries: Vec<Value>| {
                entries.extend([target.clone(), tx(&new)]);
                entries
            };
            let flat = json!({"name": "excludeNested", "valueBoolean": true});
            let (status, body) = app
                .post("/ValueSet/$expand", parameters(ask(vec![flat.clone()])))
                .await;
            assert_eq!(status, StatusCode::OK, "{url} {body}");
            let mut found = codes(&body);
            found.sort_unstable();
            let mut expected = left.to_vec();
            expected.sort_unstable();
            assert_eq!(found, expected, "{url} {body}");
            assert_eq!(body["expansion"]["total"], left.len(), "{url} {body}");

            // The same codes, a page at a time.
            let mut paged = Vec::new();
            for offset in 0..=left.len() {
                let (status, body) = app
                    .post(
                        "/ValueSet/$expand",
                        parameters(ask(vec![
                            flat.clone(),
                            json!({"name": "offset", "valueInteger": offset}),
                            json!({"name": "count", "valueInteger": 1}),
                        ])),
                    )
                    .await;
                assert_eq!(status, StatusCode::OK, "{url} {body}");
                paged.extend(codes(&body));
            }
            paged.sort_unstable();
            assert_eq!(paged, expected, "{url}");

            for (system, asked) in [
                (&stored, "keep"),
                (&stored, "banned"),
                (&supplied, "n1"),
                (&supplied, "n2"),
            ] {
                let member = left.contains(&asked);
                for entries in [
                    vec![uri("system", system), code("code", asked)],
                    vec![
                        code("code", asked),
                        json!({"name": "inferSystem", "valueBoolean": true}),
                    ],
                    vec![
                        json!({"name": "codeableConcept", "valueCodeableConcept": {"coding": [
                            {"system": system, "code": asked}]}}),
                    ],
                ] {
                    let (status, result, body) = valid(app, ask(entries)).await;
                    assert_eq!(status, StatusCode::OK, "{url} {asked} {body}");
                    assert_eq!(result, Some(member), "{url} {asked} {body}");
                }
            }
            // No coding of the concept is in the value set.
            if !left.contains(&"banned") {
                let concept = json!({"name": "codeableConcept", "valueCodeableConcept": {"coding": [
                    {"system": stored, "code": "banned"}, {"system": supplied, "code": "zz"}]}});
                let (status, result, body) = valid(app, ask(vec![concept])).await;
                assert_eq!(status, StatusCode::OK, "{url} {body}");
                assert_eq!(result, Some(false), "{url} {body}");
            }
        }
    }
}

/// Whatever a `$validate-code` says about versions, abstract and inactive
/// codes, or several codings, a stored value set over a supplied code system
/// gives the answer it gives once that code system is stored.
/// `whole` compares the answers in every word.
async fn a_supplied_version_is_validated_like_a_stored_one(
    app: &impl App,
    base: &str,
    whole: bool,
) {
    let mut resources = Vec::new();
    let mut names = Vec::new();
    for side in ["by-request", "by-store"] {
        let cs = |name: &str| format!("{base}/{side}/{name}");
        // `x` has the versions 1 and 2 in the store; `y` has none there.
        for version in ["1.0.0", "2.0.0"] {
            resources.push(code_system(&cs("x"), version));
        }
        if side == "by-store" {
            resources.push(third(&cs("x")));
            resources.push(third(&cs("y")));
        }
        for system in ["x", "y"] {
            let url = cs(system);
            let mut shapes = vec![
                ("plain", json!([{"system": url}])),
                ("three", json!([{"system": url, "version": "3.0.0"}])),
                ("wild", json!([{"system": url, "version": "3.x"}])),
                ("nine", json!([{"system": url, "version": "9.0.0"}])),
                ("bare", json!([{"system": url, "version": "3"}])),
                ("start", json!([{"system": url, "version": "3.0"}])),
                (
                    "listed",
                    json!([{"system": url, "concept": [{"code": "a"}]}]),
                ),
                (
                    "import",
                    json!([{"valueSet": [cs(&format!("{system}-plain"))]}]),
                ),
                (
                    "import-nine",
                    json!([{"valueSet": [cs(&format!("{system}-nine"))]}]),
                ),
                (
                    "three-nine",
                    json!([{"system": url, "version": "3.0.0", "concept": [{"code": "a"}]},
                           {"system": url, "version": "9.0.0"}]),
                ),
            ];
            if system == "x" {
                shapes.push(("one", json!([{"system": url, "version": "1.0.0"}])));
                shapes.push((
                    "one-three",
                    json!([{"system": url, "version": "1.0.0"},
                           {"system": url, "version": "3.0.0"}]),
                ));
            }
            for (shape, include) in shapes {
                for active in [false, true] {
                    if active && !matches!(shape, "plain" | "import") {
                        continue;
                    }
                    let name = format!("{system}-{shape}{}", if active { "-active" } else { "" });
                    let mut resource = value_set(&cs(&name), include.clone());
                    if active {
                        resource["compose"]["inactive"] = json!(false);
                    }
                    resources.push(resource);
                    if side == "by-store" {
                        names.push((system, name));
                    }
                }
            }
        }
    }
    app.import(&bundle(&resources)).await;

    let mut wrong = Vec::new();
    let mut trues = 0;
    for (system, name) in names {
        let mut questions: Vec<(String, Vec<Value>)> = Vec::new();
        let system_url = format!("{base}/SIDE/{system}");
        for asked in ["a", "A", "b", "c", "only3", "nope"] {
            let plain = json!({"system": system_url, "code": asked});
            for version in ["1.0.0", "3.0.0", "9.0.0", "3.x", "1", "3", "3.0"] {
                if version.starts_with("3") && version != "3.0.0" && name == "x-one" {
                    continue; // on which the backends disagree
                }
                let mut coding = plain.clone();
                coding["version"] = json!(version);
                questions.push((
                    format!("{asked} at {version}"),
                    vec![json!({"name": "coding", "valueCoding": coding})],
                ));
            }
            let coding = json!({"name": "coding", "valueCoding": plain});
            questions.push((asked.into(), vec![coding.clone()]));
            questions.push((
                format!("{asked} display"),
                vec![json!({"name": "coding", "valueCoding":
                    {"system": system_url, "code": asked, "display": "Alpha"}})],
            ));
            questions.push((
                format!("{asked} infer"),
                vec![
                    code("code", asked),
                    json!({"name": "inferSystem", "valueBoolean": true}),
                ],
            ));
            for (parameter, versions) in [
                ("system-version", ["1.0.0", "3.0.0", "9.0.0", "3"]),
                ("force-system-version", ["1.0.0", "3.0.0", "9.0.0", "3"]),
                ("check-system-version", ["1.0.0", "3.0.0", "9.0.0", "3"]),
            ] {
                for version in versions {
                    let pin = json!({"name": parameter,
                                     "valueCanonical": format!("{system_url}|{version}")});
                    questions.push((
                        format!("{asked} {parameter} {version}"),
                        vec![coding.clone(), pin],
                    ));
                }
            }
            for (flag, value) in [("abstract", false), ("activeOnly", true)] {
                questions.push((
                    format!("{asked} {flag}={value}"),
                    vec![coding.clone(), json!({"name": flag, "valueBoolean": value})],
                ));
            }
            for other in ["a", "nope"] {
                let concept = json!({"coding": [plain, {"system": system_url, "code": other},
                    {"system": system_url, "version": "9.0.0", "code": "a"}]});
                questions.push((
                    format!("{asked} with {other}"),
                    vec![json!({"name": "codeableConcept", "valueCodeableConcept": concept})],
                ));
            }
        }
        // The expansion holds the same codes, or is refused in both cases.
        let mut expansions = Vec::new();
        for side in ["by-request", "by-store"] {
            let mut entries = vec![uri("url", &format!("{base}/{side}/{name}"))];
            if side == "by-request" {
                entries.push(tx(&third(&format!("{base}/{side}/{system}"))));
            }
            let (status, answer) = app.post("/ValueSet/$expand", parameters(entries)).await;
            let mut found: Vec<String> = answer["expansion"]["contains"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|entry| format!("{} {}", entry["version"], entry["code"]))
                .collect();
            found.sort();
            expansions.push((status, found));
        }
        if expansions[0] != expansions[1] {
            wrong.push(format!(
                "{name}, expanded:\n  supplied {:?}\n  stored   {:?}",
                expansions[0], expansions[1]
            ));
        }
        for (question, entries) in questions {
            let mut answers = Vec::new();
            for side in ["by-request", "by-store"] {
                let mut entries = entries.clone();
                entries.push(uri("url", &format!("{base}/SIDE/{name}")));
                let mut body = parameters(entries).replace("/SIDE/", &format!("/{side}/"));
                if side == "by-request" {
                    // Appended as text: the code system is the same for all.
                    let own = tx(&third(&format!("{base}/{side}/{system}"))).to_string();
                    body = body.replace("\"parameter\":[", &format!("\"parameter\":[{own},"));
                }
                let (status, answer) = app.post("/ValueSet/$validate-code", body).await;
                if side == "by-store" && result(&answer) == Some(true) {
                    trues += 1;
                }
                let answer = answer.to_string().replace(&format!("/{side}/"), "/SIDE/");
                answers.push((status, answer));
            }
            // The value set that names a stored version is the store's to
            // answer for, and the store does not know of the third version;
            // the two backends word some answers in their own way.
            let same = if whole && !name.starts_with("x-one") {
                answers[0] == answers[1]
            } else {
                let outcome = |(status, body): &(StatusCode, String)| {
                    let body: Value = serde_json::from_str(body).unwrap();
                    (*status, result(&body))
                };
                outcome(&answers[0]) == outcome(&answers[1])
            };
            if !same {
                wrong.push(format!(
                    "{name}, {question}:\n  supplied {:?}\n  stored   {:?}",
                    answers[0], answers[1]
                ));
            }
        }
    }
    assert!(trues > 50, "the questions have answers: {trues}");
    assert!(
        wrong.is_empty(),
        "{} differ, among them\n{}",
        wrong.len(),
        wrong[..wrong.len().min(12)].join("\n")
    );
}

/// Version 3 of a code system, with a code of its own.
fn third(url: &str) -> Value {
    let mut resource = code_system(url, "3.0.0");
    resource["concept"]
        .as_array_mut()
        .unwrap()
        .push(json!({"code": "only3", "display": "Third"}));
    resource
}

/// A value set that names a stored version of a code system keeps to it in a
/// request that supplies another version, however often it is asked: SQLite
/// keeps the codes of an inline value set without the version they are from.
async fn a_pinned_stored_version_is_kept_to_when_asked_again(app: &impl App, base: &str) {
    let of = |url: &str, version: &str, concepts: &[(&str, &str)]| {
        let concepts: Vec<Value> = concepts
            .iter()
            .map(|(code, display)| json!({"code": code, "display": display}))
            .collect();
        json!({"resourceType": "CodeSystem", "url": url, "version": version, "status": "active",
               "content": "complete", "caseSensitive": true, "concept": concepts})
    };
    for supplied_version in ["3.0.0", "1.0.0"] {
        for how in ["inline", "tx", "import", "two versions"] {
            let base = format!("{base}/{supplied_version}/{}", how.replace(' ', "-"));
            let cs_url = format!("{base}/cs");
            let mut stored = vec![
                of(&cs_url, "2.0.0", &[("a", "A two"), ("only2", "Only two")]),
                value_set(
                    &format!("{base}/two"),
                    json!([{"system": cs_url, "version": "2.0.0"}]),
                ),
            ];
            let include = match how {
                "import" => json!([{"valueSet": [format!("{base}/two")]}]),
                "two versions" => {
                    // Each of them has a code the other has not.
                    stored.push(of(&cs_url, "2.5.0", &[("a", "A half"), ("half", "Half")]));
                    stored.push(value_set(
                        &format!("{base}/half"),
                        json!([{"system": cs_url, "version": "2.5.0",
                                "concept": [{"code": "half"}]}]),
                    ));
                    json!([{"valueSet": [format!("{base}/two")]},
                           {"valueSet": [format!("{base}/half")]}])
                }
                _ => json!([{"system": cs_url, "version": "2.0.0"}]),
            };
            app.import(&bundle(&stored)).await;
            let asked = value_set(&format!("{base}/asked"), include);
            let target = if how == "tx" {
                vec![uri("url", &format!("{base}/asked")), tx(&asked)]
            } else {
                vec![json!({"name": "valueSet", "resource": asked})]
            };
            let supplied = tx(&of(
                &cs_url,
                supplied_version,
                &[("a", "A other"), ("b", "B other")],
            ));

            let mut questions = vec![
                ("only2", None, true),
                ("only2", Some("Only two"), true),
                ("a", Some("A two"), true),
                ("a", Some("A other"), false),
                ("b", None, false),
            ];
            if how == "two versions" {
                questions.push(("half", Some("Half"), true));
            }
            for (code, display, expected) in questions {
                let mut coding = json!({"system": cs_url, "code": code});
                if let Some(display) = display {
                    coding["display"] = json!(display);
                }
                for subject in [
                    json!({"name": "coding", "valueCoding": coding}),
                    json!({"name": "codeableConcept",
                           "valueCodeableConcept": {"coding": [coding]}}),
                ] {
                    let mut entries = target.clone();
                    entries.push(subject);
                    let mut supplying = entries.clone();
                    supplying.push(supplied.clone());
                    // The last time after a request that supplies nothing.
                    for (time, entries) in
                        [&supplying, &supplying, &supplying, &entries, &supplying]
                            .into_iter()
                            .enumerate()
                    {
                        let (status, body) = app
                            .post("/ValueSet/$validate-code", parameters(entries.clone()))
                            .await;
                        assert_eq!(status, StatusCode::OK, "{body}");
                        if how == "two versions" && time == 3 {
                            // With nothing supplied, the version of the
                            // imported code is not told apart.
                            continue;
                        }
                        assert_eq!(
                            result(&body),
                            Some(expected),
                            "{how}, supplied {supplied_version}, time {time}: {coding} {body}"
                        );
                    }
                }
            }

            // The expansion is the same every time, whole and in pages.
            let expected: &[&str] = match how {
                "two versions" => &["a", "only2", "half"],
                _ => &["a", "only2"],
            };
            let expansion = async |extra: Vec<Value>| {
                let mut entries = target.clone();
                entries.push(supplied.clone());
                entries.extend(extra);
                let (status, mut body) = app.post("/ValueSet/$expand", parameters(entries)).await;
                assert_eq!(status, StatusCode::OK, "{body}");
                assert_eq!(body["expansion"]["total"], expected.len(), "{body}");
                // What differs between any two expansions.
                let expansion = body["expansion"].as_object_mut().unwrap();
                expansion.remove("identifier");
                expansion.remove("timestamp");
                body
            };
            let mut first: Option<Value> = None;
            for time in 0..3 {
                let whole = expansion(Vec::new()).await;
                assert_eq!(codes(&whole), expected, "{how}, time {time}: {whole}");
                let first = first.get_or_insert_with(|| whole.clone());
                assert_eq!(*first, whole, "{how}, time {time}");
                for (offset, code) in expected.iter().enumerate() {
                    let page = expansion(vec![
                        json!({"name": "count", "valueInteger": 1}),
                        json!({"name": "offset", "valueInteger": offset}),
                    ])
                    .await;
                    assert_eq!(codes(&page), [*code], "{how}, time {time}: {page}");
                }
            }
        }
    }
}

/// A value set is evaluated once for the request, however many clauses lead
/// to it: `width` imports of the next one, `depth` levels down, are not
/// `width ^ depth` evaluations. Mentions that bring nothing in count too.
async fn imports_are_bounded_by_count(app: &impl App, base: &str) {
    let (width, depth) = (8, 8);
    let supplied = code_system(&format!("{base}/cs"), "1.0.0");
    let level = |reference: &dyn Fn(usize) -> String, at: usize| -> Value {
        if at == depth {
            return json!([{"system": format!("{base}/cs"), "concept": [{"code": "a"}]}]);
        }
        let clause = json!({"valueSet": [reference(at + 1)]});
        Value::Array(vec![clause; width])
    };
    // As tx-resource value sets, and as contained ones.
    let by_url = |at: usize| format!("{base}/level-{at}");
    let by_id = |at: usize| format!("#level-{at}");
    let mut entries = vec![tx(&supplied)];
    for at in 1..=depth {
        entries.push(tx(&value_set(&by_url(at), level(&by_url, at))));
    }
    entries.push(json!({"name": "valueSet",
                        "resource": value_set(&by_url(0), level(&by_url, 0))}));
    let mut holder = value_set(&by_url(0), level(&by_id, 0));
    holder["contained"] = (1..=depth)
        .map(|at| {
            let mut inner = value_set(&by_url(at), level(&by_id, at));
            inner["id"] = json!(format!("level-{at}"));
            inner
        })
        .collect();
    for entries in [
        entries,
        vec![
            tx(&supplied),
            json!({"name": "valueSet", "resource": holder}),
        ],
    ] {
        let (status, body) = app.post("/ValueSet/$expand", parameters(entries)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(codes(&body), ["a"], "{body}");
        assert_eq!(body["expansion"]["total"], 1, "{body}");
    }

    // A mention of an empty value set is work as well.
    let mentions = |count: usize| {
        let empty = json!({"resourceType": "ValueSet", "id": "empty", "status": "active",
                           "compose": {"include": [
                               {"system": format!("{base}/cs"), "concept": [{"code": "zz"}]}]}});
        // Up to 64 to a clause: the clauses of an inline value set are counted.
        let include: Vec<Value> = (0..count)
            .step_by(64)
            .map(|at| json!({"valueSet": vec!["#empty"; 64.min(count - at)]}))
            .collect();
        parameters(vec![
            tx(&supplied),
            json!({"name": "valueSet", "resource": {
                "resourceType": "ValueSet", "status": "active", "contained": [empty],
                "compose": {"include": include}}}),
        ])
    };
    let limit = MAX_SUPPLIED_WORK / REFERENCE_WORK;
    let (status, body) = app.post("/ValueSet/$expand", mentions(limit / 2)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = app.post("/ValueSet/$expand", mentions(limit + 1)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["issue"][0]["code"], "too-costly", "{body}");
}

/// Value sets that import each other are refused as the store refuses them,
/// also when one of them uses a supplied code system.
async fn a_cycle_through_a_supplied_code_system_is_refused(app: &impl App, base: &str) {
    let (first, second) = (format!("{base}/first"), format!("{base}/second"));
    let supplied = code_system(&format!("{base}/cs"), "1.0.0");
    let body = parameters(vec![
        tx(&supplied),
        tx(&value_set(&first, json!([{"valueSet": [second]}]))),
        tx(&value_set(
            &second,
            json!([{"system": format!("{base}/cs")}, {"valueSet": [first]}]),
        )),
        uri("url", &first),
    ]);
    let (status, body) = app.post("/ValueSet/$expand", body).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.to_string().contains("Cyclic reference"), "{body}");
}

/// Many codes, and codes of a large code system, are validated against one
/// stored value set: it is evaluated once for the request.
async fn a_batch_evaluates_the_value_set_once(app: &impl App, base: &str) {
    let cs_url = format!("{base}/cs");
    let vs_url = format!("{base}/vs");
    let stored = format!("{base}/stored");
    app.import(&bundle(&[
        code_system(&stored, "1.0.0"),
        value_set(
            &format!("{base}/part"),
            json!([{"system": stored}, {"system": cs_url}]),
        ),
        value_set(
            &vs_url,
            json!([{"system": cs_url}, {"valueSet": [format!("{base}/part")]}]),
        ),
    ]))
    .await;
    // More than one expansion may return.
    let mut large = code_system(&cs_url, "1.0.0");
    large["concept"] = (0..4_000)
        .map(|i| json!({"code": format!("c{i}")}))
        .collect();
    let mut entries = vec![tx(&large)];
    let count = 200;
    for i in 0..count {
        let coding = json!({"system": cs_url, "code": format!("c{}", i * 21)});
        entries.push(json!({"name": "validation", "resource": {
            "resourceType": "Parameters",
            "parameter": [uri("url", &vs_url), {"name": "coding", "valueCoding": coding}]}}));
    }
    let (status, body) = app
        .post("/ValueSet/$batch-validate-code", parameters(entries))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let answers = body["parameter"].as_array().unwrap();
    assert_eq!(answers.len(), count);
    for (i, answer) in answers.iter().enumerate() {
        let expected = i * 21 < 4_000;
        assert_eq!(result(&answer["resource"]), Some(expected), "{i} {answer}");
    }
}

/// Questions that carry the same value set each, inline, are answered from
/// one expansion of it, and what an expansion held is given back after it.
async fn an_inline_value_set_is_expanded_once_for_a_batch(app: &impl App, base: &str) {
    let (stored, cs_url) = (format!("{base}/stored"), format!("{base}/cs"));
    app.import(&bundle(&[code_system(&stored, "1.0.0")])).await;
    let batch = |count: usize, listed: usize, differ: bool| {
        let mut entries = vec![tx(&code_system(&cs_url, "1.0.0"))];
        for at in 0..count {
            let codes: Vec<Value> = (0..listed)
                .map(|i| json!({"code": format!("l{i}")}))
                .collect();
            let mut resource = json!({"resourceType": "ValueSet", "status": "active", "compose": {
                "include": [{"system": stored}, {"system": cs_url}],
                "exclude": [{"system": format!("{base}/other"), "concept": codes}]}});
            if differ {
                resource["version"] = json!(at.to_string());
                resource["compose"]["include"] = json!([{"system": cs_url}]);
            }
            let (system, asked) = if at % 2 == 0 && !differ {
                (&stored, "a")
            } else {
                (&cs_url, if at % 3 == 0 { "nope" } else { "d" })
            };
            entries.push(json!({"name": "validation", "resource": {
                "resourceType": "Parameters",
                "parameter": [{"name": "valueSet", "resource": resource},
                              uri("system", system), code("code", asked)]}}));
        }
        parameters(entries)
    };
    // More questions than reads of the store; and value sets that together
    // are more than one request may keep.
    for (body, count, differ) in [
        (batch(150, 1, false), 150, false),
        (batch(60, 9_000, true), 60, true),
    ] {
        let (status, body) = app.post("/ValueSet/$batch-validate-code", body).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let answers = body["parameter"].as_array().unwrap();
        assert_eq!(answers.len(), count);
        for (at, answer) in answers.iter().enumerate() {
            let expected = (at % 2 == 0 && !differ) || at % 3 != 0;
            assert_eq!(result(&answer["resource"]), Some(expected), "{at} {answer}");
        }
    }
}

/// An import of a value set nobody has is left out, whoever answers for the
/// clauses beside it.
async fn an_unknown_import_is_left_out_beside_a_supplied_code_system(app: &impl App, base: &str) {
    let part = value_set(
        &format!("{base}/part"),
        json!([{"system": format!("{base}/cs")}]),
    );
    app.import(&bundle(&[part])).await;
    for beside in [
        json!({"system": format!("{base}/cs")}),
        json!({"valueSet": [format!("{base}/part")]}),
    ] {
        let resource = json!({"resourceType": "ValueSet", "status": "active", "compose": {
            "include": [beside, {"valueSet": [format!("{base}/nobody-has")]}]}});
        let entries = vec![
            json!({"name": "valueSet", "resource": resource}),
            tx(&code_system(&format!("{base}/cs"), "1.0.0")),
        ];
        let (status, body) = app.post("/ValueSet/$expand", parameters(entries)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["expansion"]["total"], 5, "{body}");
        // PostgreSQL leaves it out without saying so, here as elsewhere.
        if base.contains("/sqlite/") {
            assert!(body.to_string().contains("nobody-has not found"), "{body}");
        }
    }
}

/// What a request holds in memory does not grow with the number of codes it
/// asks about: the definition of a stored value set is read once and shared,
/// whatever code systems, dates or versions the questions name.
async fn many_questions_share_one_definition<B: TerminologyBackend>(
    app: &impl App,
    backend: B,
    base: &str,
) {
    let url = |name: &str| format!("{base}/{name}");
    let named = 20;
    let mut include: Vec<Value> = (0..named)
        .map(|i| json!({"system": url(&format!("named-{i}"))}))
        .collect();
    include.push(json!({"valueSet": [url("part")]}));
    let mut large = value_set(&url("vs"), Value::Array(include));
    large["date"] = json!("2020-01-01");
    let listed: Value = (0..500).map(|i| json!({"code": format!("l{i}")})).collect();
    large["compose"]["exclude"] = json!([{"system": url("other"), "concept": listed}]);
    app.import(&bundle(&[
        code_system(&url("stored"), "1.0.0"),
        value_set(
            &url("part"),
            json!([{"system": url("stored")}, {"system": url("cs")}]),
        ),
        large,
    ]))
    .await;

    let supplied = Supplied::from_params(&[tx(&code_system(&url("cs"), "1.0.0"))])
        .unwrap()
        .unwrap();
    let overlay = Overlay::new(Arc::new(backend), supplied);
    let ctx = TenantContext::system();
    let questions = 1_000;
    let mut first = None;
    for i in 0..questions {
        let system = match i {
            // The supplied one, those the value set names, and any other.
            0 => url("cs"),
            1..=20 => url(&format!("named-{}", i - 1)),
            _ => url(&format!("nowhere-{}", i % 20)),
        };
        let request = ValidateCodeRequest {
            url: Some(url("vs")),
            value_set_version: (i % 2 == 0).then(|| "1.0.0".to_string()),
            date: (i % 3 == 0).then(|| format!("2021-01-{:02}T00:00:{:02}Z", i % 28 + 1, i % 60)),
            system: Some(system),
            code: "a".into(),
            ..Default::default()
        };
        let answer = overlay.validate_code(&ctx, request).await.unwrap();
        assert_eq!(answer.result, i == 0, "{i} {answer:?}");
        first.get_or_insert_with(|| overlay.usage());
    }
    let (first, last) = (first.unwrap(), overlay.usage());
    // The definitions have some 1,600 values and an evaluation six codes.
    assert!(first.held > 1_000, "{first:?}");
    assert!(last.held < 2_500, "{last:?}");
    assert!(last.held <= last.kept, "{last:?}");
    // What the questions cost is counted: the clauses are read and code
    // systems looked up for each.
    let work = last.work - first.work;
    assert!(work >= questions * 3, "{last:?}");
    assert!(work < questions * 500, "{last:?}");
    // One for each code system asked about, and the value sets.
    assert!(last.store_reads < 50, "{last:?}");
}

/// An ECL expression is not evaluated on a supplied code system. Selecting
/// nothing would look like an answer.
async fn an_ecl_filter_on_a_supplied_code_system_is_refused(app: &impl App, base: &str) {
    let cs_url = format!("{base}/cs");
    let filter = json!([{"property": "constraint", "op": "=", "value": "< c"}]);
    let resource = value_set(
        &format!("{base}/vs"),
        json!([{"system": cs_url, "filter": filter}]),
    );
    let (status, body) = app
        .post(
            "/ValueSet/$expand",
            parameters(vec![
                tx(&code_system(&cs_url, "1.0.0")),
                json!({"name": "valueSet", "resource": resource}),
            ]),
        )
        .await;
    assert!(status.is_client_error(), "{status} {body}");
    assert!(body.to_string().contains("is not supported"), "{body}");
}

/// A filter reads the properties of the stored supplements in use, whoever
/// asks for them (the request, the value set, one that imports it) and
/// whoever has the code systems: every question has the same answer when all
/// is stored, when the request supplies an unrelated code system beside it,
/// and when a code system the value sets are on comes with the request.
async fn filters_read_stored_supplements_as_without_supplied_code_systems(
    app: &impl App,
    base: &str,
) {
    // Which of the code systems `x` (the filtered one) and `t` (one that is
    // included beside it) come with the request; `None`: nothing does.
    let sides: [(&str, Option<&[&str]>); 5] = [
        ("stored", None),
        ("unrelated", Some(&[])),
        ("beside", Some(&["t"])),
        ("filtered", Some(&["x"])),
        ("both", Some(&["x", "t"])),
    ];
    let filters = [
        ("eq", "p", "=", "1"),
        ("ne", "p", "!=", "1"),
        ("in", "p", "in", "1,2"),
        ("not-in", "p", "not-in", "1,2"),
        ("exists", "p", "exists", "true"),
        ("lacks", "p", "exists", "false"),
        ("regex", "p", "regex", "[12]"),
        ("global", "q", "=", "1"),
        ("not-global", "q", "!=", "1"),
    ];
    let shapes = [
        "dry", "leaf", "asks", "one", "two", "one-dry", "two-dry", "only-one", "only-two", "pair",
        "without", "less",
    ];
    let mut resources = Vec::new();
    for (side, supplies) in sides {
        let url = |name: &str| format!("{base}/{side}/{name}");
        let supplied = |name: &str| supplies.is_some_and(|s| s.contains(&name));
        let x = json!({"resourceType": "CodeSystem", "url": url("x"), "version": "1.0.0",
            "status": "active", "content": "complete", "caseSensitive": true,
            "property": [{"code": "p", "type": "string"}],
            "concept": [{"code": "a"}, {"code": "b"}, {"code": "c"}, {"code": "d"}, {"code": "e"},
                        {"code": "f", "property": [{"code": "p", "valueString": "1"}]}]});
        for (name, resource) in [("x", x), ("t", code_system(&url("t"), "1.0.0"))] {
            if !supplied(name) {
                resources.push(resource);
            }
        }
        let supplement = |name: &str, target: &str, property: &str, values: &[(&str, &str)]| {
            let concepts: Vec<Value> = values
                .iter()
                .map(|(code, value)| {
                    json!({"code": code, "property": [{"code": property, "valueString": value}]})
                })
                .collect();
            json!({"resourceType": "CodeSystem", "url": url(name), "version": "1.0.0",
                   "status": "active", "content": "supplement", "supplements": target,
                   "property": [{"code": property, "type": "string"}], "concept": concepts})
        };
        let pinned = format!("{}|1.0.0", url("x"));
        resources.push(supplement(
            "s1",
            &pinned,
            "p",
            &[("a", "1"), ("b", "2"), ("c", "3")],
        ));
        resources.push(supplement("s2", &url("x"), "p", &[("d", "1"), ("e", "2")]));
        let mut global = supplement("s3", &url("x"), "q", &[("b", "1"), ("c", "2")]);
        global["extension"] = json!([{"valueBoolean": true, "url":
            "http://hl7.org/fhir/StructureDefinition/codesystem-supplement-global"}]);
        resources.push(global);
        for (label, property, op, value) in filters {
            let name = |shape: &str| url(&format!("{label}-{shape}"));
            let filtered = json!({"system": url("x"), "filter": [
                {"property": property, "op": op, "value": value}]});
            let t = json!({"system": url("t"), "concept": [{"code": "a"}]});
            let from = |shape: &str| json!({"valueSet": [name(shape)]});
            for shape in shapes {
                let (include, exclude, asks) = match shape {
                    "dry" => (json!([filtered]), Value::Null, None),
                    "leaf" => (json!([filtered, t]), Value::Null, None),
                    "asks" => (json!([filtered, t]), Value::Null, Some("s1")),
                    "one" => (json!([from("leaf")]), Value::Null, Some("s1")),
                    "two" => (json!([from("leaf")]), Value::Null, Some("s2")),
                    "one-dry" => (json!([from("dry"), t]), Value::Null, Some("s1")),
                    "two-dry" => (json!([from("dry"), t]), Value::Null, Some("s2")),
                    "only-one" => (json!([from("one")]), json!([from("two-dry")]), None),
                    "only-two" => (json!([from("two-dry")]), json!([from("one-dry")]), None),
                    "pair" => (
                        json!([from("only-one"), from("only-two")]),
                        Value::Null,
                        None,
                    ),
                    "without" => (
                        json!([{"system": url("x")}, t]),
                        json!([from("leaf")]),
                        Some("s1"),
                    ),
                    _ => (
                        json!([{"system": url("x")}, t]),
                        json!([filtered]),
                        Some("s2"),
                    ),
                };
                let mut resource = value_set(&name(shape), include);
                if !exclude.is_null() {
                    resource["compose"]["exclude"] = exclude;
                }
                if let Some(asks) = asks {
                    resource["extension"] = json!([{"valueCanonical": url(asks), "url":
                        "http://hl7.org/fhir/StructureDefinition/valueset-supplement"}]);
                }
                resources.push(resource);
            }
        }
    }
    app.import(&bundle(&resources)).await;

    let mut different = Vec::new();
    let mut by_question: std::collections::HashMap<String, Vec<String>> = Default::default();
    for (side, supplies) in sides {
        let url = |name: &str| format!("{base}/{side}/{name}");
        let mut supplied = Vec::new();
        if supplies.is_some() {
            supplied.push(tx(&code_system(&url("unrelated"), "1.0.0")));
        }
        for name in supplies.unwrap_or_default() {
            let mut resource = code_system(&url(name), "1.0.0");
            if *name == "x" {
                resource["property"] = json!([{"code": "p", "type": "string"}]);
                resource["concept"] = json!([{"code": "a"}, {"code": "b"}, {"code": "c"},
                    {"code": "d"}, {"code": "e"},
                    {"code": "f", "property": [{"code": "p", "valueString": "1"}]}]);
            }
            supplied.push(tx(&resource));
        }
        for (label, ..) in filters {
            for shape in shapes {
                let target = url(&format!("{label}-{shape}"));
                // Who asks matters to every filter alike.
                let every = matches!(label, "eq" | "ne");
                if !every && !matches!(shape, "dry" | "leaf" | "one") {
                    continue;
                }
                for asked in [&[][..], &["s1"], &["s1", "s2"]] {
                    if !every && asked.len() == 2 {
                        continue;
                    }
                    let use_supplements = asked
                        .iter()
                        .map(|name| json!({"name": "useSupplement", "valueCanonical": url(name)}));
                    let mut entries = vec![uri("url", &target)];
                    entries.extend(use_supplements);
                    let mut validations = supplied.clone();
                    for asked_code in ["a", "b", "c", "d", "e", "f"] {
                        let mut one = entries.clone();
                        one.push(uri("system", &url("x")));
                        one.push(code("code", asked_code));
                        validations.push(json!({"name": "validation", "resource":
                            {"resourceType": "Parameters", "parameter": one}}));
                    }
                    let (status, body) = app
                        .post("/ValueSet/$batch-validate-code", parameters(validations))
                        .await;
                    assert_eq!(status, StatusCode::OK, "{body}");
                    let validated: Vec<Option<bool>> = body["parameter"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|p| result(&p["resource"]))
                        .collect();
                    entries.extend(supplied.iter().cloned());
                    let (status, body) = app.post("/ValueSet/$expand", parameters(entries)).await;
                    assert_eq!(status, StatusCode::OK, "{body}");
                    let mut expanded: Vec<String> = body["expansion"]["contains"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|c| {
                            let system = c["system"].as_str().unwrap().rsplit('/').next();
                            format!("{} {}", system.unwrap(), c["code"].as_str().unwrap())
                        })
                        .collect();
                    expanded.sort();
                    // Both operations agree about each code.
                    let of_x: Vec<Option<bool>> = ["a", "b", "c", "d", "e", "f"]
                        .iter()
                        .map(|code| Some(expanded.contains(&format!("x {code}"))))
                        .collect();
                    if of_x != validated {
                        different.push(format!(
                            "{side} {label}-{shape} {asked:?}: expanded {expanded:?}, validated \
                             {validated:?}"
                        ));
                    }
                    let question = format!("{label}-{shape} {asked:?}");
                    match by_question.get(&question) {
                        None => {
                            by_question.insert(question, expanded);
                        }
                        Some(stored) if *stored != expanded => different.push(format!(
                            "{side} {question}: {expanded:?}, stored {stored:?}"
                        )),
                        Some(_) => {}
                    }
                }
            }
        }
    }
    assert!(
        different.is_empty(),
        "{}\n{}",
        different.len(),
        different.join("\n")
    );
    // The two importers of `dry` and `leaf` ask for different supplements.
    let answer = |question: &str| by_question[question].join(",");
    assert_eq!(answer("eq-one []"), "t a,x a,x f");
    assert_eq!(answer("eq-two-dry []"), "t a,x d,x f");
    assert_eq!(answer("eq-pair []"), "x a,x d");
    assert_eq!(answer("ne-one []"), "t a,x b,x c,x d,x e");
    assert_eq!(answer("ne-two []"), "t a,x a,x b,x c,x e");
    assert_eq!(answer("ne-leaf []"), "t a,x a,x b,x c,x d,x e");
    assert_eq!(answer("ne-leaf [\"s1\", \"s2\"]"), "t a,x b,x c,x e");
    assert_eq!(answer("ne-without []"), "x a,x f");
    assert_eq!(answer("global-dry []"), "x b");

    // The questions of one batch may ask for different supplements.
    let url = |name: &str| format!("{base}/beside/{name}");
    let mut entries = vec![tx(&code_system(&url("t"), "1.0.0"))];
    let questions = [
        ("a", None, true),
        ("a", Some("s1"), false),
        ("b", Some("s1"), true),
        ("a", Some("s2"), true),
        ("d", None, false),
        ("a", None, true),
    ];
    for (asked_code, asked, _) in questions {
        let mut one = vec![uri("url", &url("ne-two")), uri("system", &url("x"))];
        one.push(code("code", asked_code));
        one.extend(asked.map(|s| json!({"name": "useSupplement", "valueCanonical": url(s)})));
        entries.push(json!({"name": "validation", "resource":
            {"resourceType": "Parameters", "parameter": one}}));
    }
    let (status, body) = app
        .post("/ValueSet/$batch-validate-code", parameters(entries))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for (answer, question) in body["parameter"].as_array().unwrap().iter().zip(questions) {
        assert_eq!(
            result(&answer["resource"]),
            Some(question.2),
            "{question:?}"
        );
    }
}

macro_rules! scenarios {
    ($app:expr, $with_backend:expr, $tag:literal) => {
        #[tokio::test]
        async fn expand_uses_a_supplied_code_system() {
            let app = $app;
            expands_a_value_set_over_a_supplied_code_system(
                &app,
                concat!("http://hts.test/supplied/", $tag, "/expand"),
            )
            .await;
        }

        #[tokio::test]
        async fn one_inline_value_set_in_many_questions_is_expanded_once() {
            let app = $app;
            an_inline_value_set_is_expanded_once_for_a_batch(
                &app,
                concat!("http://hts.test/supplied/", $tag, "/inline-batch"),
            )
            .await;
        }

        #[tokio::test]
        async fn an_unknown_import_beside_supplied_codes_is_a_warning() {
            let app = $app;
            an_unknown_import_is_left_out_beside_a_supplied_code_system(
                &app,
                concat!("http://hts.test/supplied/", $tag, "/unknown-import"),
            )
            .await;
        }

        #[tokio::test]
        async fn supplements_are_read_by_filters_as_without_supplied_code_systems() {
            let app = $app;
            filters_read_stored_supplements_as_without_supplied_code_systems(
                &app,
                concat!("http://hts.test/supplied/", $tag, "/supplement-filters"),
            )
            .await;
        }

        #[tokio::test]
        async fn a_supplied_code_system_does_not_outlive_its_request() {
            let app = $app;
            a_supplied_code_system_is_gone_after_the_request(
                &app,
                concat!("http://hts.test/supplied/", $tag, "/gone"),
            )
            .await;
        }

        #[tokio::test]
        async fn lookup_validate_and_subsumes_use_a_supplied_code_system() {
            let app = $app;
            code_system_operations_use_a_supplied_code_system(
                &app,
                concat!("http://hts.test/supplied/", $tag, "/ops"),
            )
            .await;
        }

        #[tokio::test]
        async fn a_reference_resolves_to_the_store_then_the_request() {
            let app = $app;
            the_request_adds_to_the_store(
                &app,
                concat!("http://hts.test/supplied/", $tag, "/first"),
            )
            .await;
        }

        #[tokio::test]
        async fn stored_and_supplied_code_systems_make_one_expansion() {
            let app = $app;
            a_value_set_mixes_stored_and_supplied_code_systems(
                &app,
                concat!("http://hts.test/supplied/", $tag, "/mixed"),
            )
            .await;
        }

        #[tokio::test]
        async fn a_supplement_supplied_with_the_request_is_used() {
            let app = $app;
            a_supplied_supplement_is_used(
                &app,
                concat!("http://hts.test/supplied/", $tag, "/supplement"),
            )
            .await;
        }

        #[tokio::test]
        async fn the_supplied_resources_are_bounded_by_count() {
            let app = $app;
            what_a_request_supplies_is_bounded(
                &app,
                concat!("http://hts.test/supplied/", $tag, "/bounds"),
            )
            .await;
        }

        #[tokio::test]
        async fn filters_mean_the_same_for_supplied_and_stored_code_systems() {
            let app = $app;
            filters_select_what_they_select_from_a_stored_code_system(
                &app,
                concat!("http://hts.test/supplied/", $tag, "/filters"),
            )
            .await;
        }

        #[tokio::test]
        async fn a_stored_code_system_keeps_its_reserved_code_spaces() {
            let app = $app;
            reserved_code_spaces_are_those_of_stored_code_systems(
                &app,
                concat!("http://hts.test/supplied/", $tag, "/reserved"),
            )
            .await;
        }

        #[tokio::test]
        async fn a_supplied_code_system_with_an_unknown_modifier_is_refused() {
            let app = $app;
            an_unusable_supplied_code_system_is_refused(
                &app,
                concat!("http://hts.test/supplied/", $tag, "/modifier"),
            )
            .await;
        }

        #[tokio::test]
        async fn an_exclude_takes_codes_out_wherever_they_come_from() {
            let app = $app;
            an_exclude_applies_to_the_whole_value_set(
                &app,
                concat!("http://hts.test/supplied/", $tag, "/exclude"),
            )
            .await;
        }

        #[tokio::test]
        async fn validating_against_a_supplied_version_is_as_against_a_stored_one() {
            let app = $app;
            a_supplied_version_is_validated_like_a_stored_one(
                &app,
                concat!("http://hts.test/supplied/", $tag, "/validate"),
                $tag == "sqlite",
            )
            .await;
        }

        #[tokio::test]
        async fn a_stored_version_is_kept_to_when_asked_again() {
            let app = $app;
            a_pinned_stored_version_is_kept_to_when_asked_again(
                &app,
                concat!("http://hts.test/supplied/", $tag, "/again"),
            )
            .await;
        }

        #[tokio::test]
        async fn the_imports_of_a_value_set_are_bounded_by_count() {
            let app = $app;
            imports_are_bounded_by_count(
                &app,
                concat!("http://hts.test/supplied/", $tag, "/imports"),
            )
            .await;
        }

        #[tokio::test]
        async fn value_sets_that_import_each_other_are_refused() {
            let app = $app;
            a_cycle_through_a_supplied_code_system_is_refused(
                &app,
                concat!("http://hts.test/supplied/", $tag, "/cycle"),
            )
            .await;
        }

        #[tokio::test]
        async fn many_codes_are_validated_against_one_evaluation() {
            let app = $app;
            a_batch_evaluates_the_value_set_once(
                &app,
                concat!("http://hts.test/supplied/", $tag, "/batch"),
            )
            .await;
        }

        #[tokio::test]
        async fn many_questions_are_answered_from_one_definition() {
            let (app, backend) = $with_backend;
            many_questions_share_one_definition(
                &app,
                backend,
                concat!("http://hts.test/supplied/", $tag, "/held"),
            )
            .await;
        }

        #[tokio::test]
        async fn an_ecl_filter_is_refused() {
            let app = $app;
            an_ecl_filter_on_a_supplied_code_system_is_refused(
                &app,
                concat!("http://hts.test/supplied/", $tag, "/ecl"),
            )
            .await;
        }
    };
}

#[cfg(feature = "sqlite")]
mod sqlite {
    use super::*;
    scenarios!(
        common::TestApp::new(),
        common::TestApp::new_with_backend(),
        "sqlite"
    );

    /// The value sets the store is asked for on behalf of a request that
    /// supplies code systems are made of what that request says. Their
    /// expansions are not written where those of others are kept.
    #[tokio::test]
    async fn a_supplying_request_writes_no_expansion() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("hts.db");
        let path = path.to_str().unwrap();
        let app = common::TestApp::with_database(path);
        let url = |name: &str| format!("http://hts.test/supplied/persist/{name}");
        app.import(&bundle(&[code_system(&url("stored"), "1.0.0")]))
            .await;
        let written = || {
            let conn = rusqlite::Connection::open(path).unwrap();
            conn.query_row(
                "SELECT COUNT(DISTINCT url) FROM implicit_expansion_cache",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        };
        let resource = json!({"resourceType": "ValueSet", "status": "active", "compose": {
            "include": [{"system": url("stored")}, {"system": url("cs")}],
            "exclude": [{"system": url("stored"), "concept": [{"code": "a"}, {"code": "d"}]}]}});
        let mut entries = vec![json!({"name": "valueSet", "resource": resource})];
        let nothing_supplied = parameters(entries.clone());
        entries.push(tx(&code_system(&url("cs"), "1.0.0")));
        for _ in 0..3 {
            let (status, body) = app
                .post("/ValueSet/$expand", parameters(entries.clone()))
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(written(), 0);
        }
        // The stored part alone, as anyone may ask for it.
        let nothing_supplied =
            nothing_supplied.replace(&format!(",{}", json!({"system": url("cs")})), "");
        let (status, body) = app.post("/ValueSet/$expand", nothing_supplied).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(written(), 1);
    }
}

#[cfg(feature = "postgres")]
mod postgres {
    use super::*;
    scenarios!(
        common::TestAppPg::new().await,
        common::TestAppPg::new_with_backend().await,
        "pg"
    );
}
