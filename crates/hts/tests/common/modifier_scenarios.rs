//! Scenarios for resources that carry a modifier extension or implicit rules
//! the server does not understand (issue #4125), run against both backends:
//! `tests/modifier_extensions.rs` (SQLite) and `tests/postgres_http_tests.rs`.
//!
//! Each scenario takes the router and a URL prefix of its own, so the
//! PostgreSQL tests can share one database.

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use tower::ServiceExt;

const UNKNOWN: &str = "http://example.org/StructureDefinition/unknown-modifier";
const RULES: &str = "http://example.org/implicit-rules/unknown";

async fn call(
    router: &Router,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/fhir+json")
        .header("accept", "application/fhir+json")
        .body(body.map_or_else(Body::empty, |value| Body::from(value.to_string())))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn post(router: &Router, path: &str, body: &Value) -> (StatusCode, Value) {
    call(router, "POST", path, Some(body)).await
}

fn modifier() -> Value {
    json!([{"url": UNKNOWN, "valueString": "changes the meaning"}])
}

fn parameters(entries: &[(&str, &str, &str)]) -> Value {
    let parameter: Vec<Value> = entries
        .iter()
        .map(|(name, key, value)| json!({"name": name, *key: value}))
        .collect();
    json!({"resourceType": "Parameters", "parameter": parameter})
}

fn with(mut parameters: Value, extra: Value) -> Value {
    parameters["parameter"].as_array_mut().unwrap().push(extra);
    parameters
}

fn code_system(url: &str) -> Value {
    json!({
        "resourceType": "CodeSystem",
        "url": url,
        "version": "1.0.0",
        "status": "active",
        "content": "complete",
        "hierarchyMeaning": "is-a",
        "concept": [
            {"code": "a", "display": "A", "concept": [{"code": "a1", "display": "A1"}]},
            {"code": "b", "display": "B"}
        ]
    })
}

fn value_set(url: &str, include: Value) -> Value {
    json!({
        "resourceType": "ValueSet",
        "url": url,
        "version": "1.0.0",
        "status": "active",
        "compose": {"include": [include]}
    })
}

fn bundle(resources: &[Value]) -> Value {
    let entry: Vec<Value> = resources.iter().map(|r| json!({"resource": r})).collect();
    json!({"resourceType": "Bundle", "type": "collection", "entry": entry})
}

/// Asserts the refusal the tx-ecosystem IG specifies and returns the issue.
#[track_caller]
fn assert_refused(
    (status, body): &(StatusCode, Value),
    message_id: &str,
    path: &str,
    url: &str,
) -> Value {
    assert_eq!(*status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["resourceType"], "OperationOutcome", "{body}");
    let issue = &body["issue"][0];
    assert_eq!(issue["severity"], "error", "{body}");
    assert_eq!(issue["code"], "business-rule", "{body}");
    assert_eq!(issue["extension"][0]["valueString"], message_id, "{body}");
    assert_eq!(issue["expression"], json!([path]), "{body}");
    assert_eq!(issue["location"], json!([path]), "{body}");
    assert!(
        issue["details"]["text"]
            .as_str()
            .unwrap_or("")
            .contains(url),
        "{body}"
    );
    issue.clone()
}

/// Imported resources stay readable and are refused by every operation that
/// would use them: directly, through a ValueSet that names them, and by id.
pub async fn stored_resources_are_refused_on_use(router: &Router, ns: &str) {
    let cs = format!("{ns}/cs");
    let clean = format!("{ns}/clean");
    let vs = format!("{ns}/vs");
    let vs_outer = format!("{ns}/vs-outer");
    let vs_clean = format!("{ns}/vs-clean");
    let vs_filter = format!("{ns}/vs-filter");
    let cm = format!("{ns}/cm");

    let mut refused_cs = code_system(&cs);
    refused_cs["concept"][1]["modifierExtension"] = modifier();
    let mut refused_vs = value_set(&vs_filter, json!({"system": clean}));
    refused_vs["compose"]["include"][0]["filter"] = json!([{
        "modifierExtension": modifier(), "property": "concept", "op": "is-a", "value": "a"
    }]);
    let refused_cm = json!({
        "resourceType": "ConceptMap",
        "url": cm,
        "version": "1.0.0",
        "status": "active",
        "implicitRules": RULES,
        "group": [{"source": clean, "target": clean,
                   "element": [{"code": "a", "target": [{"code": "b", "equivalence": "equivalent"}]}]}]
    });
    let (status, body) = post(
        router,
        "/import",
        &bundle(&[
            refused_cs,
            code_system(&clean),
            value_set(&vs, json!({"system": cs})),
            value_set(&vs_outer, json!({"valueSet": [format!("{vs}|1.0.0")]})),
            value_set(&vs_clean, json!({"system": clean})),
            refused_vs,
            refused_cm,
        ]),
    )
    .await;
    assert!(status.is_success(), "import: {status} {body}");

    let cs_id = "CODESYSTEM_MODIFIER_EXTENSION_UNKNOWN";
    let cs_path = "CodeSystem.concept[1]";

    // The code system itself, by every operation and both request forms.
    let lookup = parameters(&[("system", "valueUri", &cs), ("code", "valueCode", "a")]);
    let issue = assert_refused(
        &post(router, "/CodeSystem/$lookup", &lookup).await,
        cs_id,
        cs_path,
        UNKNOWN,
    );
    assert!(issue["details"].get("coding").is_none(), "{issue}");
    let query = format!("/CodeSystem/$lookup?system={cs}&code=a");
    assert_refused(
        &call(router, "GET", &query, None).await,
        cs_id,
        cs_path,
        UNKNOWN,
    );
    let validate = parameters(&[("url", "valueUri", &cs), ("code", "valueCode", "a")]);
    assert_refused(
        &post(router, "/CodeSystem/$validate-code", &validate).await,
        cs_id,
        cs_path,
        UNKNOWN,
    );
    let subsumes = parameters(&[
        ("system", "valueUri", &cs),
        ("codeA", "valueCode", "a"),
        ("codeB", "valueCode", "a1"),
    ]);
    assert_refused(
        &post(router, "/CodeSystem/$subsumes", &subsumes).await,
        cs_id,
        cs_path,
        UNKNOWN,
    );
    let coding = json!({"resourceType": "Parameters", "parameter": [
        {"name": "coding", "valueCoding": {"system": cs, "code": "a"}}
    ]});
    assert_refused(
        &post(router, "/CodeSystem/$validate-code", &coding).await,
        cs_id,
        cs_path,
        UNKNOWN,
    );

    // Value sets that depend on it, one and two steps away.
    for url in [&vs, &vs_outer] {
        let expand = parameters(&[("url", "valueUri", url)]);
        assert_refused(
            &post(router, "/ValueSet/$expand", &expand).await,
            cs_id,
            cs_path,
            UNKNOWN,
        );
        let validate = parameters(&[
            ("url", "valueUri", url),
            ("system", "valueUri", &clean),
            ("code", "valueCode", "a"),
        ]);
        assert_refused(
            &post(router, "/ValueSet/$validate-code", &validate).await,
            cs_id,
            cs_path,
            UNKNOWN,
        );
    }

    // A value set that carries the extension itself is `vs-invalid`.
    let expand = parameters(&[("url", "valueUri", &vs_filter)]);
    let issue = assert_refused(
        &post(router, "/ValueSet/$expand", &expand).await,
        "VALUESET_MODIFIER_EXTENSION_UNKNOWN",
        "ValueSet.compose.include[0].filter[0]",
        UNKNOWN,
    );
    assert_eq!(issue["details"]["coding"][0]["code"], "vs-invalid");

    // A concept map with implicit rules.
    let translate = parameters(&[
        ("url", "valueUri", &cm),
        ("system", "valueUri", &clean),
        ("code", "valueCode", "a"),
    ]);
    assert_refused(
        &post(router, "/ConceptMap/$translate", &translate).await,
        "CONCEPTMAP_IMPLICIT_RULES_UNKNOWN",
        "ConceptMap.implicitRules",
        RULES,
    );

    // Resources next to them are used as before.
    let lookup = parameters(&[("system", "valueUri", &clean), ("code", "valueCode", "a")]);
    let (status, body) = post(router, "/CodeSystem/$lookup", &lookup).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let expand = parameters(&[("url", "valueUri", &vs_clean)]);
    let (status, body) = post(router, "/ValueSet/$expand", &expand).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["expansion"]["total"], 3, "{body}");

    // Reading is not use: the resource comes back as it was stored.
    let (status, found) = call(router, "GET", &format!("/CodeSystem?url={cs}"), None).await;
    assert_eq!(status, StatusCode::OK, "{found}");
    let stored = &found["entry"][0]["resource"];
    assert_eq!(
        stored["concept"][1]["modifierExtension"],
        modifier(),
        "{found}"
    );

    // An operation on the instance uses it.
    let id = stored["id"].as_str().expect("stored id");
    let by_id = parameters(&[("code", "valueCode", "a")]);
    assert_refused(
        &post(router, &format!("/CodeSystem/{id}/$lookup"), &by_id).await,
        cs_id,
        cs_path,
        UNKNOWN,
    );
    let query = format!("/CodeSystem/{id}/$lookup?code=a");
    assert_refused(
        &call(router, "GET", &query, None).await,
        cs_id,
        cs_path,
        UNKNOWN,
    );
}

