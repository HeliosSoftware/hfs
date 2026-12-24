//! A ValueSet that carries an expansion (`ValueSet.expansion`) is answered
//! from it when its compose cannot be used, on every way a ValueSet reaches
//! the server: created over REST, imported in a bundle, sent with the request
//! (issue #4124).
//!
//! The same scenarios run on SQLite and, with `--features postgres`, on
//! PostgreSQL:
//!   `cargo test -p helios-hts --features postgres --test stored_expansion`

mod common;

use axum::http::StatusCode;
use common::bundles;
use serde_json::{Value, json};

const CS: &str = "http://hts.test/stored-expansion/cs";
const MESSAGE_ID_EXT: &str = "http://hl7.org/fhir/StructureDefinition/operationoutcome-message-id";

/// What the scenarios need of a test application.
trait App {
    async fn post(&self, path: &str, body: String) -> (StatusCode, Value);
    async fn get(&self, path: &str) -> (StatusCode, Value);
}

#[cfg(feature = "sqlite")]
impl App for common::TestApp {
    async fn post(&self, path: &str, body: String) -> (StatusCode, Value) {
        self.post_fhir(path, body).await
    }
    async fn get(&self, path: &str) -> (StatusCode, Value) {
        self.get_fhir(path).await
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
}

/// A value set over a code system the server does not have, with the
/// expansion it was given: `a`, the inactive `b`, the abstract `c` and `c1`
/// under it.
fn stored_value_set(url: &str) -> Value {
    json!({
        "resourceType": "ValueSet",
        "url": url,
        "version": "1.0.0",
        "name": "StoredExpansion",
        "status": "active",
        "compose": {"include": [{"system": CS}]},
        "expansion": {
            "identifier": "urn:uuid:4f2a8c1e-9b3d-4e6f-a1c2-7d8e9f0a1b2c",
            "timestamp": "2026-12-01T00:00:00Z",
            "total": 4,
            "parameter": [{"name": "used-codesystem", "valueUri": format!("{CS}|1.0.0")}],
            "contains": [
                {"system": CS, "version": "1.0.0", "code": "a", "display": "Alpha"},
                {"system": CS, "version": "1.0.0", "code": "b", "display": "Beta", "inactive": true},
                {"system": CS, "version": "1.0.0", "code": "c", "display": "Gamma", "abstract": true,
                 "contains": [
                    {"system": CS, "version": "1.0.0", "code": "c1", "display": "Gamma one"}
                 ]}
            ]
        }
    })
}

fn parameters(entries: Value) -> String {
    json!({"resourceType": "Parameters", "parameter": entries}).to_string()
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

fn assert_refused(status: StatusCode, body: &Value, message_id: &str) {
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let issue = &body["issue"][0];
    assert_eq!(issue["code"], "not-supported", "{body}");
    assert_eq!(
        issue["details"]["coding"][0]["code"], "vs-invalid",
        "{body}"
    );
    let ids: Vec<&Value> = issue["extension"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| e["url"] == MESSAGE_ID_EXT)
        .map(|e| &e["valueString"])
        .collect();
    assert_eq!(ids, [message_id], "{body}");
}

/// `$expand` and `$validate-code` of the stored value set `url`, whose
/// logical id is `id`.
async fn assert_answered_from_its_expansion(app: &impl App, url: &str, id: &str) {
    let by_url = |extra: Value| {
        let mut entries = vec![json!({"name": "url", "valueUri": url})];
        entries.extend(extra.as_array().cloned().unwrap_or_default());
        parameters(Value::Array(entries))
    };

    let (status, body) = app.post("/ValueSet/$expand", by_url(json!([]))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(codes(&body), ["a", "b", "c", ">c1"], "{body}");
    assert_eq!(body["expansion"]["total"], 4);
    assert_eq!(body["url"], url);
    assert_eq!(
        body["expansion"]["parameter"],
        json!([{"name": "used-codesystem", "valueUri": format!("{CS}|1.0.0")}])
    );

    let (status, body) = app
        .post(
            "/ValueSet/$expand",
            by_url(json!([{"name": "activeOnly", "valueBoolean": true}])),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(codes(&body), ["a", "c", ">c1"], "{body}");
    assert_eq!(body["expansion"]["total"], 3);

    let (status, body) = app
        .post(
            "/ValueSet/$expand",
            by_url(json!([
                {"name": "offset", "valueInteger": 1},
                {"name": "count", "valueInteger": 2},
            ])),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(codes(&body), ["b", "c"], "{body}");
    assert_eq!(body["expansion"]["total"], 4);

    // The instance-level operation answers the same way.
    let (status, body) = app
        .get(&format!("/ValueSet/{id}/$expand?filter=gamma"))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(codes(&body), ["c", ">c1"], "{body}");

    // Made in English: German displays are not in it.
    let (status, body) = app
        .post(
            "/ValueSet/$expand",
            by_url(json!([{"name": "displayLanguage", "valueCode": "de"}])),
        )
        .await;
    assert_refused(status, &body, "VALUESET_STORED_EXPANSION_PARAMETER");

    let (status, body) = app
        .post(
            "/ValueSet/$expand",
            by_url(json!([{"name": "force-system-version",
                "valueCanonical": format!("{CS}|2.0.0")}])),
        )
        .await;
    assert_refused(status, &body, "VALUESET_STORED_EXPANSION_VERSION");

    let validate = |code: &str, extra: Value| {
        let mut entries = vec![
            json!({"name": "system", "valueUri": CS}),
            json!({"name": "code", "valueCode": code}),
        ];
        entries.extend(extra.as_array().cloned().unwrap_or_default());
        by_url(Value::Array(entries))
    };
    let (status, body) = app
        .post("/ValueSet/$validate-code", validate("c1", json!([])))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        param(&body, "result").unwrap()["valueBoolean"],
        true,
        "{body}"
    );
    assert_eq!(param(&body, "display").unwrap()["valueString"], "Gamma one");
    assert_eq!(param(&body, "version").unwrap()["valueString"], "1.0.0");

    let (status, body) = app
        .post("/ValueSet/$validate-code", validate("zz", json!([])))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        param(&body, "result").unwrap()["valueBoolean"],
        false,
        "{body}"
    );

    // An inactive code is in the value set, and not with `activeOnly`.
    let (_, body) = app
        .post("/ValueSet/$validate-code", validate("b", json!([])))
        .await;
    assert_eq!(
        param(&body, "result").unwrap()["valueBoolean"],
        true,
        "{body}"
    );
    assert_eq!(
        param(&body, "inactive").unwrap()["valueBoolean"],
        true,
        "{body}"
    );
    let (_, body) = app
        .post(
            "/ValueSet/$validate-code",
            validate("b", json!([{"name": "activeOnly", "valueBoolean": true}])),
        )
        .await;
    assert_eq!(
        param(&body, "result").unwrap()["valueBoolean"],
        false,
        "{body}"
    );

    let (status, body) = app
        .post(
            "/ValueSet/$validate-code",
            validate(
                "a",
                json!([{"name": "force-system-version",
                    "valueCanonical": format!("{CS}|2.0.0")}]),
            ),
        )
        .await;
    assert_refused(status, &body, "VALUESET_STORED_EXPANSION_VERSION");
}

async fn created_over_rest(app: &impl App, url: &str) {
    let (status, created) = app
        .post("/ValueSet", stored_value_set(url).to_string())
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().expect("the created id").to_string();
    // The expansion is kept with the resource.
    let (status, read) = app.get(&format!("/ValueSet/{id}")).await;
    assert_eq!(status, StatusCode::OK, "{read}");
    assert_eq!(read["expansion"]["total"], 4, "{read}");
    assert_answered_from_its_expansion(app, url, &id).await;
}

async fn imported_in_a_bundle(app: &impl App, url: &str, id: &str) {
    let mut value_set = stored_value_set(url);
    value_set["id"] = json!(id);
    let bundle = json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": [{"resource": value_set}],
    });
    let (status, body) = app.post("/import", bundle.to_string()).await;
    assert!(status.is_success(), "{status}: {body}");
    assert_answered_from_its_expansion(app, url, id).await;
}

/// A compose that can be expanded is expanded: the expansion the value set
/// carries is not looked at, here one that is only part of an expansion.
async fn a_usable_compose_wins(app: &impl App, url: &str) {
    let (status, body) = app.post("/import", bundles::r4_bundle().to_string()).await;
    assert!(status.is_success(), "{status}: {body}");
    let value_set = json!({
        "resourceType": "ValueSet",
        "url": url,
        "status": "active",
        "compose": {"include": [{
            "system": bundles::ANATOMY_CS_URL,
            "concept": [{"code": "arm"}, {"code": "leg"}],
        }]},
        "expansion": {
            "timestamp": "2026-12-01T00:00:00Z",
            "total": 50,
            "contains": [{"system": bundles::ANATOMY_CS_URL, "code": "body"}],
        },
    });
    let inline = parameters(json!([{"name": "valueSet", "resource": value_set}]));
    let (status, body) = app.post("/ValueSet/$expand", inline).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut got = codes(&body);
    got.sort();
    assert_eq!(got, ["arm", "leg"], "{body}");
}

/// A value set that imports one answered from its stored expansion.
async fn imported_by_another_value_set(app: &impl App, url: &str) {
    let (status, created) = app
        .post("/ValueSet", stored_value_set(url).to_string())
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let outer = |include: Value| {
        json!({
            "resourceType": "ValueSet",
            "url": format!("{url}-outer"),
            "version": "1.0.0",
            "status": "active",
            "compose": {"include": include},
        })
    };
    let request = |value_set: Value, extra: Value| {
        let mut entries = vec![json!({"name": "valueSet", "resource": value_set})];
        entries.extend(extra.as_array().cloned().unwrap_or_default());
        parameters(Value::Array(entries))
    };

    let imports = outer(json!([{"valueSet": [url]}]));
    let (status, body) = app
        .post("/ValueSet/$expand", request(imports.clone(), json!([])))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(codes(&body), ["a", "b", "c", "c1"], "{body}");
    assert_eq!(
        body["expansion"]["parameter"],
        json!([
            {"name": "used-codesystem", "valueUri": format!("{CS}|1.0.0")},
            {"name": "used-valueset", "valueUri": format!("{url}|1.0.0")},
        ])
    );

    let (status, body) = app
        .post(
            "/ValueSet/$expand",
            request(
                imports.clone(),
                json!([{"name": "displayLanguage", "valueCode": "de"}]),
            ),
        )
        .await;
    assert_refused(status, &body, "VALUESET_STORED_EXPANSION_PARAMETER");

    let (status, body) = app
        .post(
            "/ValueSet/$validate-code",
            request(
                imports,
                json!([
                    {"name": "system", "valueUri": CS},
                    {"name": "code", "valueCode": "c1"},
                ]),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        param(&body, "result").unwrap()["valueBoolean"],
        true,
        "{body}"
    );

    // Together with a code system of the outer value set: not combined.
    let (status, body) = app.post("/import", bundles::r4_bundle().to_string()).await;
    assert!(status.is_success(), "{status}: {body}");
    let mixed = outer(json!([
        {"valueSet": [url]},
        {"system": bundles::ANATOMY_CS_URL},
    ]));
    let (status, body) = app
        .post("/ValueSet/$expand", request(mixed, json!([])))
        .await;
    assert_refused(status, &body, "VALUESET_STORED_EXPANSION_IMPORT");
}

/// A code system the server does not have but the request supplies is not
/// an unknown one when a code of it is validated against a stored expansion.
async fn a_supplied_code_system_is_known(app: &impl App, url: &str) {
    let code_system = json!({
        "resourceType": "CodeSystem",
        "url": CS,
        "version": "1.0.0",
        "status": "active",
        "content": "complete",
        "concept": [
            {"code": "a", "display": "Alpha"},
            {"code": "c", "display": "Gamma", "concept": [{"code": "d", "display": "Delta"}]},
        ],
    });
    let mut value_set = stored_value_set(url);
    value_set.as_object_mut().unwrap().remove("compose");
    let request = |supplied: bool| {
        let mut entries = vec![
            json!({"name": "valueSet", "resource": value_set}),
            json!({"name": "system", "valueUri": CS}),
            json!({"name": "code", "valueCode": "d"}),
        ];
        if supplied {
            entries.push(json!({"name": "tx-resource", "resource": code_system}));
        }
        parameters(Value::Array(entries))
    };
    let issue_types = |body: &Value| -> Vec<String> {
        param(body, "issues").unwrap()["resource"]["issue"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| {
                i["details"]["coding"][0]["code"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect()
    };

    let (status, body) = app.post("/ValueSet/$validate-code", request(true)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        param(&body, "result").unwrap()["valueBoolean"],
        false,
        "{body}"
    );
    assert_eq!(issue_types(&body), ["not-in-vs"], "{body}");
    assert_eq!(param(&body, "display").unwrap()["valueString"], "Delta");
    assert!(param(&body, "x-unknown-system").is_none(), "{body}");

    // Without it the code system is unknown, and the answer says so.
    let (status, body) = app.post("/ValueSet/$validate-code", request(false)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        issue_types(&body).contains(&"not-found".to_string()),
        "{body}"
    );
}

/// One body sent to `$expand` and to `$validate-code` gets one answer: both
/// resolve the imports of the value set with the `tx-resource`s of the
/// request, so both find its compose usable and neither falls back to the
/// expansion it carries.
async fn one_body_gets_one_answer(app: &impl App, url: &str) {
    let supplied = format!("{url}/supplied");
    // Usable only when the request's own value set is seen: its compose
    // imports one that is not on the server. What it carries is out of date.
    let value_set = json!({
        "resourceType": "ValueSet",
        "url": url,
        "version": "1.0.0",
        "status": "active",
        "compose": {"include": [{"valueSet": [supplied]}]},
        "expansion": {
            "timestamp": "2026-12-01T00:00:00Z",
            "parameter": [{"name": "used-codesystem", "valueUri": format!("{CS}|1.0.0")}],
            "contains": [{"system": CS, "version": "1.0.0", "code": "stale", "display": "Stale"}]
        }
    });
    let body = |code: &str| {
        parameters(json!([
            {"name": "valueSet", "resource": value_set},
            {"name": "tx-resource", "resource": stored_value_set(&supplied)},
            {"name": "system", "valueUri": CS},
            {"name": "code", "valueCode": code},
        ]))
    };

    let (status, expanded) = app.post("/ValueSet/$expand", body("a")).await;
    assert_eq!(status, StatusCode::OK, "{expanded}");
    assert_eq!(codes(&expanded), ["a", "b", "c", "c1"], "{expanded}");

    for (code, member) in [("a", true), ("c1", true), ("stale", false)] {
        let (status, body) = app.post("/ValueSet/$validate-code", body(code)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            param(&body, "result").unwrap()["valueBoolean"],
            member,
            "{code}: {body}"
        );
    }

    // Without the supplied value set the import is not found: both fall
    // back to what the value set carries, again alike.
    let alone = |code: &str| {
        parameters(json!([
            {"name": "valueSet", "resource": value_set},
            {"name": "system", "valueUri": CS},
            {"name": "code", "valueCode": code},
        ]))
    };
    let (status, expanded) = app.post("/ValueSet/$expand", alone("a")).await;
    assert_eq!(status, StatusCode::OK, "{expanded}");
    assert_eq!(codes(&expanded), ["stale"], "{expanded}");
    for (code, member) in [("a", false), ("stale", true)] {
        let (status, body) = app.post("/ValueSet/$validate-code", alone(code)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            param(&body, "result").unwrap()["valueBoolean"],
            member,
            "{code}: {body}"
        );
    }
}

/// A `$batch-validate-code` entry that a stored expansion refuses carries
/// what `ValueSet/$validate-code` answers for the same entry, and the other
/// entries of the batch are answered.
async fn a_refusal_in_a_batch_is_what_the_operation_answers(app: &impl App, url: &str) {
    // Made with a filter the request does not repeat.
    let mut value_set = stored_value_set(url);
    value_set.as_object_mut().unwrap().remove("compose");
    value_set["expansion"]["parameter"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name": "filter", "valueString": "a"}));

    let single = parameters(json!([
        {"name": "valueSet", "resource": value_set},
        {"name": "system", "valueUri": CS},
        {"name": "code", "valueCode": "a"},
    ]));
    let (status, refused) = app.post("/ValueSet/$validate-code", single).await;
    assert_refused(status, &refused, "VALUESET_STORED_EXPANSION_PARAMETER");

    let entry = |code: &str| {
        json!({"name": "validation", "resource": {
            "resourceType": "Parameters",
            "parameter": [
                {"name": "system", "valueUri": CS},
                {"name": "code", "valueCode": code},
            ],
        }})
    };
    let batch = parameters(json!([
        {"name": "tx-resource", "resource": value_set},
        entry("a"),
        entry("b"),
    ]));
    let (status, body) = app.post("/ValueSet/$batch-validate-code", batch).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let slots = body["parameter"].as_array().unwrap();
    assert_eq!(slots.len(), 2, "{body}");
    for slot in slots {
        assert_eq!(slot["name"], "validation", "{body}");
        assert_eq!(slot["resource"], refused, "{body}");
    }
}

/// A value set answered from the expansion it carries is asked about
/// supplements only through what that expansion records (`used-supplement`).
/// Whether the server has the supplement, what code system it is for and
/// which version it names decide nothing: those are checks of an expansion
/// that is made here.
async fn supplements_are_what_the_expansion_records(app: &impl App, url: &str) {
    let recorded = format!("{url}/supplement-recorded");
    let elsewhere = format!("{url}/supplement-elsewhere");
    let unknown = format!("{url}/supplement-unknown");
    // On the server: a supplement for another code system, in version 1.0.0.
    let bundle = json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": [
            {"resource": {
                "resourceType": "CodeSystem", "url": format!("{url}/other-cs"),
                "version": "1.0.0", "status": "active", "content": "complete",
                "concept": [{"code": "x", "display": "X"}]
            }},
            {"resource": {
                "resourceType": "CodeSystem", "url": elsewhere, "version": "1.0.0",
                "status": "active", "content": "supplement",
                "supplements": format!("{url}/other-cs|1.0.0"),
                "concept": [{"code": "x", "designation": [{"language": "de", "value": "Ix"}]}]
            }},
        ],
    });
    let (status, body) = app.post("/import", bundle.to_string()).await;
    assert!(status.is_success(), "{status}: {body}");

    // The value set names a supplement itself, one the server does not have.
    let mut value_set = stored_value_set(url);
    value_set["extension"] = json!([{
        "url": "http://hl7.org/fhir/StructureDefinition/valueset-supplement",
        "valueCanonical": recorded,
    }]);
    value_set["expansion"]["parameter"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name": "used-supplement", "valueUri": format!("{recorded}|2.0.0")}));
    let request = |operation: &str, supplements: &[String]| {
        let mut entries = vec![json!({"name": "valueSet", "resource": value_set})];
        if operation == "$validate-code" {
            entries.push(json!({"name": "system", "valueUri": CS}));
            entries.push(json!({"name": "code", "valueCode": "a"}));
        }
        for supplement in supplements {
            entries.push(json!({"name": "useSupplement", "valueCanonical": supplement}));
        }
        parameters(Value::Array(entries))
    };
    let expand = |supplements: Vec<String>| {
        let body = request("$expand", &supplements);
        async move { app.post("/ValueSet/$expand", body).await }
    };

    // None asked for, and the one it was made with, in that version or none.
    for asked in [
        vec![],
        vec![recorded.clone()],
        vec![format!("{recorded}|2.0.0")],
    ] {
        let (status, body) = expand(asked.clone()).await;
        assert_eq!(status, StatusCode::OK, "{asked:?}: {body}");
        assert_eq!(codes(&body), ["a", "b", "c", ">c1"], "{asked:?}: {body}");
    }
    // One it was not made with: not on the server, on the server for another
    // code system (in its version and in another), and another version of
    // the one it was made with. Each is refused as a stored expansion that
    // does not have it, not as a supplement that is not found.
    for asked in [
        unknown.clone(),
        elsewhere.clone(),
        format!("{elsewhere}|1.0.0"),
        format!("{elsewhere}|9.9.9"),
        format!("{recorded}|1.0.0"),
    ] {
        let (status, body) = expand(vec![asked.clone()]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{asked}: {body}");
        assert_refused(status, &body, "VALUESET_STORED_EXPANSION_MISSING");
    }

    // Supplements do not decide membership.
    for asked in [
        vec![],
        vec![recorded.clone()],
        vec![unknown.clone()],
        vec![elsewhere.clone()],
    ] {
        let (status, body) = app
            .post(
                "/ValueSet/$validate-code",
                request("$validate-code", &asked),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{asked:?}: {body}");
        assert_eq!(
            param(&body, "result").unwrap()["valueBoolean"],
            true,
            "{asked:?}: {body}"
        );
    }
}

#[cfg(feature = "sqlite")]
mod sqlite {
    use super::*;
    use common::TestApp;

    #[tokio::test]
    async fn a_value_set_created_over_rest_is_answered_from_its_expansion() {
        let app = TestApp::with_resource_store();
        created_over_rest(&app, "http://hts.test/stored-expansion/rest").await;
    }

    #[tokio::test]
    async fn an_imported_value_set_is_answered_from_its_expansion() {
        imported_in_a_bundle(
            &TestApp::new(),
            "http://hts.test/stored-expansion/bundle",
            "stored-expansion-bundle",
        )
        .await;
    }

    #[tokio::test]
    async fn a_compose_that_can_be_expanded_wins_over_the_stored_expansion() {
        a_usable_compose_wins(&TestApp::new(), "http://hts.test/stored-expansion/usable").await;
    }

    #[tokio::test]
    async fn an_import_of_a_value_set_with_a_stored_expansion_is_expanded() {
        let app = TestApp::with_resource_store();
        imported_by_another_value_set(&app, "http://hts.test/stored-expansion/inner").await;
    }

    #[tokio::test]
    async fn a_code_system_supplied_with_the_request_is_not_unknown() {
        a_supplied_code_system_is_known(&TestApp::new(), "http://hts.test/stored-expansion/tx")
            .await;
    }

    #[tokio::test]
    async fn a_refusal_in_a_batch_is_what_validate_code_answers() {
        a_refusal_in_a_batch_is_what_the_operation_answers(
            &TestApp::new(),
            "http://hts.test/stored-expansion/batch",
        )
        .await;
    }

    #[tokio::test]
    async fn supplements_are_checked_against_what_the_expansion_records() {
        supplements_are_what_the_expansion_records(
            &TestApp::new(),
            "http://hts.test/stored-expansion/supp",
        )
        .await;
    }

    #[tokio::test]
    async fn expand_and_validate_code_resolve_imports_alike() {
        one_body_gets_one_answer(&TestApp::new(), "http://hts.test/stored-expansion/both").await;
    }
}

#[cfg(feature = "postgres")]
mod postgres {
    use super::*;
    use common::TestAppPg;

    #[tokio::test(flavor = "multi_thread")]
    async fn a_value_set_created_over_rest_is_answered_from_its_expansion() {
        let app = TestAppPg::new_isolated().await;
        created_over_rest(&app, "http://hts.test/stored-expansion/pg-rest").await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_imported_value_set_is_answered_from_its_expansion() {
        let app = TestAppPg::new_isolated().await;
        imported_in_a_bundle(
            &app,
            "http://hts.test/stored-expansion/pg-bundle",
            "stored-expansion-pg-bundle",
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_compose_that_can_be_expanded_wins_over_the_stored_expansion() {
        let app = TestAppPg::new_isolated().await;
        a_usable_compose_wins(&app, "http://hts.test/stored-expansion/pg-usable").await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_import_of_a_value_set_with_a_stored_expansion_is_expanded() {
        let app = TestAppPg::new_isolated().await;
        imported_by_another_value_set(&app, "http://hts.test/stored-expansion/pg-inner").await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_code_system_supplied_with_the_request_is_not_unknown() {
        let app = TestAppPg::new_isolated().await;
        a_supplied_code_system_is_known(&app, "http://hts.test/stored-expansion/pg-tx").await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_refusal_in_a_batch_is_what_validate_code_answers() {
        let app = TestAppPg::new_isolated().await;
        a_refusal_in_a_batch_is_what_the_operation_answers(
            &app,
            "http://hts.test/stored-expansion/pg-batch",
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn supplements_are_checked_against_what_the_expansion_records() {
        let app = TestAppPg::new_isolated().await;
        supplements_are_what_the_expansion_records(
            &app,
            "http://hts.test/stored-expansion/pg-supp",
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn expand_and_validate_code_resolve_imports_alike() {
        let app = TestAppPg::new_isolated().await;
        one_body_gets_one_answer(&app, "http://hts.test/stored-expansion/pg-both").await;
    }
}
