//! Scenarios for the answer of `ConceptMap/$translate` (issue #4129), run
//! against both backends: `tests/translate_answer.rs` (SQLite) and
//! `tests/postgres_http_tests.rs`.
//!
//! Each scenario takes the router and a URL prefix of its own and imports
//! the same small set of resources under it: two code systems, their value
//! sets, and maps that between them use every feature the answer has to
//! report. The expected answers are written out per FHIR version: the build
//! under test speaks R5 when the `R5` or `R6` feature is on, R4 otherwise.

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use serde_json::{Map, Value, json};
use tower::ServiceExt;

/// Whether the server under test speaks the R5 form of the operation.
pub const R5: bool = cfg!(any(feature = "R5", feature = "R6"));

const COMMENT_EXTENSION: &str =
    "http://hl7.org/fhir/6.0/StructureDefinition/extension-ConceptMap.group.element.comment";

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

/// The names under which the resources of one scenario are stored.
pub struct Names {
    pub ns: String,
}

impl Names {
    pub fn new(ns: &str) -> Self {
        Self { ns: ns.to_owned() }
    }
    pub fn source(&self) -> String {
        format!("{}/cs/source", self.ns)
    }
    pub fn target(&self) -> String {
        format!("{}/cs/target", self.ns)
    }
    /// A code system this server does not hold.
    pub fn elsewhere(&self) -> String {
        format!("{}/cs/elsewhere", self.ns)
    }
    pub fn old(&self) -> String {
        format!("{}/cs/old", self.ns)
    }
    /// A code system this server holds in two versions.
    pub fn versioned(&self) -> String {
        format!("{}/cs/versioned", self.ns)
    }
    pub fn versioned_target(&self) -> String {
        format!("{}/cs/versioned-target", self.ns)
    }
    pub fn vs(&self, name: &str) -> String {
        format!("{}/vs/{name}", self.ns)
    }
    pub fn map(&self, name: &str) -> String {
        format!("{}/cm/{name}", self.ns)
    }
}

fn code_system(url: &str, codes: &[&str]) -> Value {
    let concept: Vec<Value> = codes
        .iter()
        .map(|code| json!({"code": code, "display": format!("Display of {code}")}))
        .collect();
    json!({
        "resourceType": "CodeSystem",
        "url": url,
        "version": "1.0.0",
        "status": "active",
        "content": "complete",
        "caseSensitive": true,
        "concept": concept,
    })
}

fn value_set(url: &str, system: &str, codes: &[&str]) -> Value {
    let concept: Vec<Value> = codes.iter().map(|code| json!({"code": code})).collect();
    json!({
        "resourceType": "ValueSet",
        "url": url,
        "version": "1.0.0",
        "status": "active",
        "compose": {"include": [{"system": system, "concept": concept}]},
    })
}

/// The resources of a scenario.
///
/// | map | what it says |
/// |---|---|
/// | `full` 1.0 | scope `vs/source` (every source code but s6). s1 = t1; s2 is broader than t2 (source comment); s3 is narrower than t3 (target comment); s2b is not related to `gone`, which is no code of the target system; s4 has no mapping (comment); anything else is related to t4 (`unmapped`, fixed, with a display) |
/// | `defer` 2.0 | scope `vs/source`. s7 = t3; anything else: ask `last` |
/// | `last` 3.0 | scope `vs/source`. s8 = t3; anything else is related to `gone` |
/// | `sets` 1.0 | from the target system back to the source system, value sets in place of codes: t1 maps to every code of `vs/s12`; every code of `vs/t23` maps to s3; anything else maps to every code of `vs/s45` |
/// | `versions` 1.0 | two groups from `cs/versioned` to `cs/versioned-target` that differ in the version of the source: from version 1, a1 = v-old; from version 2, a1 = v-new and anything else is related to v-other |
/// | `old` 1.0 | an R4 map from `cs/old`: o1 is `wider` than t1; o2 is `unmatched`; o3 = t2 when the site is left (`dependsOn`), and the product says the units; o4 = a code of a code system this server does not hold; any other code maps to the same code of the target system (`unmapped`, R4 `provided`) |
pub fn resources(names: &Names) -> Vec<Value> {
    let source = names.source();
    let target = names.target();
    vec![
        code_system(
            &source,
            &["s1", "s2", "s2b", "s3", "s4", "s5", "s6", "s7", "s8"],
        ),
        code_system(&target, &["t1", "t2", "t3", "t4"]),
        code_system(&names.old(), &["o1", "o2", "o3", "o4"]),
        value_set(
            &names.vs("source"),
            &source,
            &["s1", "s2", "s2b", "s3", "s4", "s5", "s7", "s8"],
        ),
        value_set(&names.vs("target-some"), &target, &["t1", "t4"]),
        value_set(&names.vs("s12"), &source, &["s1", "s2"]),
        value_set(&names.vs("t23"), &target, &["t2", "t3"]),
        value_set(&names.vs("s45"), &source, &["s4", "s5"]),
        json!({
            "resourceType": "ConceptMap",
            "url": names.map("full"),
            "version": "1.0",
            "status": "active",
            "sourceScopeUri": names.vs("source"),
            "group": [{
                "source": source,
                "target": target,
                "element": [
                    {"code": "s1", "target": [{"code": "t1", "relationship": "equivalent"}]},
                    {"extension": [{"url": COMMENT_EXTENSION, "valueString": "about s2"}],
                     "code": "s2",
                     "target": [{"code": "t2", "relationship": "source-is-broader-than-target"}]},
                    {"code": "s3",
                     "target": [{"code": "t3", "relationship": "source-is-narrower-than-target",
                                 "comment": "about t3"}]},
                    {"code": "s2b", "target": [{"code": "gone", "relationship": "not-related-to"}]},
                    {"extension": [{"url": COMMENT_EXTENSION, "valueString": "s4 is not mapped"}],
                     "code": "s4", "noMap": true}
                ],
                "unmapped": {"mode": "fixed", "code": "t4", "display": "Target four",
                             "relationship": "related-to"}
            }]
        }),
        json!({
            "resourceType": "ConceptMap",
            "url": names.map("defer"),
            "version": "2.0",
            "status": "active",
            "sourceScopeUri": names.vs("source"),
            "group": [{
                "source": source,
                "target": target,
                "element": [{"code": "s7", "target": [{"code": "t3", "relationship": "equivalent"}]}],
                "unmapped": {"mode": "other-map", "otherMap": names.map("last")}
            }]
        }),
        json!({
            "resourceType": "ConceptMap",
            "url": names.map("last"),
            "version": "3.0",
            "status": "active",
            "sourceScopeUri": names.vs("source"),
            "group": [{
                "source": source,
                "target": target,
                "element": [{"code": "s8", "target": [{"code": "t3", "relationship": "equivalent"}]}],
                "unmapped": {"mode": "fixed", "code": "gone", "display": "Gone",
                             "relationship": "related-to"}
            }]
        }),
        json!({
            "resourceType": "ConceptMap",
            "url": names.map("sets"),
            "version": "1.0",
            "status": "active",
            "group": [{
                "source": target,
                "target": source,
                "element": [
                    {"code": "t1",
                     "target": [{"valueSet": names.vs("s12"), "relationship": "equivalent"}]},
                    {"valueSet": names.vs("t23"),
                     "target": [{"code": "s3", "relationship": "equivalent"}]}
                ],
                "unmapped": {"mode": "fixed", "valueSet": names.vs("s45"),
                             "relationship": "related-to"}
            }]
        }),
        json!({
            "resourceType": "ConceptMap",
            "url": names.map("old"),
            "version": "1.0",
            "status": "active",
            "group": [
                {
                    "source": names.old(),
                    "target": target,
                    "element": [
                        {"code": "o1", "target": [{"code": "t1", "equivalence": "wider"}]},
                        {"code": "o2", "target": [{"equivalence": "unmatched"}]},
                        {"code": "o3", "target": [{
                            "code": "t2",
                            "equivalence": "equivalent",
                            "dependsOn": [{"property": "http://example.org/attribute/site",
                                           "system": "http://example.org/sites", "value": "left"}],
                            "product": [{"property": "http://example.org/attribute/units",
                                         "value": "mg"}]
                        }]}
                    ],
                    "unmapped": {"mode": "provided"}
                },
                {
                    "source": names.old(),
                    "target": names.elsewhere(),
                    "element": [
                        {"code": "o4", "target": [{"code": "e1", "equivalence": "equivalent"}]}
                    ]
                }
            ]
        }),
        versioned(&names.versioned(), "1"),
        versioned(&names.versioned(), "2"),
        code_system(&names.versioned_target(), &["v-old", "v-new", "v-other"]),
        json!({
            "resourceType": "ConceptMap",
            "url": names.map("versions"),
            "version": "1.0",
            "status": "active",
            "group": [
                {
                    "source": format!("{}|1", names.versioned()),
                    "target": names.versioned_target(),
                    "element": [
                        {"code": "a1", "target": [{"code": "v-old", "relationship": "equivalent"}]}
                    ]
                },
                {
                    "source": format!("{}|2", names.versioned()),
                    "target": names.versioned_target(),
                    "element": [
                        {"code": "a1", "target": [{"code": "v-new", "relationship": "equivalent"}]}
                    ],
                    "unmapped": {"mode": "fixed", "code": "v-other",
                                 "relationship": "related-to"}
                }
            ]
        }),
    ]
}