/// The verdict follows the stored resource through create, update and delete.
pub async fn a_write_changes_the_verdict(router: &Router, ns: &str) {
    let url = format!("{ns}/cs");
    let lookup = parameters(&[("system", "valueUri", &url), ("code", "valueCode", "a")]);

    let (status, created) = post(router, "/CodeSystem", &code_system(&url)).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().expect("created id").to_string();
    let path = format!("/CodeSystem/{id}");
    let (status, body) = post(router, "/CodeSystem/$lookup", &lookup).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let mut refused = code_system(&url);
    refused["id"] = json!(id);
    refused["implicitRules"] = json!(RULES);
    let (status, body) = call(router, "PUT", &path, Some(&refused)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_refused(
        &post(router, "/CodeSystem/$lookup", &lookup).await,
        "CODESYSTEM_IMPLICIT_RULES_UNKNOWN",
        "CodeSystem.implicitRules",
        RULES,
    );
    // Stored and returned unchanged.
    let (status, read) = call(router, "GET", &path, None).await;
    assert_eq!(status, StatusCode::OK, "{read}");
    assert_eq!(read["implicitRules"], RULES, "{read}");

    let mut usable = code_system(&url);
    usable["id"] = json!(id);
    let (status, body) = call(router, "PUT", &path, Some(&usable)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = post(router, "/CodeSystem/$lookup", &lookup).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = call(router, "PUT", &path, Some(&refused)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = post(router, "/CodeSystem/$lookup", &lookup).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (status, _) = call(router, "DELETE", &path, None).await;
    assert!(status.is_success(), "{status}");
    let (status, body) = post(router, "/CodeSystem/$lookup", &lookup).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

/// Resources and parameters of the request itself.
pub async fn request_resources_are_refused_on_use(router: &Router, ns: &str) {
    let cs = format!("{ns}/cs");
    let other = format!("{ns}/other");
    let (status, body) = post(router, "/import", &bundle(&[code_system(&other)])).await;
    assert!(status.is_success(), "import: {status} {body}");

    let mut refused_cs = code_system(&cs);
    refused_cs["concept"][0]["concept"][0]["modifierExtension"] = modifier();
    let tx = json!({"name": "tx-resource", "resource": refused_cs});
    let cs_path = "CodeSystem.concept[0].concept[0]";
    let cs_id = "CODESYSTEM_MODIFIER_EXTENSION_UNKNOWN";

    // A tx-resource the request names is used.
    let lookup = with(
        parameters(&[("system", "valueUri", &cs), ("code", "valueCode", "a")]),
        tx.clone(),
    );
    assert_refused(
        &post(router, "/CodeSystem/$lookup", &lookup).await,
        cs_id,
        cs_path,
        UNKNOWN,
    );
    // Through an inline value set that includes it.
    let expand = json!({"resourceType": "Parameters", "parameter": [
        {"name": "valueSet", "resource": value_set(&format!("{ns}/vs"), json!({"system": cs}))},
        tx.clone()
    ]});
    assert_refused(
        &post(router, "/ValueSet/$expand", &expand).await,
        cs_id,
        cs_path,
        UNKNOWN,
    );
    // One that merely travels with the request is not.
    let lookup = with(
        parameters(&[("system", "valueUri", &other), ("code", "valueCode", "a")]),
        tx.clone(),
    );
    let (status, body) = post(router, "/CodeSystem/$lookup", &lookup).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The value set of the request, wherever the extension is.
    let mut inline = value_set(&format!("{ns}/vs"), json!({"system": other}));
    inline["compose"]["modifierExtension"] = modifier();
    let validate = json!({"resourceType": "Parameters", "parameter": [
        {"name": "valueSet", "resource": inline},
        {"name": "system", "valueUri": other},
        {"name": "code", "valueCode": "a"}
    ]});
    let issue = assert_refused(
        &post(router, "/ValueSet/$validate-code", &validate).await,
        "VALUESET_MODIFIER_EXTENSION_UNKNOWN",
        "ValueSet.compose",
        UNKNOWN,
    );
    assert_eq!(issue["details"]["coding"][0]["code"], "vs-invalid");

    // The Parameters resource and its parameters.
    let mut lookup = parameters(&[("system", "valueUri", &other), ("code", "valueCode", "a")]);
    lookup["parameter"][1]["modifierExtension"] = modifier();
    assert_refused(
        &post(router, "/CodeSystem/$lookup", &lookup).await,
        "PARAMETERS_MODIFIER_EXTENSION_UNKNOWN",
        "Parameters.parameter[1]",
        UNKNOWN,
    );
    let mut lookup = parameters(&[("system", "valueUri", &other), ("code", "valueCode", "a")]);
    lookup["implicitRules"] = json!(RULES);
    for path in [
        "/CodeSystem/$lookup",
        "/CodeSystem/$validate-code",
        "/CodeSystem/$subsumes",
    ] {
        assert_refused(
            &post(router, path, &lookup).await,
            "PARAMETERS_IMPLICIT_RULES_UNKNOWN",
            "Parameters.implicitRules",
            RULES,
        );
    }
    for path in [
        "/ValueSet/$expand",
        "/ValueSet/$validate-code",
        "/ConceptMap/$translate",
    ] {
        let (status, body) = post(router, path, &lookup).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}: {body}");
        assert_eq!(body["issue"][0]["code"], "business-rule", "{path}: {body}");
    }
    // The implicit rules every server accepts.
    lookup["implicitRules"] =
        json!("https://hl7.org/fhir/implicit-rules/omitted-mandatory-interversion-code");
    let (status, body) = post(router, "/CodeSystem/$lookup", &lookup).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // An entry of a batch is refused on its own.
    let mut refused = parameters(&[("url", "valueUri", &other), ("code", "valueCode", "a")]);
    refused["implicitRules"] = json!(RULES);
    let batch = json!({"resourceType": "Bundle", "type": "batch", "entry": [
        {"request": {"method": "POST", "url": "CodeSystem/$validate-code"}, "resource": refused},
        {"request": {"method": "POST", "url": "CodeSystem/$validate-code"},
         "resource": parameters(&[("url", "valueUri", &other), ("code", "valueCode", "a")])}
    ]});
    let (status, body) = post(router, "/", &batch).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["entry"][0]["response"]["status"], "422", "{body}");
    let outcome = body["entry"][0]["response"]["outcome"]
        .as_object()
        .or_else(|| body["entry"][0]["resource"].as_object())
        .expect("entry outcome");
    assert_eq!(outcome["issue"][0]["code"], "business-rule", "{body}");
    assert_eq!(body["entry"][1]["response"]["status"], "200", "{body}");
}
