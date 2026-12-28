//! A CodeSystem (or supplement) sent with a request as `tx-resource` is used
//! for that request by every operation, as `CodeSystemAsParameter` in the
//! terminology capabilities says, and by that request only (issue #4179).
//!
//! The same scenarios run on SQLite and, with `--features postgres`, on
//! PostgreSQL:
//!   `cargo test -p helios-hts --features postgres --test supplied_code_systems`

mod common;

use axum::http::StatusCode;
use helios_hts::backends::supplied::{MAX_SUPPLIED_CODE_SYSTEMS, MAX_SUPPLIED_CONCEPTS};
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

macro_rules! scenarios {
    ($app:expr, $tag:literal) => {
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
    };
}

#[cfg(feature = "sqlite")]
mod sqlite {
    use super::*;
    scenarios!(common::TestApp::new(), "sqlite");
}

#[cfg(feature = "postgres")]
mod postgres {
    use super::*;
    scenarios!(common::TestAppPg::new().await, "pg");
}
