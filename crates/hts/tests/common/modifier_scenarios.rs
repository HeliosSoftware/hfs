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

    for route in ["/$closure", "/ConceptMap/$closure"] {
        let closure = json!({"resourceType": "Parameters", "parameter": [
            {"name": "name", "valueString": format!("{ns}-closure")},
            {"name": "concept", "valueCoding": {"system": cs, "code": "a"}}
        ]});
        assert_refused(
            &post(router, route, &closure).await,
            cs_id,
            cs_path,
            UNKNOWN,
        );
    }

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

    // An entry of `CodeSystem/$batch-validate-code` is answered as
    // `$validate-code` answers it: refused on its own, the others validated.
    let mut refused = parameters(&[("code", "valueCode", "a")]);
    refused["implicitRules"] = json!(RULES);
    let batch = json!({"resourceType": "Parameters", "parameter": [
        {"name": "url", "valueUri": other},
        {"name": "validation", "resource": refused},
        {"name": "validation", "resource": parameters(&[("code", "valueCode", "a")])}
    ]});
    let (status, body) = post(router, "/CodeSystem/$batch-validate-code", &batch).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let first = &body["parameter"][0]["resource"];
    assert_eq!(first["resourceType"], "OperationOutcome", "{body}");
    assert_eq!(first["issue"][0]["code"], "business-rule", "{body}");
    assert_eq!(
        first["issue"][0]["expression"],
        json!(["Parameters.implicitRules"]),
        "{body}"
    );
    let second = &body["parameter"][1]["resource"];
    assert_eq!(second["resourceType"], "Parameters", "{body}");
}

/// The codes of the `match` concepts of a `$translate` response.
fn matched_codes(body: &Value) -> Vec<String> {
    matched(body, "concept")
}

/// The codes of the `part_name` codings of the matches of a `$translate`
/// response.
fn matched(body: &Value, part_name: &str) -> Vec<String> {
    let mut codes: Vec<String> = body["parameter"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|parameter| parameter["name"] == "match")
        .flat_map(|parameter| parameter["part"].as_array().into_iter().flatten())
        .filter(|part| part["name"] == part_name)
        .filter_map(|part| part["valueCoding"]["code"].as_str().map(str::to_string))
        .collect();
    codes.sort();
    codes
}