/// One version of the code system `url`, with the codes a1 and a2.
fn versioned(url: &str, version: &str) -> Value {
    json!({
        "resourceType": "CodeSystem",
        "url": url,
        "version": version,
        "status": "active",
        "content": "complete",
        "caseSensitive": true,
        "concept": [{"code": "a1", "display": "A one"}, {"code": "a2", "display": "A two"}],
    })
}

pub async fn import(router: &Router, resources: &[Value]) {
    let entry: Vec<Value> = resources.iter().map(|r| json!({"resource": r})).collect();
    let bundle = json!({"resourceType": "Bundle", "type": "collection", "entry": entry});
    let (status, body) = call(router, "POST", "/import", Some(&bundle)).await;
    assert!(status.is_success(), "import: {status} {body}");
}

fn parameters(entries: &[(&str, &str, &str)]) -> Value {
    let parameter: Vec<Value> = entries
        .iter()
        .map(|(name, key, value)| json!({"name": name, *key: value}))
        .collect();
    json!({"resourceType": "Parameters", "parameter": parameter})
}

pub async fn translate(router: &Router, request: &Value) -> (StatusCode, Value) {
    call(router, "POST", "/ConceptMap/$translate", Some(request)).await
}

/// Translate and expect a `Parameters` answer.
async fn answer(router: &Router, request: &Value) -> Value {
    let (status, body) = translate(router, request).await;
    assert_eq!(status, StatusCode::OK, "{request}: {body}");
    assert_eq!(body["resourceType"], "Parameters", "{request}: {body}");
    body
}

fn all<'a>(body: &'a Value, name: &str) -> Vec<&'a Value> {
    body["parameter"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|parameter| parameter["name"] == name)
        .collect()
}

fn result(body: &Value) -> bool {
    let results = all(body, "result");
    assert_eq!(results.len(), 1, "one result: {body}");
    results[0]["valueBoolean"]
        .as_bool()
        .expect("result is a boolean")
}

/// The value of a parameter or part: whatever it has besides its name.
fn value_of(parameter: &Value) -> Value {
    let object = parameter.as_object().expect("a parameter");
    if let Some(parts) = object.get("part") {
        let mut inner = Map::new();
        for part in parts.as_array().into_iter().flatten() {
            inner.insert(part["name"].as_str().unwrap().to_owned(), value_of(part));
        }
        return Value::Object(inner);
    }
    object
        .iter()
        .find(|(key, _)| key.as_str() != "name")
        .map(|(_, value)| value.clone())
        .unwrap_or(Value::Null)
}

/// The matches of an answer, each as an object of its parts. A part that
/// occurs more than once (`dependsOn`, `product`) is a list.
fn matches(body: &Value) -> Vec<Value> {
    all(body, "match")
        .into_iter()
        .map(|found| {
            let mut parts = Map::new();
            for part in found["part"].as_array().into_iter().flatten() {
                let name = part["name"].as_str().unwrap().to_owned();
                if name == "dependsOn" || name == "product" {
                    let list = parts.entry(name).or_insert_with(|| json!([]));
                    list.as_array_mut().unwrap().push(value_of(part));
                } else {
                    assert!(
                        parts.insert(name.clone(), value_of(part)).is_none(),
                        "part {name} twice: {body}"
                    );
                }
            }
            Value::Object(parts)
        })
        .collect()
}

/// A match as this server's FHIR version states it. `relationship` is the
/// pair (R5 code, R4 code).
fn expected(
    concept: Option<Value>,
    relationship: Option<(&str, &str)>,
    origin: &str,
    source_concept: Value,
    more: Value,
) -> Value {
    let mut parts = Map::new();
    match concept {
        Some(concept) => {
            parts.insert("concept".into(), concept);
        }
        None => {
            parts.insert("noMap".into(), json!(true));
        }
    }
    if let Some((r5, r4)) = relationship {
        if R5 {
            parts.insert("relationship".into(), json!(r5));
        } else {
            parts.insert("equivalence".into(), json!(r4));
        }
    }
    parts.insert("originMap".into(), json!(origin));
    if !R5 {
        parts.insert("source".into(), json!(origin));
    }
    parts.insert("sourceConcept".into(), source_concept);
    for (name, value) in more.as_object().into_iter().flatten() {
        parts.insert(name.clone(), value.clone());
    }
    Value::Object(parts)
}

fn coding(system: &str, code: &str) -> Value {
    json!({"system": system, "code": code})
}

fn issue_ids(body: &Value) -> Vec<String> {
    let issues = all(body, "issues");
    assert!(issues.len() <= 1, "one issues parameter: {body}");
    issues
        .first()
        .map(|issues| {
            let outcome = &issues["resource"];
            assert_eq!(outcome["resourceType"], "OperationOutcome", "{body}");
            outcome["issue"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|issue| {
                    assert_eq!(issue["severity"], "error", "{body}");
                    issue["extension"][0]["valueString"]
                        .as_str()
                        .expect("message id")
                        .to_owned()
                })
                .collect()
        })
        .unwrap_or_default()
}

fn only_issue(body: &Value) -> Value {
    let issues = all(body, "issues");
    assert_eq!(issues.len(), 1, "an issues parameter: {body}");
    let list = issues[0]["resource"]["issue"].as_array().expect("issues");
    assert_eq!(list.len(), 1, "one issue: {body}");
    list[0].clone()
}

fn strings(body: &Value, name: &str) -> Vec<String> {
    all(body, name)
        .into_iter()
        .filter_map(|parameter| value_of(parameter).as_str().map(str::to_owned))
        .collect()
}

#[track_caller]
fn assert_names(text: &str, fragments: &[&str]) {
    for fragment in fragments {
        assert!(text.contains(fragment), "'{text}' does not name {fragment}");
    }
}