/// A `$translate` that names no map searches the maps the server chooses;
/// one it must not use is not among them, in either direction, and the
/// other maps answer as before.
pub async fn translate_without_a_url_leaves_refused_maps_out(router: &Router, ns: &str) {
    let src = format!("{ns}/src");
    let tgt = format!("{ns}/tgt");
    let map = |name: &str, target: &str| {
        json!({
            "resourceType": "ConceptMap",
            "url": format!("{ns}/{name}"),
            "version": "1.0.0",
            "status": "active",
            "group": [{"source": src, "target": tgt,
                       "element": [{"code": "a", "target": [{"code": target, "equivalence": "equivalent"}]}]}]
        })
    };
    let mut refused = map("cm-refused", "b");
    refused["group"][0]["element"][0]["modifierExtension"] = modifier();
    let (status, body) = post(
        router,
        "/import",
        &bundle(&[
            code_system(&src),
            code_system(&tgt),
            map("cm-clean", "a1"),
            refused,
        ]),
    )
    .await;
    assert!(status.is_success(), "import: {status} {body}");

    // Forward: only the usable map answers.
    let forward = [
        parameters(&[("system", "valueUri", &src), ("code", "valueCode", "a")]),
        parameters(&[
            ("system", "valueUri", &src),
            ("code", "valueCode", "a"),
            ("targetSystem", "valueUri", &tgt),
        ]),
        json!({"resourceType": "Parameters", "parameter": [
            {"name": "coding", "valueCoding": {"system": src, "code": "a"}}
        ]}),
    ];
    for request in &forward {
        let (status, body) = post(router, "/ConceptMap/$translate", request).await;
        assert_eq!(status, StatusCode::OK, "{request}: {body}");
        assert_eq!(matched_codes(&body), ["a1"], "{request}: {body}");
    }
    for query in [
        format!("/ConceptMap/$translate?system={src}&code=a"),
        format!("/ConceptMap/$translate?system={src}&code=a&targetSystem={tgt}"),
    ] {
        let (status, body) = call(router, "GET", &query, None).await;
        assert_eq!(status, StatusCode::OK, "{query}: {body}");
        assert_eq!(matched_codes(&body), ["a1"], "{query}: {body}");
    }

    // Reverse: the target only the refused map knows finds nothing; the one
    // of the usable map is found.
    // The target concept is named (`targetCode`), which an R4 and an R5
    // server both read; R4's `reverse` is refused by an R5 server.
    let reverse = |code: &str| {
        json!({"resourceType": "Parameters", "parameter": [
            {"name": "targetSystem", "valueUri": tgt},
            {"name": "targetCode", "valueCode": code}
        ]})
    };
    let (status, body) = post(router, "/ConceptMap/$translate", &reverse("b")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(matched_codes(&body), [] as [&str; 0], "{body}");
    let query = format!("/ConceptMap/$translate?targetSystem={tgt}&targetCode=b");
    let (status, body) = call(router, "GET", &query, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(matched_codes(&body), [] as [&str; 0], "{body}");
    let (status, body) = post(router, "/ConceptMap/$translate", &reverse("a1")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(matched(&body, "sourceConcept"), ["a"], "{body}");

    // Named, the refused map is refused.
    let named = parameters(&[
        ("url", "valueUri", &format!("{ns}/cm-refused")),
        ("system", "valueUri", &src),
        ("code", "valueCode", "a"),
    ]);
    assert_refused(
        &post(router, "/ConceptMap/$translate", &named).await,
        "CONCEPTMAP_MODIFIER_EXTENSION_UNKNOWN",
        "ConceptMap.group[0].element[0]",
        UNKNOWN,
    );
}

/// A stored ValueSet uses the supplements its `valueset-supplement`
/// extension names, so a refused one refuses the ValueSet, and every
/// ValueSet that includes it.
pub async fn a_stored_value_set_with_a_refused_supplement_is_refused(router: &Router, ns: &str) {
    let clean = format!("{ns}/clean");
    let supplement = |name: &str| {
        json!({
            "resourceType": "CodeSystem",
            "url": format!("{ns}/{name}"),
            "version": "1.0.0",
            "status": "active",
            "content": "supplement",
            "supplements": clean,
            "concept": [{"code": "a", "designation": [{"language": "de", "value": "Ah"}]}]
        })
    };
    let with_supplement = |name: &str, supplement: &str| {
        let mut vs = value_set(&format!("{ns}/{name}"), json!({"system": clean}));
        vs["extension"] = json!([{
            "url": "http://hl7.org/fhir/StructureDefinition/valueset-supplement",
            "valueCanonical": format!("{ns}/{supplement}")
        }]);
        vs
    };
    let mut refused = supplement("supplement-refused");
    refused["modifierExtension"] = modifier();
    let (status, body) = post(
        router,
        "/import",
        &bundle(&[
            code_system(&clean),
            supplement("supplement-clean"),
            refused,
            with_supplement("vs-refused", "supplement-refused"),
            with_supplement("vs-clean", "supplement-clean"),
            value_set(
                &format!("{ns}/vs-outer"),
                json!({"valueSet": [format!("{ns}/vs-refused")]}),
            ),
        ]),
    )
    .await;
    assert!(status.is_success(), "import: {status} {body}");

    for name in ["vs-refused", "vs-outer"] {
        let url = format!("{ns}/{name}");
        let expand = parameters(&[("url", "valueUri", &url)]);
        assert_refused(
            &post(router, "/ValueSet/$expand", &expand).await,
            "CODESYSTEM_MODIFIER_EXTENSION_UNKNOWN",
            "CodeSystem",
            UNKNOWN,
        );
        let query = format!("/ValueSet/$expand?url={url}");
        assert_refused(
            &call(router, "GET", &query, None).await,
            "CODESYSTEM_MODIFIER_EXTENSION_UNKNOWN",
            "CodeSystem",
            UNKNOWN,
        );
        let validate = parameters(&[
            ("url", "valueUri", &url),
            ("system", "valueUri", &clean),
            ("code", "valueCode", "a"),
        ]);
        assert_refused(
            &post(router, "/ValueSet/$validate-code", &validate).await,
            "CODESYSTEM_MODIFIER_EXTENSION_UNKNOWN",
            "CodeSystem",
            UNKNOWN,
        );
    }
    let expand = parameters(&[("url", "valueUri", &format!("{ns}/vs-clean"))]);
    let (status, body) = post(router, "/ValueSet/$expand", &expand).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// Only a parameter that carries a canonical names a resource: text that
/// happens to equal the URL of a refused one does not.
pub async fn text_equal_to_a_refused_url_is_not_a_reference(router: &Router, ns: &str) {
    let cs = format!("{ns}/cs");
    let clean = format!("{ns}/clean");
    let vs_clean = format!("{ns}/vs-clean");
    let mut refused = code_system(&cs);
    refused["implicitRules"] = json!(RULES);
    let (status, body) = post(
        router,
        "/import",
        &bundle(&[
            refused,
            code_system(&clean),
            value_set(&vs_clean, json!({"system": clean})),
        ]),
    )
    .await;
    assert!(status.is_success(), "import: {status} {body}");

    let expand = parameters(&[
        ("url", "valueUri", &vs_clean),
        ("filter", "valueString", &cs),
    ]);
    let (status, body) = post(router, "/ValueSet/$expand", &expand).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let query = format!("/ValueSet/$expand?url={vs_clean}&filter={cs}");
    let (status, body) = call(router, "GET", &query, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let validate = parameters(&[
        ("url", "valueUri", &clean),
        ("code", "valueCode", "a"),
        ("display", "valueString", &cs),
    ]);
    let (status, body) = post(router, "/CodeSystem/$validate-code", &validate).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let query = format!("/CodeSystem/$validate-code?url={clean}&code=a&display={cs}");
    let (status, body) = call(router, "GET", &query, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The same URL where a canonical belongs is a reference, in both forms.
    let query = format!("/CodeSystem/$validate-code?url={cs}&code=a");
    assert_refused(
        &call(router, "GET", &query, None).await,
        "CODESYSTEM_IMPLICIT_RULES_UNKNOWN",
        "CodeSystem.implicitRules",
        RULES,
    );
}

/// The cost of the check does not grow with what is refused in the store.
///
/// `counts` reads the backend's `(index loads, reference statements)`. With a
/// few hundred refused resources, and a refused CodeSystem that hundreds of
/// ValueSets include, the first operation after a write runs one statement
/// to read the index and at most one per level of the ValueSets it names;
/// requests that arrive together share the one index read.
pub async fn the_check_costs_a_bounded_number_of_statements(
    router: &Router,
    ns: &str,
    counts: &(dyn Fn() -> (u64, u64) + Sync),
) {
    const REFUSED: usize = 300;
    const DEPENDENTS: usize = 300;
    let wide = format!("{ns}/wide");
    let clean = format!("{ns}/clean");
    let vs_clean = format!("{ns}/vs-clean");

    let mut resources = vec![
        code_system(&clean),
        value_set(&vs_clean, json!({"system": clean})),
    ];
    let mut refused_wide = code_system(&wide);
    refused_wide["implicitRules"] = json!(RULES);
    resources.push(refused_wide);
    for n in 0..REFUSED {
        resources.push(json!({
            "resourceType": "CodeSystem", "url": format!("{ns}/refused-{n}"), "version": "1.0.0",
            "status": "active", "content": "complete", "implicitRules": RULES,
            "concept": [{"code": "a"}]
        }));
    }
    for n in 0..DEPENDENTS {
        resources.push(value_set(
            &format!("{ns}/dependent-{n}"),
            json!({"system": wide}),
        ));
    }
    // dependent-0 three levels down.
    resources.push(value_set(
        &format!("{ns}/level-1"),
        json!({"valueSet": [format!("{ns}/dependent-0")]}),
    ));
    resources.push(value_set(
        &format!("{ns}/level-2"),
        json!({"valueSet": [format!("{ns}/level-1")]}),
    ));
    let (status, body) = post(router, "/import", &bundle(&resources)).await;
    assert!(status.is_success(), "import: {status} {body}");

    let lookup = parameters(&[("system", "valueUri", &clean), ("code", "valueCode", "a")]);
    let expand = |url: &str| parameters(&[("url", "valueUri", url)]);
    let since = |start: (u64, u64)| {
        let now = counts();
        (now.0 - start.0, now.1 - start.1)
    };

    // The first operation after the write: the index, and one question
    // about the system it names.
    let start = counts();
    let (status, body) = post(router, "/CodeSystem/$lookup", &lookup).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (loads, references) = since(start);
    assert_eq!(loads, 1, "one statement reads the index");
    assert!(references <= 1, "{references} reference statements");

    // A ValueSet costs one statement per level, however many resources are
    // refused and however many ValueSets depend on them.
    let start = counts();
    let (status, body) = post(router, "/ValueSet/$expand", &expand(&vs_clean)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(since(start).1 <= 2, "{:?}", since(start));
    let start = counts();
    let level_2 = format!("{ns}/level-2");
    let (status, _) = post(router, "/ValueSet/$expand", &expand(&level_2)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(since(start).0, 0);
    assert!(since(start).1 <= 3, "{:?}", since(start));
    let start = counts();
    for n in [1, DEPENDENTS / 2, DEPENDENTS - 1] {
        let url = format!("{ns}/dependent-{n}");
        let (status, _) = post(router, "/ValueSet/$expand", &expand(&url)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }
    assert_eq!(since(start).0, 0);
    assert!(since(start).1 <= 3, "{:?}", since(start));

    // Asked again, nothing is read.
    let start = counts();
    let (status, _) = post(router, "/CodeSystem/$lookup", &lookup).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = post(router, "/ValueSet/$expand", &expand(&vs_clean)).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = post(router, "/ValueSet/$expand", &expand(&level_2)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(since(start), (0, 0));

    // A write drops the index; requests that arrive together read it once.
    let (status, body) = post(router, "/CodeSystem", &code_system(&format!("{ns}/new"))).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let start = counts();
    const TOGETHER: u64 = 16;
    let mut requests = tokio::task::JoinSet::new();
    for _ in 0..TOGETHER {
        let router = router.clone();
        let lookup = lookup.clone();
        requests.spawn(async move { post(&router, "/CodeSystem/$lookup", &lookup).await.0 });
    }
    while let Some(status) = requests.join_next().await {
        assert_eq!(status.unwrap(), StatusCode::OK);
    }
    let (loads, references) = since(start);
    assert_eq!(
        loads, 1,
        "requests that arrive together share one index read"
    );
    assert!(references <= TOGETHER, "{references} reference statements");
}

/// A global supplement is used without anything naming it, so one the server
/// must not use is not applied; the code system it supplements answers
/// without it, and a usable global supplement is applied as before.
pub async fn a_refused_global_supplement_is_left_out(router: &Router, ns: &str) {
    let global = |name: &str, base: &str, designation: &str| {
        json!({
            "resourceType": "CodeSystem",
            "url": format!("{ns}/{name}"),
            "version": "1.0.0",
            "status": "active",
            "content": "supplement",
            "supplements": format!("{ns}/{base}"),
            "extension": [{
                "url": "http://hl7.org/fhir/StructureDefinition/codesystem-supplement-global",
                "valueBoolean": true
            }],
            "concept": [{"code": "a", "designation": [{"language": "de", "value": designation}]}]
        })
    };
    let mut refused = global("supplement-refused", "one", "Refused-Ah");
    refused["modifierExtension"] = modifier();
    let (status, body) = post(
        router,
        "/import",
        &bundle(&[
            code_system(&format!("{ns}/one")),
            code_system(&format!("{ns}/two")),
            refused,
            global("supplement-clean", "two", "Clean-Ah"),
        ]),
    )
    .await;
    assert!(status.is_success(), "import: {status} {body}");

    let lookup = |base: &str| {
        parameters(&[
            ("system", "valueUri", &format!("{ns}/{base}")),
            ("code", "valueCode", "a"),
        ])
    };
    let (status, body) = post(router, "/CodeSystem/$lookup", &lookup("two")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.to_string().contains("Clean-Ah"), "{body}");

    let (status, body) = post(router, "/CodeSystem/$lookup", &lookup("one")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body.to_string().contains("Refused-Ah"), "{body}");
    assert!(!body.to_string().contains("supplement-refused"), "{body}");
    let expand = json!({"resourceType": "Parameters", "parameter": [
        {"name": "valueSet", "resource": value_set(
            &format!("{ns}/vs"), json!({"system": format!("{ns}/one")}))},
        {"name": "includeDesignations", "valueBoolean": true}
    ]});
    let (status, body) = post(router, "/ValueSet/$expand", &expand).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body.to_string().contains("Refused-Ah"), "{body}");

    // Named, it is refused.
    let named = with(
        lookup("one"),
        json!({"name": "useSupplement", "valueCanonical": format!("{ns}/supplement-refused")}),
    );
    assert_refused(
        &post(router, "/CodeSystem/$lookup", &named).await,
        "CODESYSTEM_MODIFIER_EXTENSION_UNKNOWN",
        "CodeSystem",
        UNKNOWN,
    );
}

/// What a request sends cannot talk the check out of following a stored
/// ValueSet to a refused resource: not thousands of other names, and not
/// names long enough to fill what the server remembers. `memo` reads the
/// `(entries, bytes)` the backend remembers about named URLs.
pub async fn names_in_the_request_do_not_weaken_the_check(
    router: &Router,
    ns: &str,
    memo: &(dyn Fn() -> (usize, usize) + Sync),
) {
    let cs = format!("{ns}/cs");
    let level = |n: usize| format!("{ns}/level-{n}");
    let mut refused = code_system(&cs);
    refused["implicitRules"] = json!(RULES);
    let (status, body) = post(
        router,
        "/import",
        &bundle(&[
            refused,
            value_set(&level(0), json!({"system": cs})),
            value_set(&level(1), json!({"valueSet": [level(0)]})),
            value_set(&level(2), json!({"valueSet": [level(1)]})),
        ]),
    )
    .await;
    assert!(status.is_success(), "import: {status} {body}");
    let message_id = "CODESYSTEM_IMPLICIT_RULES_UNKNOWN";
    let path = "CodeSystem.implicitRules";

    // More names than the check follows stored ValueSets, before and after
    // the one that matters, as strings and as URIs.
    for (count, key, first) in [
        (20_050, "valueString", true),
        (20_050, "valueString", false),
        (10_050, "valueUri", true),
        (40_050, "valueString", false),
    ] {
        let mut parameter: Vec<Value> = (0..count)
            .map(|n| json!({"name": "system-version", key: format!("http://d{count}.example/{n}|1")}))
            .collect();
        let target = json!({"name": "url", "valueUri": level(if first { 0 } else { 2 })});
        if first {
            parameter.insert(0, target);
        } else {
            parameter.push(target);
        }
        let expand = json!({"resourceType": "Parameters", "parameter": parameter});
        assert_refused(
            &post(router, "/ValueSet/$expand", &expand).await,
            message_id,
            path,
            RULES,
        );
    }
    // The same in an inline ValueSet that imports the stored one, with as many
    // entries as one may have.
    let mut include: Vec<Value> = (0..999)
        .map(|n| json!({"system": format!("http://i.example/{n}"), "concept": [{"code": "z"}]}))
        .collect();
    include.push(json!({"valueSet": [level(2)]}));
    let mut inline = value_set(&format!("{ns}/inline"), json!({}));
    inline["compose"]["include"] = json!(include);
    let expand = json!({"resourceType": "Parameters", "parameter": [
        {"name": "valueSet", "resource": inline}
    ]});
    assert_refused(
        &post(router, "/ValueSet/$expand", &expand).await,
        message_id,
        path,
        RULES,
    );

    // Long names are not kept, and what is kept stays within its bound.
    for request in 0..4 {
        let include: Vec<Value> = (0..12)
            .map(|n| {
                let system = format!("http://m.example/{request}-{n}-{}", "x".repeat(300_000));
                json!({"system": system, "concept": [{"code": "z"}]})
            })
            .collect();
        let mut inline = value_set(&format!("{ns}/long"), json!({}));
        inline["compose"]["include"] = json!(include);
        let expand = json!({"resourceType": "Parameters", "parameter": [
            {"name": "valueSet", "resource": inline}
        ]});
        let (status, body) = post(router, "/ValueSet/$expand", &expand).await;
        assert_ne!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        let (_, bytes) = memo();
        assert!(
            bytes <= helios_hts::modifiers::MAX_REMEMBERED_BYTES,
            "{bytes} bytes remembered"
        );
    }
    let (entries, bytes) = memo();
    assert!(
        bytes < entries * 4096 + 1,
        "{entries} entries, {bytes} bytes"
    );

    // While other requests keep naming new URLs, a plain request is refused
    // every time.
    let flood = {
        let router = router.clone();
        let url = level(2);
        tokio::spawn(async move {
            for round in 0..30 {
                let mut parameter: Vec<Value> = (0..5_000)
                    .map(|n| {
                        json!({"name": "system-version",
                                    "valueString": format!("http://f{round}.example/{n}|1")})
                    })
                    .collect();
                parameter.push(json!({"name": "url", "valueUri": url}));
                let expand = json!({"resourceType": "Parameters", "parameter": parameter});
                let (status, _) = post(&router, "/ValueSet/$expand", &expand).await;
                assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            }
        })
    };
    let query = format!("/ValueSet/$expand?url={}", level(2));
    while !flood.is_finished() {
        let (status, body) = call(router, "GET", &query, None).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }
    flood.await.unwrap();
}

/// A ValueSet answered from the expansion stored in it (`ValueSet.expansion`,
/// used when its compose cannot be) is still a ValueSet in use: refused when
/// it carries an unknown modifier extension, anywhere, and when its compose
/// names a refused resource, however the answer would have been produced.
pub async fn a_stored_expansion_does_not_stand_in_for_a_refused_resource(
    router: &Router,
    ns: &str,
) {
    // Not stored: what makes the server answer from the stored expansion.
    let absent = format!("{ns}/absent");
    let refused_cs = format!("{ns}/cs");
    let with_expansion = |name: &str, include: Value| {
        let mut vs = value_set(&format!("{ns}/{name}"), json!({}));
        vs["compose"]["include"] = include;
        vs["expansion"] = json!({
            "identifier": "urn:uuid:4f2a8c1e-9b3d-4e6f-a1c2-7d8e9f0a1b2c",
            "timestamp": "2026-12-01T00:00:00Z",
            "total": 1,
            "parameter": [{"name": "used-codesystem", "valueUri": format!("{absent}|1.0.0")}],
            "contains": [{"system": absent, "version": "1.0.0", "code": "a", "display": "Alpha"}]
        });
        vs
    };
    let mut cs = code_system(&refused_cs);
    cs["implicitRules"] = json!(RULES);
    let mut flagged = with_expansion("flagged", json!([{"system": absent}]));
    flagged["modifierExtension"] = modifier();
    let mut flagged_inside = with_expansion("flagged-inside", json!([{"system": absent}]));
    flagged_inside["expansion"]["contains"][0]["modifierExtension"] = modifier();
    let mut no_compose = with_expansion("no-compose", json!([]));
    no_compose.as_object_mut().unwrap().remove("compose");
    no_compose["modifierExtension"] = modifier();
    let (status, body) = post(
        router,
        "/import",
        &bundle(&[
            cs,
            with_expansion("plain", json!([{"system": absent}])),
            flagged,
            flagged_inside,
            no_compose,
            // The compose cannot be expanded (one system is absent), and it
            // names the refused code system.
            with_expansion(
                "on-refused",
                json!([{"system": absent}, {"system": refused_cs}]),
            ),
            // Imports of ValueSets that are answered from their expansions.
            value_set(
                &format!("{ns}/imports-plain"),
                json!({"valueSet": [format!("{ns}/plain")]}),
            ),
            value_set(
                &format!("{ns}/imports-flagged"),
                json!({"valueSet": [format!("{ns}/flagged")]}),
            ),
            value_set(
                &format!("{ns}/imports-on-refused"),
                json!({"valueSet": [format!("{ns}/on-refused")]}),
            ),
        ]),
    )
    .await;
    assert!(status.is_success(), "import: {status} {body}");

    let expand = |name: &str| parameters(&[("url", "valueUri", &format!("{ns}/{name}"))]);
    let validate = |name: &str| {
        parameters(&[
            ("url", "valueUri", &format!("{ns}/{name}")),
            ("system", "valueUri", &absent),
            ("code", "valueCode", "a"),
        ])
    };

    // The stored expansion answers where nothing is refused.
    for name in ["plain", "imports-plain"] {
        let (status, body) = post(router, "/ValueSet/$expand", &expand(name)).await;
        assert_eq!(status, StatusCode::OK, "{name}: {body}");
        assert_eq!(
            body["expansion"]["contains"][0]["code"], "a",
            "{name}: {body}"
        );
        let (status, body) = post(router, "/ValueSet/$validate-code", &validate(name)).await;
        assert_eq!(status, StatusCode::OK, "{name}: {body}");
    }

    let vs_id = "VALUESET_MODIFIER_EXTENSION_UNKNOWN";
    for (name, message_id, path, url) in [
        ("flagged", vs_id, "ValueSet", UNKNOWN),
        (
            "flagged-inside",
            vs_id,
            "ValueSet.expansion.contains[0]",
            UNKNOWN,
        ),
        ("no-compose", vs_id, "ValueSet", UNKNOWN),
        ("imports-flagged", vs_id, "ValueSet", UNKNOWN),
        (
            "on-refused",
            "CODESYSTEM_IMPLICIT_RULES_UNKNOWN",
            "CodeSystem.implicitRules",
            RULES,
        ),
        (
            "imports-on-refused",
            "CODESYSTEM_IMPLICIT_RULES_UNKNOWN",
            "CodeSystem.implicitRules",
            RULES,
        ),
    ] {
        assert_refused(
            &post(router, "/ValueSet/$expand", &expand(name)).await,
            message_id,
            path,
            url,
        );
        let query = format!("/ValueSet/$expand?url={ns}/{name}");
        assert_refused(
            &call(router, "GET", &query, None).await,
            message_id,
            path,
            url,
        );
        assert_refused(
            &post(router, "/ValueSet/$validate-code", &validate(name)).await,
            message_id,
            path,
            url,
        );
        let batch = json!({"resourceType": "Parameters", "parameter": [
            {"name": "url", "valueUri": format!("{ns}/{name}")},
            {"name": "validation", "resource": parameters(&[
                ("system", "valueUri", &absent), ("code", "valueCode", "a")])}
        ]});
        let (status, body) = post(router, "/ValueSet/$batch-validate-code", &batch).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{name}: {body}");
        assert_eq!(body["issue"][0]["code"], "business-rule", "{name}: {body}");
    }

    // By id, and sent with the request.
    let (_, found) = call(router, "GET", &format!("/ValueSet?url={ns}/flagged"), None).await;
    let id = found["entry"][0]["resource"]["id"]
        .as_str()
        .expect("stored id");
    let by_id = json!({"resourceType": "Parameters", "parameter": []});
    assert_refused(
        &post(router, &format!("/ValueSet/{id}/$expand"), &by_id).await,
        vs_id,
        "ValueSet",
        UNKNOWN,
    );
    let mut inline = with_expansion("inline", json!([{"system": absent}]));
    inline["expansion"]["modifierExtension"] = modifier();
    let sent = json!({"resourceType": "Parameters", "parameter": [
        {"name": "valueSet", "resource": inline}
    ]});
    assert_refused(
        &post(router, "/ValueSet/$expand", &sent).await,
        vs_id,
        "ValueSet.expansion",
        UNKNOWN,
    );
    let mut supplied = with_expansion("supplied", json!([{"system": absent}]));
    supplied["modifierExtension"] = modifier();
    let named = with(
        expand("supplied"),
        json!({"name": "tx-resource", "resource": supplied}),
    );
    assert_refused(
        &post(router, "/ValueSet/$expand", &named).await,
        vs_id,
        "ValueSet",
        UNKNOWN,
    );
}