/// What a client sees of one mapping, forward: `concept`, the relationship
/// in the vocabulary of the version served, `originMap` (R4: `source` too),
/// `sourceConcept`, the map's comments; a `noMap`; and an `error` for a
/// target that is not a code of its code system.
pub async fn matches_have_the_parts_of_the_version_served(router: &Router, ns: &str) {
    let names = Names::new(ns);
    import(router, &resources(&names)).await;
    let (source, target) = (names.source(), names.target());
    let full = format!("{}|1.0", names.map("full"));
    let ask = |code: &str| {
        parameters(&[
            ("url", "valueUri", &names.map("full")),
            ("system", "valueUri", &source),
            ("code", "valueCode", code),
            ("targetSystem", "valueUri", &target),
        ])
    };

    let body = answer(router, &ask("s1")).await;
    assert!(result(&body), "{body}");
    assert_eq!(
        matches(&body),
        [expected(
            Some(coding(&target, "t1")),
            Some(("equivalent", "equivalent")),
            &full,
            coding(&source, "s1"),
            json!({}),
        )],
        "{body}"
    );
    assert!(all(&body, "message").is_empty(), "{body}");
    assert!(all(&body, "issues").is_empty(), "{body}");

    let body = answer(router, &ask("s2")).await;
    assert!(result(&body));
    assert_eq!(
        matches(&body),
        [expected(
            Some(coding(&target, "t2")),
            Some(("source-is-broader-than-target", "narrower")),
            &full,
            coding(&source, "s2"),
            json!({"sourceComment": "about s2"}),
        )],
        "{body}"
    );

    let body = answer(router, &ask("s3")).await;
    assert!(result(&body));
    assert_eq!(
        matches(&body),
        [expected(
            Some(coding(&target, "t3")),
            Some(("source-is-narrower-than-target", "wider")),
            &full,
            coding(&source, "s3"),
            json!({"targetComment": "about t3"}),
        )],
        "{body}"
    );

    // The map says there is no mapping: a match without a concept, and no
    // translation.
    let body = answer(router, &ask("s4")).await;
    assert!(!result(&body), "{body}");
    assert_eq!(
        matches(&body),
        [expected(
            None,
            None,
            &full,
            coding(&source, "s4"),
            json!({"sourceComment": "s4 is not mapped"}),
        )],
        "{body}"
    );
    assert_eq!(issue_ids(&body), ["TRANSLATE_CONCEPTMAP_NO_MAPPING"]);

    // "Not related" is returned as the map states it, and is no translation.
    // Its target is not a code of the target system: an error says so.
    let body = answer(router, &ask("s2b")).await;
    assert!(!result(&body), "{body}");
    assert_eq!(
        matches(&body),
        [expected(
            Some(coding(&target, "gone")),
            Some(("not-related-to", "disjoint")),
            &full,
            coding(&source, "s2b"),
            json!({}),
        )],
        "{body}"
    );
    let errors = strings(&body, "error");
    assert_eq!(errors.len(), 1, "{body}");
    assert_names(&errors[0], &["gone", &target]);

    // No element for the code: the group's `unmapped` answers, with the
    // display it gives.
    let body = answer(router, &ask("s5")).await;
    assert!(result(&body), "{body}");
    assert_eq!(
        matches(&body),
        [expected(
            Some(json!({"system": target, "code": "t4", "display": "Target four"})),
            Some(("related-to", "relatedto")),
            &full,
            coding(&source, "s5"),
            json!({}),
        )],
        "{body}"
    );

    // GET says the same as POST.
    let (status, by_get) = call(
        router,
        "GET",
        &format!(
            "/ConceptMap/$translate?url={}&system={source}&code=s3&targetSystem={target}",
            names.map("full")
        ),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{by_get}");
    assert_eq!(by_get, answer(router, &ask("s3")).await);
}

/// The parameter names of both versions are read: R4 `code`/`system`/
/// `coding`/`codeableConcept`/`targetsystem`, R5 `sourceCode`/
/// `sourceSystem`/`sourceCoding`/`sourceCodeableConcept`/`targetSystem`.
pub async fn the_request_is_read_in_both_spellings(router: &Router, ns: &str) {
    let names = Names::new(ns);
    import(router, &resources(&names)).await;
    let (source, target) = (names.source(), names.target());
    let requests = [
        parameters(&[
            ("system", "valueUri", &source),
            ("code", "valueCode", "s1"),
            ("targetsystem", "valueUri", &target),
        ]),
        parameters(&[
            ("sourceSystem", "valueUri", &source),
            ("sourceCode", "valueCode", "s1"),
            ("targetSystem", "valueUri", &target),
        ]),
        json!({"resourceType": "Parameters", "parameter": [
            {"name": "coding", "valueCoding": {"system": source, "code": "s1"}},
            {"name": "targetsystem", "valueUri": target}
        ]}),
        json!({"resourceType": "Parameters", "parameter": [
            {"name": "sourceCoding", "valueCoding": {"system": source, "code": "s1"}},
            {"name": "targetSystem", "valueUri": target}
        ]}),
        json!({"resourceType": "Parameters", "parameter": [
            {"name": "codeableConcept",
             "valueCodeableConcept": {"coding": [{"system": source, "code": "s1"}]}},
            {"name": "targetsystem", "valueUri": target}
        ]}),
        json!({"resourceType": "Parameters", "parameter": [
            {"name": "sourceCodeableConcept",
             "valueCodeableConcept": {"coding": [{"system": source, "code": "s1"}]}},
            {"name": "targetSystem", "valueUri": target}
        ]}),
    ];
    let first = answer(router, &requests[0]).await;
    assert!(result(&first), "{first}");
    assert_eq!(
        matches(&first),
        [expected(
            Some(coding(&target, "t1")),
            Some(("equivalent", "equivalent")),
            &format!("{}|1.0", names.map("full")),
            coding(&source, "s1"),
            json!({}),
        )],
        "{first}"
    );
    for request in &requests[1..] {
        assert_eq!(answer(router, request).await, first, "{request}");
    }
}

/// A map the request names that gives no translation is an answer with the
/// reason, not an error: `result` false and one `issues` entry.
pub async fn a_named_map_says_why_it_gives_no_translation(router: &Router, ns: &str) {
    let names = Names::new(ns);
    import(router, &resources(&names)).await;
    let (source, target) = (names.source(), names.target());
    let full = names.map("full");

    // The map is not known.
    let unknown = names.map("no-such-map");
    let body = answer(
        router,
        &parameters(&[
            ("url", "valueUri", &unknown),
            ("system", "valueUri", &source),
            ("code", "valueCode", "s1"),
        ]),
    )
    .await;
    assert!(!result(&body), "{body}");
    assert!(matches(&body).is_empty(), "{body}");
    let issue = only_issue(&body);
    assert_eq!(
        issue["extension"][0]["valueString"],
        "TRANSLATE_CONCEPTMAP_UNKNOWN"
    );
    assert_eq!(issue["code"], "not-found");
    assert_eq!(
        issue["details"]["coding"][0],
        json!({"system": "http://hl7.org/fhir/tools/CodeSystem/tx-issue-type", "code": "not-found"})
    );
    assert_names(issue["details"]["text"].as_str().unwrap(), &[&unknown]);

    // The version asked for is not the one stored.
    let body = answer(
        router,
        &parameters(&[
            ("url", "valueUri", &full),
            ("conceptMapVersion", "valueString", "9.9"),
            ("system", "valueUri", &source),
            ("code", "valueCode", "s1"),
        ]),
    )
    .await;
    assert!(!result(&body), "{body}");
    assert_eq!(issue_ids(&body), ["TRANSLATE_CONCEPTMAP_UNKNOWN"]);
    assert_names(
        only_issue(&body)["details"]["text"].as_str().unwrap(),
        &[&format!("{full}|9.9")],
    );

    let reason = |body: &Value, id: &str, tx_issue_type: &str, fragments: &[&str]| {
        assert!(!result(body), "{body}");
        let issue = only_issue(body);
        assert_eq!(issue["extension"][0]["valueString"], id, "{body}");
        assert_eq!(issue["code"], "business-rule", "{body}");
        assert_eq!(
            issue["details"]["coding"][0]["code"], tx_issue_type,
            "{body}"
        );
        assert_names(issue["details"]["text"].as_str().unwrap(), fragments);
    };

    // The code is outside the map's source scope: naming the map does not
    // put it in, and the map's `unmapped` does not answer for it.
    let body = answer(
        router,
        &parameters(&[
            ("url", "valueUri", &full),
            ("system", "valueUri", &source),
            ("code", "valueCode", "s6"),
        ]),
    )
    .await;
    assert!(matches(&body).is_empty(), "{body}");
    reason(
        &body,
        "TRANSLATE_CONCEPTMAP_SOURCE_SCOPE",
        "not-in-vs",
        &["s6", &full, &names.vs("source")],
    );
    assert_names(&strings(&body, "message").join(" "), &["s6"]);

    // The map has no group between the two code systems.
    let body = answer(
        router,
        &parameters(&[
            ("url", "valueUri", &names.map("old")),
            ("system", "valueUri", &source),
            ("code", "valueCode", "s1"),
            ("targetSystem", "valueUri", &target),
        ]),
    )
    .await;
    assert!(matches(&body).is_empty(), "{body}");
    reason(
        &body,
        "TRANSLATE_CONCEPTMAP_NO_GROUP",
        "code-rule",
        &[&names.map("old"), &source, &target],
    );

    // The map's target for the code is outside the target scope asked for.
    let scope = names.vs("target-some");
    let body = answer(
        router,
        &parameters(&[
            ("url", "valueUri", &full),
            ("system", "valueUri", &source),
            ("code", "valueCode", "s2"),
            (
                if R5 { "targetScope" } else { "target" },
                "valueUri",
                &scope,
            ),
        ]),
    )
    .await;
    assert!(matches(&body).is_empty(), "{body}");
    reason(
        &body,
        "TRANSLATE_CONCEPTMAP_TARGET_SCOPE",
        "not-in-vs",
        &["t2", &scope],
    );

    // The group applies and has no mapping for the code.
    let body = answer(
        router,
        &parameters(&[
            ("url", "valueUri", &names.map("defer")),
            ("system", "valueUri", &source),
            ("code", "valueCode", "s7"),
            ("targetSystem", "valueUri", &names.elsewhere()),
        ]),
    )
    .await;
    reason(&body, "TRANSLATE_CONCEPTMAP_NO_GROUP", "code-rule", &[]);
    let body = answer(
        router,
        &parameters(&[
            ("url", "valueUri", &full),
            ("system", "valueUri", &source),
            ("code", "valueCode", "s4"),
        ]),
    )
    .await;
    reason(
        &body,
        "TRANSLATE_CONCEPTMAP_NO_MAPPING",
        "code-rule",
        &["s4", &full],
    );

    // The instance route names the map the same way.
    let (status, listing) = call(router, "GET", &format!("/ConceptMap?url={full}"), None).await;
    assert_eq!(status, StatusCode::OK, "{listing}");
    let id = listing["entry"][0]["resource"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("the map's id: {listing}"))
        .to_owned();
    let (status, by_id) = call(
        router,
        "POST",
        &format!("/ConceptMap/{id}/$translate"),
        Some(&parameters(&[
            ("system", "valueUri", &source),
            ("code", "valueCode", "s4"),
        ])),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{by_id}");
    assert_eq!(by_id, body);
}

/// `unmapped`: `fixed` answers for a code the group has no element for,
/// `other-map` asks the map it names. The match belongs to the map the
/// translation entered, and `used-conceptmap` names the others. Without a
/// named map, a map with an element for the code answers alone.
pub async fn unmapped_codes_and_delegation(router: &Router, ns: &str) {
    let names = Names::new(ns);
    import(router, &resources(&names)).await;
    let (source, target) = (names.source(), names.target());
    let full = format!("{}|1.0", names.map("full"));
    let defer = format!("{}|2.0", names.map("defer"));
    let last = format!("{}|3.0", names.map("last"));
    let unnamed = |code: &str| {
        parameters(&[
            ("system", "valueUri", &source),
            ("code", "valueCode", code),
            ("targetSystem", "valueUri", &target),
        ])
    };
    let t4 = expected(
        Some(json!({"system": target, "code": "t4", "display": "Target four"})),
        Some(("related-to", "relatedto")),
        &full,
        coding(&source, "s5"),
        json!({}),
    );
    let gone = expected(
        Some(json!({"system": target, "code": "gone", "display": "Gone"})),
        Some(("related-to", "relatedto")),
        &defer,
        coding(&source, "s5"),
        json!({}),
    );

    // No map has an element for s5: `defer` asks `last`, `full` answers
    // with its fixed code, and `last` is not asked a second time. The maps
    // answer in the order of their URLs.
    let body = answer(router, &unnamed("s5")).await;
    assert!(result(&body), "{body}");
    assert_eq!(matches(&body), [gone.clone(), t4.clone()], "{body}");
    assert_eq!(
        strings(&body, "used-conceptmap"),
        std::slice::from_ref(&last),
        "{body}"
    );
    let errors = strings(&body, "error");
    assert_eq!(errors.len(), 1, "{body}");
    assert_names(&errors[0], &["gone", &target]);

    // Each of the maps, named.
    let named = |map: &str| {
        parameters(&[
            ("url", "valueUri", &names.map(map)),
            ("system", "valueUri", &source),
            ("code", "valueCode", "s5"),
            ("targetSystem", "valueUri", &target),
        ])
    };
    let body = answer(router, &named("full")).await;
    assert_eq!(matches(&body), std::slice::from_ref(&t4), "{body}");
    assert!(strings(&body, "used-conceptmap").is_empty(), "{body}");
    assert!(strings(&body, "error").is_empty(), "{body}");
    let body = answer(router, &named("defer")).await;
    assert_eq!(matches(&body), [gone], "{body}");
    assert_eq!(
        strings(&body, "used-conceptmap"),
        std::slice::from_ref(&last),
        "{body}"
    );

    // `url` may carry the version.
    let body = answer(
        router,
        &parameters(&[
            ("url", "valueUri", &full),
            ("system", "valueUri", &source),
            ("code", "valueCode", "s5"),
        ]),
    )
    .await;
    assert_eq!(matches(&body), std::slice::from_ref(&t4), "{body}");

    // A map with an element for the code answers before any `unmapped`.
    let body = answer(router, &unnamed("s7")).await;
    assert!(result(&body), "{body}");
    assert_eq!(
        matches(&body),
        [expected(
            Some(coding(&target, "t3")),
            Some(("equivalent", "equivalent")),
            &defer,
            coding(&source, "s7"),
            json!({}),
        )],
        "{body}"
    );
    assert!(strings(&body, "used-conceptmap").is_empty(), "{body}");

    // s6 is outside the scope of all three maps: nothing answers, not even
    // an `unmapped`, and the message names the code.
    let body = answer(router, &unnamed("s6")).await;
    assert!(!result(&body), "{body}");
    assert!(matches(&body).is_empty(), "{body}");
    assert_names(&strings(&body, "message").join(" "), &["s6"]);

    // A target scope keeps only the targets in it: t4 is, `gone` is not, and
    // the map that was only passed through is no longer reported.
    let scoped = parameters(&[
        ("system", "valueUri", &source),
        ("code", "valueCode", "s5"),
        (
            if R5 { "targetScope" } else { "target" },
            "valueUri",
            &names.vs("target-some"),
        ),
    ]);
    let body = answer(router, &scoped).await;
    assert!(result(&body), "{body}");
    assert_eq!(matches(&body), [t4], "{body}");
    assert!(strings(&body, "used-conceptmap").is_empty(), "{body}");
    assert!(strings(&body, "error").is_empty(), "{body}");
    assert!(strings(&body, "message").is_empty(), "{body}");

    // No map goes from the target system: the message says from which code
    // system, at which version, to what.
    let body = answer(
        router,
        &parameters(&[
            ("system", "valueUri", &names.old()),
            ("code", "valueCode", "o1"),
            ("targetSystem", "valueUri", &source),
        ]),
    )
    .await;
    assert!(!result(&body), "{body}");
    assert_names(
        &strings(&body, "message").join(" "),
        &[&format!("{}|1.0.0", names.old()), &source],
    );
}

/// Asking what maps to a concept. R5 names the target concept
/// (`targetCode` + `targetSystem`, `targetCoding`); R4 has `reverse`, which
/// an R5 server refuses. Either way the match is the mapping as the map has
/// it: `concept` is its target side and `sourceConcept` its source side.
pub async fn reverse_translation(router: &Router, ns: &str) {
    let names = Names::new(ns);
    import(router, &resources(&names)).await;
    let (source, target) = (names.source(), names.target());
    let full = format!("{}|1.0", names.map("full"));
    let from_s1 = expected(
        Some(coding(&target, "t1")),
        Some(("equivalent", "equivalent")),
        &full,
        coding(&source, "s1"),
        json!({}),
    );

    for request in [
        parameters(&[
            ("sourceSystem", "valueUri", &source),
            ("targetCode", "valueCode", "t1"),
            ("targetSystem", "valueUri", &target),
        ]),
        // The R4 tooling spelling of the same.
        parameters(&[
            ("system", "valueUri", &source),
            ("targetcode", "valueCode", "t1"),
            ("targetsystem", "valueUri", &target),
        ]),
        json!({"resourceType": "Parameters", "parameter": [
            {"name": "sourceSystem", "valueUri": source},
            {"name": "targetCoding", "valueCoding": {"system": target, "code": "t1"}}
        ]}),
        json!({"resourceType": "Parameters", "parameter": [
            {"name": "sourceSystem", "valueUri": source},
            {"name": "targetCodeableConcept", "valueCodeableConcept": {"coding": [
                {"system": names.elsewhere(), "code": "e9"},
                {"system": target, "code": "t1"}
            ]}}
        ]}),
    ] {
        let body = answer(router, &request).await;
        assert!(result(&body), "{request}: {body}");
        assert_eq!(
            matches(&body),
            std::slice::from_ref(&from_s1),
            "{request}: {body}"
        );
    }

    // t3 is the target of s3 in `full`, of s7 in `defer` and of s8 in
    // `last`: the maps come in the order of their URLs.
    let body = answer(
        router,
        &parameters(&[
            ("sourceSystem", "valueUri", &source),
            ("targetCode", "valueCode", "t3"),
            ("targetSystem", "valueUri", &target),
        ]),
    )
    .await;
    let sources: Vec<String> = matches(&body)
        .iter()
        .map(|found| {
            format!(
                "{} {}",
                found["sourceConcept"]["code"].as_str().unwrap(),
                found["originMap"].as_str().unwrap()
            )
        })
        .collect();
    assert_eq!(
        sources,
        [
            format!("s7 {}|2.0", names.map("defer")),
            format!("s3 {full}"),
            format!("s8 {}|3.0", names.map("last")),
        ],
        "{body}"
    );

    let with_reverse = parameters(&[
        ("system", "valueUri", &target),
        ("code", "valueCode", "t1"),
        ("reverse", "valueBoolean", "true"),
        ("targetsystem", "valueUri", &source),
    ]);
    let mut with_reverse = with_reverse;
    with_reverse["parameter"][2] = json!({"name": "reverse", "valueBoolean": true});
    let (status, body) = translate(router, &with_reverse).await;
    if R5 {
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["resourceType"], "OperationOutcome", "{body}");
        assert_eq!(body["issue"][0]["code"], "not-supported", "{body}");
        assert_eq!(
            body["issue"][0]["details"]["coding"][0]["code"], "not-supported",
            "{body}"
        );
        assert_eq!(
            body["issue"][0]["details"]["text"],
            "The 'reverse' parameter is not defined in R5: name the target concept with \
             targetCode, targetCoding or targetCodeableConcept instead",
            "{body}"
        );
    } else {
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(result(&body), "{body}");
        assert_eq!(matches(&body), [from_s1], "{body}");

        // `reverse` turns the request round, so a source concept named with
        // it finds no map into the source system.
        let mut wrong_way = parameters(&[
            ("system", "valueUri", &source),
            ("code", "valueCode", "s1"),
            ("targetsystem", "valueUri", &names.old()),
        ]);
        wrong_way["parameter"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name": "reverse", "valueBoolean": true}));
        let body = answer(router, &wrong_way).await;
        assert!(!result(&body), "{body}");
        assert!(matches(&body).is_empty(), "{body}");
        assert_names(
            &strings(&body, "message").join(" "),
            &[&source, &names.old()],
        );
    }
}

/// Every coding of a CodeableConcept is translated: `result` is true when
/// any of them was, and the matches of all of them are returned.
pub async fn every_coding_of_a_codeable_concept_is_translated(router: &Router, ns: &str) {
    let names = Names::new(ns);
    import(router, &resources(&names)).await;
    let (source, target) = (names.source(), names.target());
    let full = format!("{}|1.0", names.map("full"));
    let ask = |codings: Value| {
        json!({"resourceType": "Parameters", "parameter": [
            {"name": if R5 { "sourceCodeableConcept" } else { "codeableConcept" },
             "valueCodeableConcept": {"coding": codings, "text": "as the record has it"}},
            {"name": if R5 { "targetSystem" } else { "targetsystem" }, "valueUri": target}
        ]})
    };
    let to_t1 = expected(
        Some(coding(&target, "t1")),
        Some(("equivalent", "equivalent")),
        &full,
        coding(&source, "s1"),
        json!({}),
    );
    let to_t3 = expected(
        Some(coding(&target, "t3")),
        Some(("source-is-narrower-than-target", "wider")),
        &full,
        coding(&source, "s3"),
        json!({"targetComment": "about t3"}),
    );

    // The first coding has no map, the second translates.
    let body = answer(
        router,
        &ask(json!([
            {"system": names.elsewhere(), "code": "e1"},
            {"system": source, "code": "s1"}
        ])),
    )
    .await;
    assert!(result(&body), "{body}");
    assert_eq!(matches(&body), std::slice::from_ref(&to_t1), "{body}");
    assert!(all(&body, "message").is_empty(), "{body}");
    assert!(all(&body, "issues").is_empty(), "{body}");

    // Both translate.
    let body = answer(
        router,
        &ask(json!([
            {"system": source, "code": "s1"},
            {"system": source, "code": "s3"}
        ])),
    )
    .await;
    assert!(result(&body), "{body}");
    assert_eq!(matches(&body), [to_t1, to_t3], "{body}");

    // Neither translates: s4 has no mapping (the match says so), s6 is
    // outside the scope of every map.
    let body = answer(
        router,
        &ask(json!([
            {"system": source, "code": "s4"},
            {"system": source, "code": "s6"}
        ])),
    )
    .await;
    assert!(!result(&body), "{body}");
    assert_eq!(
        matches(&body),
        [expected(
            None,
            None,
            &full,
            coding(&source, "s4"),
            json!({"sourceComment": "s4 is not mapped"}),
        )],
        "{body}"
    );
    assert_names(&strings(&body, "message").join(" "), &["s6"]);

    // A CodeableConcept with nothing to translate is the request's fault.
    let (status, body) = translate(router, &ask(json!([{"display": "no code"}]))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

/// How many maps of [`limit_resources`] have a scope that is no stored
/// value set.
pub const UNSTORED_SCOPES: usize = 12;

/// Resources for [`the_limits_are_those_of_the_request`]: `lim-many` maps
/// each of c0..c19 to three codes; `lim-s0`..`lim-s11` map `common` and each
/// has a scope of its own that is not a stored value set; `lim-in` and
/// `lim-out` map `common` too and have stored scopes, with and without it.
pub fn limit_resources(names: &Names) -> Vec<Value> {
    let (source, target) = (names.vs("lim-src-cs"), names.vs("lim-tgt-cs"));
    let mut source_codes: Vec<String> = (0..20).map(|i| format!("c{i}")).collect();
    source_codes.push("common".into());
    let target_codes: Vec<String> = (0..80).map(|i| format!("k{i}")).collect();
    let refs = |codes: &[String]| -> Vec<Value> {
        codes
            .iter()
            .map(|code| json!({"code": code, "display": format!("Display of {code}")}))
            .collect()
    };
    let system = |url: &str, codes: &[String]| {
        json!({"resourceType": "CodeSystem", "url": url, "version": "1.0.0", "status": "active",
               "content": "complete", "caseSensitive": true, "concept": refs(codes)})
    };
    let map = |name: &str, scope: Option<String>, code: &str, to: &str| {
        let mut map = json!({
            "resourceType": "ConceptMap", "url": names.map(name), "version": "1.0",
            "status": "active",
            "group": [{"source": source, "target": target, "element": [
                {"code": code, "target": [{"code": to, "relationship": "equivalent"}]}
            ]}]
        });
        if let Some(scope) = scope {
            map["sourceScopeUri"] = json!(scope);
        }
        map
    };
    let many: Vec<Value> = (0..20)
        .map(|i| {
            let target: Vec<Value> = (0..3)
                .map(|j| json!({"code": format!("k{}", 3 * i + j), "relationship": "equivalent"}))
                .collect();
            json!({"code": format!("c{i}"), "target": target})
        })
        .collect();
    let mut all = vec![
        system(&source, &source_codes),
        system(&target, &target_codes),
        value_set(&names.vs("lim-in"), &source, &["common", "c0"]),
        value_set(&names.vs("lim-out"), &source, &["c0"]),
        json!({
            "resourceType": "ConceptMap", "url": names.map("lim-many"), "version": "1.0",
            "status": "active",
            "group": [{"source": source, "target": target, "element": many}]
        }),
        map("lim-in", Some(names.vs("lim-in")), "common", "k70"),
        map("lim-out", Some(names.vs("lim-out")), "common", "k71"),
    ];
    for i in 0..UNSTORED_SCOPES {
        all.push(map(
            &format!("lim-s{i:02}"),
            Some(names.vs(&format!("lim-absent-{i}"))),
            "common",
            &format!("k{}", 60 + i % 10),
        ));
    }
    all
}

/// The request of [`the_limits_are_those_of_the_request`] with a target
/// scope that is no stored value set: `(system, codes, map, scope)`.
pub fn limit_names(names: &Names) -> (String, String, String) {
    (
        names.vs("lim-src-cs"),
        names.map("lim-many"),
        names.vs("lim-nowhere"),
    )
}

/// The limits of the engine are the request's, and a value set the server
/// cannot evaluate is found out once: twenty codings with a target scope
/// that is not stored are all translated, each target with the note that it
/// was not checked; twenty times the same coding is one coding; and a code
/// that many maps with unknown scopes translate keeps all its matches.
pub async fn the_limits_are_those_of_the_request(router: &Router, ns: &str) {
    let names = Names::new(ns);
    import(router, &limit_resources(&names)).await;
    let (source, many, nowhere) = limit_names(&names);
    let concept = if R5 {
        "sourceCodeableConcept"
    } else {
        "codeableConcept"
    };
    let ask = |codings: Vec<Value>, scoped: bool| {
        let mut parameter = vec![
            json!({"name": "url", "valueUri": many}),
            json!({"name": concept, "valueCodeableConcept": {"coding": codings}}),
        ];
        if scoped {
            parameter.push(json!({"name": if R5 { "targetScope" } else { "target" },
                                  "valueUri": nowhere}));
        }
        json!({"resourceType": "Parameters", "parameter": parameter})
    };

    // Twenty codings, sixty targets, a target scope that is not stored.
    let twenty: Vec<Value> = (0..20)
        .map(|i| json!({"system": source, "code": format!("c{i}")}))
        .collect();
    let body = answer(router, &ask(twenty, true)).await;
    assert!(result(&body), "{body}");
    let found = all(&body, "match");
    assert_eq!(found.len(), 60, "{body}");
    for one in found {
        let note = one["part"]
            .as_array()
            .and_then(|parts| parts.iter().find(|part| part["name"] == "note"))
            .and_then(|part| part["valueString"].as_str())
            .unwrap_or_default();
        assert_names(note, &["could not be checked", &nowhere]);
    }

    // The same coding twenty times is the coding once.
    let once = answer(
        router,
        &ask(vec![json!({"system": source, "code": "c3"})], false),
    )
    .await;
    let repeated: Vec<Value> = (0..20)
        .map(|_| json!({"system": source, "code": "c3"}))
        .collect();
    assert_eq!(answer(router, &ask(repeated, false)).await, once);
    assert_eq!(all(&once, "match").len(), 3, "{once}");

    // No map named: every map whose scope is not a stored value set
    // applies, whatever their number, and so does the one whose stored
    // scope has the code.
    let body = answer(
        router,
        &parameters(&[
            (
                if R5 { "sourceSystem" } else { "system" },
                "valueUri",
                &source,
            ),
            (
                if R5 { "sourceCode" } else { "code" },
                "valueCode",
                "common",
            ),
        ]),
    )
    .await;
    assert!(result(&body), "{body}");
    let origins: Vec<String> = all(&body, "match")
        .iter()
        .filter_map(|one| {
            one["part"]
                .as_array()?
                .iter()
                .find(|part| part["name"] == "originMap")?["valueCanonical"]
                .as_str()
                .map(str::to_owned)
        })
        .collect();
    let mut wanted = vec![format!("{}|1.0", names.map("lim-in"))];
    wanted.extend(
        (0..UNSTORED_SCOPES).map(|i| format!("{}|1.0", names.map(&format!("lim-s{i:02}")))),
    );
    assert_eq!(origins, wanted, "{body}");
    assert!(all(&body, "message").is_empty(), "{body}");
}

/// A map can name a value set where it would name a code: a target value
/// set gives one match per code in it, so does an `unmapped` value set, and
/// in reverse an element value set maps from every code in it.
pub async fn value_sets_in_place_of_codes(router: &Router, ns: &str) {
    let names = Names::new(ns);
    import(router, &resources(&names)).await;
    // `sets` goes from the target system back to the source system.
    let (from, to) = (names.target(), names.source());
    let sets = format!("{}|1.0", names.map("sets"));
    let ask = |code: &str| {
        parameters(&[
            ("url", "valueUri", &names.map("sets")),
            ("system", "valueUri", &from),
            ("code", "valueCode", code),
        ])
    };
    let to_code = |from_code: &str, code: &str, relationship: (&str, &str)| {
        expected(
            Some(coding(&to, code)),
            Some(relationship),
            &sets,
            coding(&from, from_code),
            json!({}),
        )
    };

    let body = answer(router, &ask("t1")).await;
    assert!(result(&body), "{body}");
    assert_eq!(
        matches(&body),
        [
            to_code("t1", "s1", ("equivalent", "equivalent")),
            to_code("t1", "s2", ("equivalent", "equivalent")),
        ],
        "{body}"
    );

    // t4 has no element: `unmapped` names a value set.
    let body = answer(router, &ask("t4")).await;
    assert!(result(&body), "{body}");
    assert_eq!(
        matches(&body),
        [
            to_code("t4", "s4", ("related-to", "relatedto")),
            to_code("t4", "s5", ("related-to", "relatedto")),
        ],
        "{body}"
    );

    // In reverse, what maps to s3: every code of the element's value set.
    let body = answer(
        router,
        &parameters(&[
            ("url", "valueUri", &names.map("sets")),
            ("sourceSystem", "valueUri", &from),
            ("targetCode", "valueCode", "s3"),
            ("targetSystem", "valueUri", &to),
        ]),
    )
    .await;
    assert!(result(&body), "{body}");
    assert_eq!(
        matches(&body),
        [
            to_code("t2", "s3", ("equivalent", "equivalent")),
            to_code("t3", "s3", ("equivalent", "equivalent")),
        ],
        "{body}"
    );
}

/// A map written in R4: its `equivalence` codes are said in the vocabulary
/// of the version served, `unmatched` is a `noMap`, `dependsOn` and
/// `product` are returned, and a target in a code system this server does
/// not hold carries a `note`.
pub async fn a_map_written_in_r4(router: &Router, ns: &str) {
    let names = Names::new(ns);
    import(router, &resources(&names)).await;
    let (old, target) = (names.old(), names.target());
    let map = format!("{}|1.0", names.map("old"));
    let ask = |code: &str| parameters(&[("system", "valueUri", &old), ("code", "valueCode", code)]);

    let body = answer(router, &ask("o1")).await;
    assert!(result(&body), "{body}");
    assert_eq!(
        matches(&body),
        [expected(
            Some(coding(&target, "t1")),
            Some(("source-is-narrower-than-target", "wider")),
            &map,
            coding(&old, "o1"),
            json!({}),
        )],
        "{body}"
    );

    let body = answer(router, &ask("o2")).await;
    assert!(!result(&body), "{body}");
    assert_eq!(
        matches(&body),
        [expected(None, None, &map, coding(&old, "o2"), json!({}))],
        "{body}"
    );

    let body = answer(router, &ask("o3")).await;
    assert!(result(&body), "{body}");
    let (attribute, value) = if R5 {
        ("attribute", "value")
    } else {
        ("element", "concept")
    };
    assert_eq!(
        matches(&body),
        [expected(
            Some(coding(&target, "t2")),
            Some(("equivalent", "equivalent")),
            &map,
            coding(&old, "o3"),
            json!({
                "dependsOn": [{
                    attribute: "http://example.org/attribute/site",
                    value: {"system": "http://example.org/sites", "code": "left"}
                }],
                "product": [{
                    attribute: "http://example.org/attribute/units",
                    value: if R5 { json!("mg") } else { json!({"code": "mg"}) }
                }]
            }),
        )],
        "{body}"
    );

    // `unmapped` in R4's `provided` mode (R5 `use-source-code`): the code
    // itself, in the target system, and no relationship is stated.
    let body = answer(router, &ask("t3")).await;
    assert!(result(&body), "{body}");
    assert_eq!(
        matches(&body),
        [expected(
            Some(coding(&target, "t3")),
            None,
            &map,
            coding(&old, "t3"),
            json!({})
        )],
        "{body}"
    );

    // `unmapped` belongs to its group, so the group into the other code
    // system is asked for alone.
    let body = answer(
        router,
        &parameters(&[
            ("system", "valueUri", &old),
            ("code", "valueCode", "o4"),
            ("targetSystem", "valueUri", &names.elsewhere()),
        ]),
    )
    .await;
    assert!(result(&body), "{body}");
    let found = matches(&body);
    assert_eq!(found.len(), 1, "{body}");
    assert_eq!(
        found[0]["concept"],
        coding(&names.elsewhere(), "e1"),
        "{body}"
    );
    assert_names(
        found[0]["note"].as_str().expect("a note"),
        &[&names.elsewhere(), "e1"],
    );
    assert!(strings(&body, "error").is_empty(), "{body}");
}

/// The batch endpoint answers a `$translate` entry with the same resource.
pub async fn a_batch_entry_gets_the_same_answer(router: &Router, ns: &str) {
    let names = Names::new(ns);
    import(router, &resources(&names)).await;
    let request = parameters(&[
        ("url", "valueUri", &names.map("full")),
        ("system", "valueUri", &names.source()),
        ("code", "valueCode", "s4"),
    ]);
    let alone = answer(router, &request).await;
    let batch = json!({"resourceType": "Bundle", "type": "batch", "entry": [
        {"resource": request, "request": {"method": "POST", "url": "ConceptMap/$translate"}}
    ]});
    let (status, body) = call(router, "POST", "/", Some(&batch)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["entry"][0]["resource"], alone, "{body}");
}

/// What a scenario's maps answer, for comparing a database before and after
/// it is opened again: one request per feature the stored map data carries.
pub async fn answers(router: &Router, names: &Names) -> Vec<Value> {
    let (source, target) = (names.source(), names.target());
    let mut answers = Vec::new();
    for code in ["s1", "s2", "s3", "s2b", "s4", "s5", "s6", "s7"] {
        answers.push(
            answer(
                router,
                &parameters(&[
                    ("system", "valueUri", &source),
                    ("code", "valueCode", code),
                    ("targetSystem", "valueUri", &target),
                ]),
            )
            .await,
        );
    }
    for code in ["t1", "t4"] {
        answers.push(
            answer(
                router,
                &parameters(&[
                    ("url", "valueUri", &names.map("sets")),
                    ("system", "valueUri", &target),
                    ("code", "valueCode", code),
                ]),
            )
            .await,
        );
    }
    for code in ["o1", "o2", "o3"] {
        answers.push(
            answer(
                router,
                &parameters(&[
                    ("system", "valueUri", &names.old()),
                    ("code", "valueCode", code),
                ]),
            )
            .await,
        );
    }
    answers.push(
        answer(
            router,
            &parameters(&[
                ("sourceSystem", "valueUri", &source),
                ("targetCode", "valueCode", "t3"),
                ("targetSystem", "valueUri", &target),
            ]),
        )
        .await,
    );
    for (version, code) in [("1", "a1"), ("2", "a1"), ("1", "a2"), ("2", "a2")] {
        answers.push(
            answer(
                router,
                &parameters(&[
                    ("url", "valueUri", &names.map("versions")),
                    ("system", "valueUri", &names.versioned()),
                    ("version", "valueString", version),
                    ("code", "valueCode", code),
                ]),
            )
            .await,
        );
    }
    answers
}

/// The codes of the target concepts of the matches, in order.
fn target_codes(body: &Value) -> Vec<String> {
    all(body, "match")
        .iter()
        .filter_map(|one| {
            one["part"]
                .as_array()?
                .iter()
                .find(|part| part["name"] == "concept")?["valueCoding"]["code"]
                .as_str()
                .map(str::to_owned)
        })
        .collect()
}

/// Groups of one map that differ in the version of a code system are groups
/// of their own (#4262): each has its elements and its `unmapped`, and the
/// version the request names decides which one answers. A Coding says the
/// version in `version`; its `display` is not one.
pub async fn groups_per_version_and_the_version_of_a_coding(router: &Router, ns: &str) {
    let names = Names::new(ns);
    import(router, &resources(&names)).await;
    let (system, target, map) = (
        names.versioned(),
        names.versioned_target(),
        names.map("versions"),
    );
    let with_code = |version: Option<&str>, code: &str| {
        let mut entries = vec![
            ("url", "valueUri", map.as_str()),
            ("system", "valueUri", system.as_str()),
            ("code", "valueCode", code),
        ];
        if let Some(version) = version {
            entries.push(("version", "valueString", version));
        }
        parameters(&entries)
    };
    let with_coding = |name: &str, coding: Value| {
        json!({"resourceType": "Parameters", "parameter": [
            {"name": "url", "valueUri": map},
            {"name": name, "valueCoding": coding}
        ]})
    };

    // Each version has its group: its element, and its `unmapped` or none.
    let body = answer(router, &with_code(Some("1"), "a1")).await;
    assert_eq!(target_codes(&body), ["v-old"], "{body}");
    let body = answer(router, &with_code(Some("2"), "a1")).await;
    assert_eq!(target_codes(&body), ["v-new"], "{body}");
    let body = answer(router, &with_code(Some("2"), "a2")).await;
    assert_eq!(target_codes(&body), ["v-other"], "{body}");
    let body = answer(router, &with_code(Some("1"), "a2")).await;
    assert!(!result(&body), "{body}");
    assert!(target_codes(&body).is_empty(), "{body}");

    // A Coding names its version in `version`, in both spellings of the
    // parameter, and its display changes nothing.
    for name in ["coding", "sourceCoding"] {
        for (version, code) in [("1", "a1"), ("2", "a1"), ("2", "a2"), ("1", "a2")] {
            let wanted = answer(router, &with_code(Some(version), code)).await;
            for coding in [
                json!({"system": system, "version": version, "code": code}),
                json!({"system": system, "version": version, "code": code, "display": "A one"}),
            ] {
                let request = with_coding(name, coding);
                assert_eq!(answer(router, &request).await, wanted, "{request}");
            }
        }
        let wanted = answer(router, &with_code(None, "a1")).await;
        assert!(result(&wanted), "{wanted}");
        let request = with_coding(
            name,
            json!({"system": system, "code": "a1", "display": "A one"}),
        );
        assert_eq!(answer(router, &request).await, wanted, "{request}");
    }

    // The same for the concept a reverse translation names.
    let reverse = |version: Option<&str>| {
        let mut entries = vec![
            ("url", "valueUri", map.as_str()),
            ("targetCode", "valueCode", "v-new"),
            ("targetSystem", "valueUri", target.as_str()),
        ];
        if let Some(version) = version {
            entries.push(("version", "valueString", version));
        }
        parameters(&entries)
    };
    let wanted = answer(router, &reverse(None)).await;
    assert!(result(&wanted), "{wanted}");
    let request = with_coding(
        "targetCoding",
        json!({"system": target, "code": "v-new", "display": "V new"}),
    );
    assert_eq!(answer(router, &request).await, wanted, "{request}");
    let wanted = answer(router, &reverse(Some("1.0.0"))).await;
    let request = with_coding(
        "targetCoding",
        json!({"system": target, "version": "1.0.0", "code": "v-new", "display": "V new"}),
    );
    assert_eq!(answer(router, &request).await, wanted, "{request}");
}

/// A map scope is skipped without a lookup only when the lookup could not
/// succeed, so the answer does not depend on what the request looked up
/// before. Six maps from the system A have scopes that are no value set at
/// all; six maps from B have one too, and a seventh is scoped to the value
/// set of all codes of B, which is the `valueSet` of the code system and no
/// stored ValueSet. `ghost` is not a code of B, so that map does not apply
/// to it, in whichever order the codings come.
pub async fn a_scope_is_skipped_only_when_it_cannot_be_evaluated(router: &Router, ns: &str) {
    let names = Names::new(ns);
    let (a, b, target) = (names.vs("ord-a"), names.vs("ord-b"), names.vs("ord-t"));
    let all_of_b = names.vs("ord-all-of-b");
    let map = |name: &str, from: &str, scope: &str, group: Value| {
        let mut group = group;
        group["source"] = json!(from);
        group["target"] = json!(target);
        json!({"resourceType": "ConceptMap", "url": names.map(name), "version": "1.0",
               "status": "active", "sourceScopeUri": scope, "group": [group]})
    };
    let mut all_resources = vec![
        code_system(&a, &["a1"]),
        code_system(&target, &["ta", "tb", "tghost"]),
        json!({"resourceType": "CodeSystem", "url": b, "version": "1.0.0", "status": "active",
               "content": "complete", "caseSensitive": true, "valueSet": all_of_b,
               "concept": [{"code": "b1"}]}),
        map(
            "ord-b-all",
            &b,
            &all_of_b,
            json!({"element": [{"code": "b1", "target": [{"code": "tb", "relationship": "equivalent"}]}],
                   "unmapped": {"mode": "fixed", "code": "tghost", "relationship": "related-to"}}),
        ),
    ];
    for i in 0..6 {
        for (letter, from, code) in [("a", &a, "a1"), ("b", &b, "b1")] {
            all_resources.push(map(
                &format!("ord-{letter}{i}"),
                from,
                &names.vs(&format!("ord-absent-{letter}{i}")),
                json!({"element": [{"code": code,
                                    "target": [{"code": "ta", "relationship": "equivalent"}]}]}),
            ));
        }
    }
    import(router, &all_resources).await;

    let concept = if R5 {
        "sourceCodeableConcept"
    } else {
        "codeableConcept"
    };
    let ask = |codings: Value| {
        json!({"resourceType": "Parameters", "parameter": [
            {"name": concept, "valueCodeableConcept": {"coding": codings}}
        ]})
    };
    let a1 = json!({"system": a, "code": "a1"});
    let ghost = json!({"system": b, "code": "ghost"});

    let first = answer(router, &ask(json!([a1, ghost]))).await;
    let alone = answer(router, &ask(json!([ghost]))).await;
    let second = answer(router, &ask(json!([ghost, a1]))).await;
    // Once more, now that a backend with a response cache has the answer
    // for `ghost` alone.
    let again = answer(router, &ask(json!([a1, ghost]))).await;

    assert!(!result(&alone), "{alone}");
    assert!(target_codes(&alone).is_empty(), "{alone}");
    for body in [&first, &second, &again] {
        assert!(result(body), "{body}");
        assert_eq!(target_codes(body), vec!["ta"; 6], "{body}");
    }
    assert_eq!(first, again);
    assert_eq!(matches(&first), matches(&second));

    // b1 is a code of B: the map scoped to all of B applies, with the six
    // whose scope limits nothing.
    let body = answer(router, &ask(json!([{"system": b, "code": "b1"}]))).await;
    let mut codes = target_codes(&body);
    codes.sort();
    assert_eq!(codes, ["ta", "ta", "ta", "ta", "ta", "ta", "tb"], "{body}");
}
