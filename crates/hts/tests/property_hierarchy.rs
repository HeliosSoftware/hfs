//! One hierarchy for every operation, on both stores (#4131).
//!
//! A code system states which concept is above which in three ways: by
//! nesting concepts, by a property that is its parent property and by a
//! property that is its child property. The three are one hierarchy, a
//! concept may have several parents, and `$subsumes`, the hierarchy filters
//! of a value set, `$validate-code`, `$lookup`, the implicit `isa` value
//! sets and `$closure` all read it.
//!
//! Run with:
//!   `cargo test -p helios-hts --features sqlite,postgres --test property_hierarchy`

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
    async fn post_status(&self, path: &str, body: Value) -> (StatusCode, Value) {
        let body = body.to_string();
        match self {
            #[cfg(feature = "sqlite")]
            Self::Sqlite(app) => app.post_fhir(path, body).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(app) => app.post_fhir(path, body).await,
        }
    }

    async fn get_status(&self, path: &str) -> (StatusCode, Value) {
        match self {
            #[cfg(feature = "sqlite")]
            Self::Sqlite(app) => app.get_fhir(path).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(app) => app.get_fhir(path).await,
        }
    }

    async fn put_status(&self, path: &str, body: Value) -> (StatusCode, Value) {
        let body = body.to_string();
        match self {
            #[cfg(feature = "sqlite")]
            Self::Sqlite(app) => app.put_fhir(path, body).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(app) => app.put_fhir(path, body, None).await,
        }
    }

    async fn post(&self, path: &str, body: Value) -> Value {
        let (status, response) = self.post_status(path, body).await;
        assert_eq!(status, StatusCode::OK, "{path}: {response}");
        response
    }
}

const PARENT_URI: &str = "http://hl7.org/fhir/concept-properties#parent";
const CHILD_URI: &str = "http://hl7.org/fhir/concept-properties#child";

fn url(name: &str) -> String {
    format!("http://ph-4131.example/cs/{name}")
}

/// A flat list of concepts whose hierarchy is stated only by `subsumedBy`,
/// which the code system declares as its parent property, as the HL7 v3 code
/// systems do. `c` has two parents:
///
/// ```text
///        root            lone
///       /    \
///      a      b
///     / \    /
///    a1   c
///         |
///         d
/// ```
const DAG: &str = "dag";
/// The same shape stated only by `child` properties, on the parents.
const CHILD: &str = "child";
/// The same shape again, each edge stated another way: `a` and `b` nested in
/// `root`, `a1` by a parent property, `c` by a parent property (below `a`)
/// and by a child property of `b`, `d` by a child property declared under a
/// code of its own.
const MIXED: &str = "mixed";
/// `x` and `y` name each other as parent; `z` is below `y`, `out` apart.
const CYCLE: &str = "cycle";
/// No hierarchy at all.
const FLAT: &str = "flat";
/// Nested, and the nesting means part-of.
const PART_OF: &str = "part-of";
/// Nested, and nothing says what the nesting means.
const NO_MEANING: &str = "no-meaning";
/// Not case sensitive; the parent properties are written in another case
/// than the codes they name.
const FOLDED: &str = "folded";
/// Properties that look like hierarchy and are not: one declared with a uri
/// of its own, one with a value that is not a code.
const NOT_HIERARCHY: &str = "not-hierarchy";

/// [`DAG`] among enough concepts without hierarchy to make it a large code
/// system, which is filtered by other statements than a small one.
const PADDED: &str = "padded";
const PADDING: usize = 2_100;
/// A large code system without any hierarchy.
const PADDED_FLAT: &str = "padded-flat";
/// [`DAG`] stored without a version, as the code systems of a test suite
/// often are.
const UNVERSIONED: &str = "unversioned";

const DAG_CODES: [&str; 7] = ["a", "a1", "b", "c", "d", "lone", "root"];

fn concept(code: &str, properties: &[(&str, &str)]) -> Value {
    let property: Vec<Value> = properties
        .iter()
        .map(|(name, value)| json!({"code": name, "valueCode": value}))
        .collect();
    let mut concept = json!({"code": code, "display": format!("Concept {code}")});
    if !property.is_empty() {
        concept["property"] = Value::Array(property);
    }
    concept
}

fn code_system(name: &str, extra: Value, concepts: Value) -> Value {
    let mut cs = json!({
        "resourceType": "CodeSystem", "url": url(name), "version": "1.0.0",
        "status": "active", "content": "complete", "caseSensitive": true,
        "hierarchyMeaning": "is-a", "concept": concepts
    });
    for (key, value) in extra.as_object().into_iter().flatten() {
        if value.is_null() {
            cs.as_object_mut().unwrap().remove(key);
        } else {
            cs[key] = value.clone();
        }
    }
    json!({"resource": cs})
}

fn dag_concepts() -> Vec<Value> {
    vec![
        // Children before their parents: the order must not matter.
        concept("d", &[("subsumedBy", "c")]),
        concept("c", &[("subsumedBy", "a"), ("subsumedBy", "b")]),
        concept("a1", &[("subsumedBy", "a")]),
        concept("a", &[("subsumedBy", "root")]),
        concept("b", &[("subsumedBy", "root")]),
        concept("root", &[]),
        concept("lone", &[]),
    ]
}

fn padding() -> impl Iterator<Item = Value> {
    (0..PADDING).map(|n| json!({"code": format!("pad{n:04}"), "display": format!("Padding {n}")}))
}

fn stored_url(name: &str, op: &str, value: &str) -> String {
    format!("http://ph-4131.example/vs/stored-{name}-{op}-{value}")
}

/// The filters the stored value sets are made of.
const STORED_FILTERS: [(&str, &str); 6] = [
    ("is-a", "a"),
    ("descendent-of", "a"),
    ("is-not-a", "a"),
    ("child-of", "a"),
    ("generalizes", "c"),
    ("descendent-leaf", "root"),
];

fn stored_value_sets(name: &str) -> Vec<Value> {
    STORED_FILTERS
        .iter()
        .map(|(op, value)| {
            let mut value_set = filtered(name, op, value);
            value_set["url"] = json!(stored_url(name, op, value));
            value_set["version"] = json!("1.0.0");
            json!({"resource": value_set})
        })
        .collect()
}

fn bundle() -> Value {
    let mut bundle = fixed_bundle();
    let entries = bundle["entry"].as_array_mut().unwrap();
    let parent_property = json!([{"code": "subsumedBy", "uri": PARENT_URI, "type": "code"}]);
    let mut padded = dag_concepts();
    padded.extend(padding());
    entries.push(code_system(
        PADDED,
        json!({"property": parent_property}),
        Value::Array(padded),
    ));
    entries.push(code_system(
        PADDED_FLAT,
        json!({}),
        Value::Array(padding().collect()),
    ));
    entries.push(code_system(
        UNVERSIONED,
        json!({"property": parent_property, "version": null}),
        Value::Array(dag_concepts()),
    ));
    entries.extend(stored_value_sets(DAG));
    entries.extend(stored_value_sets(UNVERSIONED));
    bundle
}

fn fixed_bundle() -> Value {
    json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": [
            code_system(DAG, json!({"property": [
                {"code": "subsumedBy", "uri": PARENT_URI, "type": "code"}
            ]}), Value::Array(dag_concepts())),
            code_system(CHILD, json!({"property": [
                {"code": "child", "uri": CHILD_URI, "type": "code"}
            ]}), json!([
                concept("root", &[("child", "a"), ("child", "b")]),
                concept("a", &[("child", "a1"), ("child", "c")]),
                concept("b", &[("child", "c")]),
                concept("c", &[("child", "d")]),
                concept("a1", &[]),
                concept("d", &[]),
                concept("lone", &[])
            ])),
            code_system(MIXED, json!({"property": [
                {"code": "parent", "uri": PARENT_URI, "type": "code"},
                {"code": "child", "uri": CHILD_URI, "type": "code"},
                {"code": "narrower", "uri": CHILD_URI, "type": "code"}
            ]}), json!([
                {"code": "root", "display": "Concept root", "concept": [
                    concept("a", &[]),
                    concept("b", &[("child", "c")])
                ]},
                concept("a1", &[("parent", "a")]),
                concept("c", &[("parent", "a"), ("narrower", "d")]),
                concept("d", &[]),
                concept("lone", &[])
            ])),
            code_system(CYCLE, json!({}), json!([
                concept("x", &[("parent", "y")]),
                concept("y", &[("parent", "x")]),
                concept("z", &[("parent", "y")]),
                concept("out", &[])
            ])),
            code_system(FLAT, json!({}), json!([
                concept("one", &[]),
                concept("two", &[])
            ])),
            code_system(PART_OF, json!({"hierarchyMeaning": "part-of"}), json!([
                {"code": "whole", "display": "Whole", "concept": [concept("part", &[])]}
            ])),
            code_system(NO_MEANING, json!({"hierarchyMeaning": null}), json!([
                {"code": "whole", "display": "Whole", "concept": [concept("part", &[])]}
            ])),
            code_system(FOLDED, json!({"caseSensitive": false, "property": [
                {"code": "subsumedBy", "uri": PARENT_URI, "type": "code"}
            ]}), json!([
                concept("Alpha", &[]),
                concept("Beta", &[("subsumedBy", "ALPHA")]),
                concept("Gamma", &[("subsumedBy", "beta")])
            ])),
            code_system(NOT_HIERARCHY, json!({"property": [
                {"code": "broader", "uri": "http://ph-4131.example/p#broader", "type": "code"},
                {"code": "parent", "uri": PARENT_URI, "type": "string"}
            ]}), json!([
                concept("top", &[]),
                concept("mid", &[("broader", "top")]),
                {"code": "low", "display": "Concept low", "property": [
                    {"code": "parent", "valueString": "top"}
                ]}
            ])),
        ]
    })
}

async fn load(app: &App) {
    let (status, imported) = app.post_status("/import", bundle()).await;
    assert!(
        status == StatusCode::OK || status == StatusCode::MULTI_STATUS,
        "import: {status} {imported}"
    );
    assert_eq!(imported["code_systems"], 12, "{imported}");
    assert_eq!(imported["value_sets"], 12, "{imported}");
}

// ── Requests ────────────────────────────────────────────────────────────────

fn subsumes_request(name: &str, a: &str, b: &str) -> Value {
    json!({"resourceType": "Parameters", "parameter": [
        {"name": "system", "valueUri": url(name)},
        {"name": "codeA", "valueCode": a},
        {"name": "codeB", "valueCode": b}
    ]})
}

async fn subsumes(app: &App, name: &str, a: &str, b: &str) -> String {
    let answer = app
        .post("/CodeSystem/$subsumes", subsumes_request(name, a, b))
        .await;
    answer["parameter"][0]["valueCode"]
        .as_str()
        .unwrap_or_else(|| panic!("{answer}"))
        .to_string()
}

fn filtered(name: &str, op: &str, value: &str) -> Value {
    json!({
        "resourceType": "ValueSet",
        "url": format!("http://ph-4131.example/vs/{name}-{op}-{value}"),
        "status": "active",
        "compose": {"include": [{
            "system": url(name),
            "filter": [{"property": "concept", "op": op, "value": value}],
        }]},
    })
}

fn flatten<'a>(contains: &'a Value, out: &mut Vec<&'a Value>) {
    for entry in contains.as_array().into_iter().flatten() {
        out.push(entry);
        flatten(&entry["contains"], out);
    }
}

/// The distinct codes of an expansion, nested or not, sorted.
fn codes_of(expansion: &Value) -> Vec<String> {
    let mut entries = Vec::new();
    flatten(&expansion["expansion"]["contains"], &mut entries);
    let mut codes: Vec<String> = entries
        .iter()
        .filter_map(|entry| entry["code"].as_str().map(str::to_string))
        .collect();
    codes.sort();
    codes.dedup();
    codes
}

async fn expand_value_set(app: &App, value_set: Value, extra: Value) -> Value {
    let mut parameter = vec![json!({"name": "valueSet", "resource": value_set})];
    parameter.extend(extra.as_array().cloned().unwrap_or_default());
    app.post(
        "/ValueSet/$expand",
        json!({"resourceType": "Parameters", "parameter": parameter}),
    )
    .await
}

/// The codes a hierarchy filter selects.
async fn select(app: &App, name: &str, op: &str, value: &str) -> Vec<String> {
    codes_of(&expand_value_set(app, filtered(name, op, value), json!([])).await)
}

/// Whether `$validate-code` finds `code` in the value set of one filter.
async fn member(app: &App, name: &str, op: &str, value: &str, code: &str) -> bool {
    let answer = app
        .post(
            "/ValueSet/$validate-code",
            json!({"resourceType": "Parameters", "parameter": [
                {"name": "valueSet", "resource": filtered(name, op, value)},
                {"name": "system", "valueUri": url(name)},
                {"name": "code", "valueCode": code}
            ]}),
        )
        .await;
    parameter(&answer, "result")["valueBoolean"]
        .as_bool()
        .unwrap_or_else(|| panic!("{answer}"))
}

fn parameter<'a>(parameters: &'a Value, name: &str) -> &'a Value {
    parameters["parameter"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|p| p["name"] == name)
        .unwrap_or(&Value::Null)
}

/// The values `$lookup` gives for the property `property` of `code`, sorted.
async fn looked_up(app: &App, name: &str, code: &str, property: &str) -> Vec<String> {
    let answer = app
        .post(
            "/CodeSystem/$lookup",
            json!({"resourceType": "Parameters", "parameter": [
                {"name": "system", "valueUri": url(name)},
                {"name": "code", "valueCode": code},
                {"name": "property", "valueCode": "parent"},
                {"name": "property", "valueCode": "child"}
            ]}),
        )
        .await;
    let mut values: Vec<String> = answer["parameter"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| p["name"] == "property")
        .filter(|p| {
            p["part"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|part| part["name"] == "code" && part["valueCode"] == property)
        })
        .filter_map(|p| {
            p["part"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|part| part["name"] == "value")
                .and_then(|part| part["valueCode"].as_str())
                .map(str::to_string)
        })
        .collect();
    values.sort();
    values
}

fn strings(codes: &[&str]) -> Vec<String> {
    codes.iter().map(|code| code.to_string()).collect()
}

fn all_but(codes: &[&str]) -> Vec<String> {
    DAG_CODES
        .iter()
        .filter(|code| !codes.contains(code))
        .map(|code| code.to_string())
        .collect()
}

// ── The contract ────────────────────────────────────────────────────────────

/// The hierarchy of [`DAG`], asked of the code system `name`. [`DAG`],
/// [`CHILD`] and [`MIXED`] state the same edges in different ways, so every
/// answer is the same for the three.
async fn assert_dag(app: &App, name: &str) {
    // $subsumes: every outcome, through one parent, through the second
    // parent, over several levels, and between unrelated concepts.
    for (a, b, outcome) in [
        ("c", "c", "equivalent"),
        ("root", "a", "subsumes"),
        ("a", "root", "subsumed-by"),
        ("a", "c", "subsumes"),
        ("b", "c", "subsumes"),
        ("c", "a", "subsumed-by"),
        ("c", "b", "subsumed-by"),
        ("root", "d", "subsumes"),
        ("d", "root", "subsumed-by"),
        ("b", "d", "subsumes"),
        ("a", "b", "not-subsumed"),
        ("a1", "c", "not-subsumed"),
        ("b", "a1", "not-subsumed"),
        ("lone", "root", "not-subsumed"),
        ("root", "lone", "not-subsumed"),
    ] {
        assert_eq!(
            subsumes(app, name, a, b).await,
            outcome,
            "{name}: {a} against {b}"
        );
    }

    // Each filter operator.
    for (op, value, expected) in [
        ("is-a", "root", all_but(&["lone"])),
        ("is-a", "a", strings(&["a", "a1", "c", "d"])),
        ("is-a", "b", strings(&["b", "c", "d"])),
        ("is-a", "d", strings(&["d"])),
        ("is-a", "lone", strings(&["lone"])),
        ("descendent-of", "root", all_but(&["lone", "root"])),
        ("descendent-of", "b", strings(&["c", "d"])),
        ("descendent-of", "d", strings(&[])),
        ("is-not-a", "a", strings(&["b", "lone", "root"])),
        ("is-not-a", "b", strings(&["a", "a1", "lone", "root"])),
        ("is-not-a", "d", all_but(&["d"])),
        ("child-of", "root", strings(&["a", "b"])),
        ("child-of", "a", strings(&["a1", "c"])),
        ("child-of", "b", strings(&["c"])),
        ("child-of", "d", strings(&[])),
        ("generalizes", "c", strings(&["a", "b", "c", "root"])),
        ("generalizes", "d", strings(&["a", "b", "c", "d", "root"])),
        ("generalizes", "root", strings(&["root"])),
        ("descendent-leaf", "root", strings(&["a1", "d"])),
        ("descendent-leaf", "b", strings(&["d"])),
        ("in", "a,c,lone", strings(&["a", "c", "lone"])),
        ("not-in", "a,c,lone", all_but(&["a", "c", "lone"])),
    ] {
        assert_eq!(
            select(app, name, op, value).await,
            expected,
            "{name}: {op} {value}"
        );
        // $validate-code agrees with the expansion, code by code.
        for code in DAG_CODES {
            assert_eq!(
                member(app, name, op, value, code).await,
                expected.iter().any(|c| c == code),
                "{name}: {code} in {op} {value}"
            );
        }
    }

    // A page of a filtered expansion is cut from the same list.
    let page = expand_value_set(
        app,
        filtered(name, "is-a", "root"),
        json!([{"name": "count", "valueInteger": 2}, {"name": "offset", "valueInteger": 1}]),
    )
    .await;
    assert_eq!(page["expansion"]["total"], 6, "{name}: {page}");
    assert_eq!(codes_of(&page).len(), 2, "{name}: {page}");

    // The implicit value set of everything below a concept.
    let path = format!(
        "/ValueSet/$expand?url={}",
        urlencode(&format!("{}?fhir_vs=isa/b", url(name)))
    );
    let (status, implicit) = app.get_status(&path).await;
    assert_eq!(status, StatusCode::OK, "{name}: {implicit}");
    assert_eq!(codes_of(&implicit), strings(&["b", "c", "d"]), "{name}");

    // $lookup names every parent and every child.
    for (code, parents, children) in [
        ("root", strings(&[]), strings(&["a", "b"])),
        ("a", strings(&["root"]), strings(&["a1", "c"])),
        ("c", strings(&["a", "b"]), strings(&["d"])),
        ("d", strings(&["c"]), strings(&[])),
        ("lone", strings(&[]), strings(&[])),
    ] {
        assert_eq!(
            looked_up(app, name, code, "parent").await,
            parents,
            "{name}: parents of {code}"
        );
        assert_eq!(
            looked_up(app, name, code, "child").await,
            children,
            "{name}: children of {code}"
        );
    }

    // The whole code system expands as a tree in which a concept with two
    // parents stands under both.
    let whole = expand_value_set(
        app,
        json!({"resourceType": "ValueSet", "status": "active",
               "url": format!("http://ph-4131.example/vs/{name}-all"),
               "compose": {"include": [{"system": url(name)}]}}),
        json!([]),
    )
    .await;
    assert_eq!(tree(&whole["expansion"]["contains"]), DAG_TREE, "{name}");
}

/// The tree [`assert_dag`] expects, as [`tree`] writes it.
const DAG_TREE: &str = "lone root(a(a1 c(d)) b(c(d)))";

/// A nested expansion in one line: `parent(child child(grandchild))`.
fn tree(contains: &Value) -> String {
    contains
        .as_array()
        .into_iter()
        .flatten()
        .map(|entry| {
            let code = entry["code"].as_str().unwrap_or_default();
            match entry["contains"].as_array() {
                Some(children) if !children.is_empty() => {
                    format!("{code}({})", tree(&entry["contains"]))
                }
                _ => code.to_string(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn urlencode(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (byte as char).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

/// The codes of an expansion that are not padding.
fn unpadded(codes: Vec<String>) -> Vec<String> {
    codes
        .into_iter()
        .filter(|code| !code.starts_with("pad"))
        .collect()
}

/// A large code system is read by other statements; the answers are the
/// same.
async fn assert_padded(app: &App) {
    for (a, b, outcome) in [
        ("b", "d", "subsumes"),
        ("c", "a", "subsumed-by"),
        ("a1", "c", "not-subsumed"),
        ("pad0001", "pad0001", "equivalent"),
        ("pad0001", "root", "not-subsumed"),
    ] {
        assert_eq!(
            subsumes(app, PADDED, a, b).await,
            outcome,
            "{a} against {b}"
        );
    }
    for (op, value, expected) in [
        ("is-a", "a", strings(&["a", "a1", "c", "d"])),
        ("is-a", "lone", strings(&["lone"])),
        ("is-a", "pad0007", strings(&[])),
        ("descendent-of", "b", strings(&["c", "d"])),
        ("is-not-a", "a", strings(&["b", "lone", "root"])),
        ("child-of", "a", strings(&["a1", "c"])),
        ("generalizes", "c", strings(&["a", "b", "c", "root"])),
        ("descendent-leaf", "root", strings(&["a1", "d"])),
    ] {
        let selected = select(app, PADDED, op, value).await;
        assert_eq!(unpadded(selected.clone()), expected, "{op} {value}");
        let padding_selected = selected.len() - expected.len();
        let padding_expected = match (op, value) {
            ("is-not-a", _) => PADDING,
            ("is-a", "pad0007") => 1,
            _ => 0,
        };
        assert_eq!(padding_selected, padding_expected, "{op} {value}");
        for code in DAG_CODES {
            assert_eq!(
                member(app, PADDED, op, value, code).await,
                expected.iter().any(|c| c == code),
                "{code} in {op} {value}"
            );
        }
    }
    // A concept of a large code system without hierarchy is within itself.
    assert_eq!(
        select(app, PADDED_FLAT, "is-a", "pad0003").await,
        strings(&["pad0003"])
    );
    assert_eq!(
        select(app, PADDED_FLAT, "generalizes", "pad0003").await,
        strings(&["pad0003"])
    );
    assert_eq!(
        select(app, PADDED_FLAT, "is-not-a", "pad0003").await.len(),
        PADDING - 1
    );
    assert!(member(app, PADDED_FLAT, "is-a", "pad0003", "pad0003").await);
    assert!(!member(app, PADDED_FLAT, "is-not-a", "pad0003", "pad0003").await);
    assert!(!member(app, PADDED_FLAT, "is-a", "pad0003", "pad0004").await);

    // A text filter and a page on top of a hierarchy filter.
    let searched = expand_value_set(
        app,
        filtered(PADDED, "is-a", "root"),
        json!([{"name": "filter", "valueString": "Concept"}, {"name": "count", "valueInteger": 4}]),
    )
    .await;
    assert_eq!(codes_of(&searched).len(), 4, "{searched}");
    assert!(
        codes_of(&searched)
            .iter()
            .all(|code| DAG_CODES.contains(&code.as_str())),
        "{searched}"
    );
}

fn validate_stored(name: &str, op: &str, value: &str, code: &str) -> Value {
    json!({"resourceType": "Parameters", "parameter": [
        {"name": "url", "valueUri": stored_url(name, op, value)},
        {"name": "system", "valueUri": url(name)},
        {"name": "code", "valueCode": code}
    ]})
}

/// Stored value sets, by `url`: the same members, and what an answer says
/// about a code that is not one.
async fn assert_stored(app: &App, name: &str) {
    for ((op, value), expected) in STORED_FILTERS.iter().zip([
        strings(&["a", "a1", "c", "d"]),
        strings(&["a1", "c", "d"]),
        strings(&["b", "lone", "root"]),
        strings(&["a1", "c"]),
        strings(&["a", "b", "c", "root"]),
        strings(&["a1", "d"]),
    ]) {
        let expansion = app
            .post(
                "/ValueSet/$expand",
                json!({"resourceType": "Parameters", "parameter": [
                    {"name": "url", "valueUri": stored_url(name, op, value)}
                ]}),
            )
            .await;
        assert_eq!(codes_of(&expansion), expected, "{name}: {op} {value}");
        for code in DAG_CODES {
            let answer = app
                .post(
                    "/ValueSet/$validate-code",
                    validate_stored(name, op, value, code),
                )
                .await;
            let is_member = expected.iter().any(|c| c == code);
            assert_eq!(
                parameter(&answer, "result")["valueBoolean"],
                is_member,
                "{name}: {code} in {op} {value}: {answer}"
            );
            // The concept is named whether or not it is a member.
            assert_eq!(
                parameter(&answer, "display")["valueString"],
                format!("Concept {code}"),
                "{name}: {code} in {op} {value}: {answer}"
            );
        }
    }

    // A code the code system does not have is both: not in the value set,
    // and not a code.
    let answer = app
        .post(
            "/ValueSet/$validate-code",
            validate_stored(name, "is-a", "a", "nope"),
        )
        .await;
    assert_eq!(
        parameter(&answer, "result")["valueBoolean"],
        false,
        "{answer}"
    );
    let issues: Vec<&str> = parameter(&answer, "issues")["resource"]["issue"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|issue| issue["details"]["coding"][0]["code"].as_str())
        .collect();
    assert_eq!(issues, ["not-in-vs", "invalid-code"], "{name}: {answer}");
    let unknown = &parameter(&answer, "issues")["resource"]["issue"][1];
    let text = unknown["details"]["text"].as_str().unwrap_or_default();
    assert!(
        text.contains("nope") && text.contains(&url(name)),
        "{answer}"
    );
}

/// A cycle is kept as the code system states it: its members are each
/// other's ancestors, and everything below one of them is below all of them.
/// Nothing loops, and the two stores give the same answers.
async fn assert_cycle(app: &App) {
    for (a, b, outcome) in [
        ("x", "y", "subsumes"),
        ("y", "x", "subsumes"),
        ("x", "z", "subsumes"),
        ("z", "x", "subsumed-by"),
        ("x", "x", "equivalent"),
        ("out", "x", "not-subsumed"),
    ] {
        assert_eq!(subsumes(app, CYCLE, a, b).await, outcome, "{a} against {b}");
    }
    for (op, value, expected) in [
        ("is-a", "x", strings(&["x", "y", "z"])),
        ("is-a", "y", strings(&["x", "y", "z"])),
        ("is-a", "z", strings(&["z"])),
        ("descendent-of", "x", strings(&["y", "z"])),
        ("is-not-a", "x", strings(&["out"])),
        ("generalizes", "z", strings(&["x", "y", "z"])),
        ("child-of", "y", strings(&["x", "z"])),
        ("descendent-leaf", "x", strings(&["z"])),
    ] {
        assert_eq!(
            select(app, CYCLE, op, value).await,
            expected,
            "{op} {value}"
        );
    }
    // The whole system still expands, every concept in it.
    let whole = expand_value_set(
        app,
        json!({"resourceType": "ValueSet", "status": "active",
               "url": "http://ph-4131.example/vs/cycle-all",
               "compose": {"include": [{"system": url(CYCLE)}]}}),
        json!([]),
    )
    .await;
    assert_eq!(codes_of(&whole), strings(&["out", "x", "y", "z"]));
}

/// A code system without a hierarchy: every concept is its own only
/// ancestor and descendant.
async fn assert_flat(app: &App) {
    assert_eq!(subsumes(app, FLAT, "one", "one").await, "equivalent");
    assert_eq!(subsumes(app, FLAT, "one", "two").await, "not-subsumed");
    for (op, value, expected) in [
        ("is-a", "one", strings(&["one"])),
        ("descendent-of", "one", strings(&[])),
        ("is-not-a", "one", strings(&["two"])),
        ("generalizes", "one", strings(&["one"])),
        ("child-of", "one", strings(&[])),
    ] {
        assert_eq!(select(app, FLAT, op, value).await, expected, "{op} {value}");
        for code in ["one", "two"] {
            assert_eq!(
                member(app, FLAT, op, value, code).await,
                expected.iter().any(|c| c == code),
                "{code} in {op} {value}"
            );
        }
    }
}

/// What does not state hierarchy: a property with a uri of its own, and a
/// parent property whose value is not a code.
async fn assert_not_hierarchy(app: &App) {
    assert_eq!(
        subsumes(app, NOT_HIERARCHY, "top", "mid").await,
        "not-subsumed"
    );
    assert_eq!(
        subsumes(app, NOT_HIERARCHY, "top", "low").await,
        "not-subsumed"
    );
    assert_eq!(
        select(app, NOT_HIERARCHY, "is-a", "top").await,
        strings(&["top"])
    );
}

/// A parent property names its concept in whatever case when the code system
/// is not case sensitive.
async fn assert_folded(app: &App) {
    assert_eq!(subsumes(app, FOLDED, "Alpha", "Beta").await, "subsumes");
    assert_eq!(subsumes(app, FOLDED, "Alpha", "Gamma").await, "subsumes");
    assert_eq!(subsumes(app, FOLDED, "Gamma", "Beta").await, "subsumed-by");
    assert_eq!(
        select(app, FOLDED, "is-a", "Alpha").await,
        strings(&["Alpha", "Beta", "Gamma"])
    );
    assert_eq!(
        select(app, FOLDED, "child-of", "Alpha").await,
        strings(&["Beta"])
    );
}

fn issue(outcome: &Value) -> &Value {
    assert_eq!(outcome["resourceType"], "OperationOutcome", "{outcome}");
    &outcome["issue"][0]
}

/// What `$subsumes` refuses, and how.
async fn assert_subsumes_refusals(app: &App) {
    // A hierarchy that does not mean is-a.
    let (status, outcome) = app
        .post_status(
            "/CodeSystem/$subsumes",
            subsumes_request(PART_OF, "whole", "part"),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{outcome}");
    assert_eq!(issue(&outcome)["code"], "not-supported", "{outcome}");
    let text = issue(&outcome)["details"]["text"]
        .as_str()
        .or(issue(&outcome)["diagnostics"].as_str())
        .unwrap_or_default()
        .to_string();
    assert!(
        text.contains(&url(PART_OF)) && text.contains("part-of"),
        "{outcome}"
    );
    // The same for two equal codes: the refusal is about the code system.
    let (status, _) = app
        .post_status(
            "/CodeSystem/$subsumes",
            subsumes_request(PART_OF, "whole", "whole"),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // No meaning stated is taken as is-a.
    assert_eq!(subsumes(app, NO_MEANING, "whole", "part").await, "subsumes");
    // The filters of a value set select by position whatever the meaning.
    assert_eq!(
        select(app, PART_OF, "is-a", "whole").await,
        strings(&["part", "whole"])
    );

    // A code the code system does not have: which one, in which parameter.
    for (a, b, code, parameter) in [
        ("nope", "a", "nope", "codeA"),
        ("a", "nope", "nope", "codeB"),
        ("nope", "nada", "nope", "codeA"),
        ("nope", "nope", "nope", "codeA"),
    ] {
        let (status, outcome) = app
            .post_status("/CodeSystem/$subsumes", subsumes_request(DAG, a, b))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{a} {b}: {outcome}");
        let issue = issue(&outcome);
        assert_eq!(issue["code"], "code-invalid", "{outcome}");
        assert_eq!(
            issue["details"]["coding"][0]["code"], "invalid-code",
            "{outcome}"
        );
        let text = issue["details"]["text"].as_str().unwrap_or_default();
        assert!(text.contains(code) && text.contains(&url(DAG)), "{outcome}");
        assert_eq!(issue["expression"], json!([parameter]), "{outcome}");
    }
    let (status, outcome) = app
        .post_status(
            "/CodeSystem/$subsumes",
            json!({"resourceType": "Parameters", "parameter": [
                {"name": "codingA", "valueCoding": {"system": url(DAG), "code": "a"}},
                {"name": "codingB", "valueCoding": {"system": url(DAG), "code": "nope"}}
            ]}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{outcome}");
    assert_eq!(issue(&outcome)["expression"], json!(["codingB"]));

    // A code system that is not stored is still not found, and so is a
    // version of a stored one that is not.
    let (status, outcome) = app
        .post_status(
            "/CodeSystem/$subsumes",
            subsumes_request("missing", "a", "b"),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{outcome}");
    assert_eq!(issue(&outcome)["code"], "not-found", "{outcome}");
    let mut versioned = subsumes_request(DAG, "a", "b");
    versioned["parameter"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name": "version", "valueString": "9.9.9"}));
    let (status, outcome) = app.post_status("/CodeSystem/$subsumes", versioned).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{outcome}");

    // No code system named: the request is at fault.
    for body in [
        json!({"resourceType": "Parameters", "parameter": [
            {"name": "codeA", "valueCode": "a"}, {"name": "codeB", "valueCode": "b"}
        ]}),
        json!({"resourceType": "Parameters", "parameter": [
            {"name": "codingA", "valueCoding": {"code": "a"}},
            {"name": "codingB", "valueCoding": {"code": "b"}}
        ]}),
    ] {
        let (status, outcome) = app.post_status("/CodeSystem/$subsumes", body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{outcome}");
        assert_eq!(issue(&outcome)["code"], "invalid", "{outcome}");
        assert_eq!(
            issue(&outcome)["details"]["coding"][0]["code"],
            "invalid-data",
            "{outcome}"
        );
    }
}

/// `$closure` reads the same hierarchy: adding `d` and `b` to a table says
/// `b` subsumes `d`, through the second parent of `c`.
async fn assert_closure(app: &App, name: &str) {
    let table = format!("ph-4131-{name}-{}", uuid::Uuid::new_v4().simple());
    let coding =
        |code: &str| json!({"name": "concept", "valueCoding": {"system": url(name), "code": code}});
    app.post(
        "/ConceptMap/$closure",
        json!({"resourceType": "Parameters", "parameter": [
            {"name": "name", "valueString": table}
        ]}),
    )
    .await;
    let map = app
        .post(
            "/ConceptMap/$closure",
            json!({"resourceType": "Parameters", "parameter": [
                {"name": "name", "valueString": table},
                coding("d"), coding("b"), coding("a1")
            ]}),
        )
        .await;
    let mut pairs: Vec<(String, String)> = Vec::new();
    for group in map["group"].as_array().into_iter().flatten() {
        for element in group["element"].as_array().into_iter().flatten() {
            for target in element["target"].as_array().into_iter().flatten() {
                pairs.push((
                    element["code"].as_str().unwrap_or_default().to_string(),
                    target["code"].as_str().unwrap_or_default().to_string(),
                ));
            }
        }
    }
    pairs.sort();
    assert_eq!(
        pairs,
        vec![("d".to_string(), "b".to_string())],
        "{name}: {map}"
    );
}

/// Loading a code system again replaces its edges: a parent that is no
/// longer stated is gone, whichever side stated it.
async fn assert_replaced(app: &App) {
    let name = "replaced";
    let load = |concepts: Value| {
        let entry = code_system(
            name,
            json!({"property": [
                {"code": "subsumedBy", "uri": PARENT_URI, "type": "code"},
                {"code": "child", "uri": CHILD_URI, "type": "code"}
            ]}),
            concepts,
        );
        json!({"resourceType": "Bundle", "type": "collection", "entry": [entry]})
    };
    app.post_status(
        "/import",
        load(json!([
            concept("p", &[("child", "k")]),
            concept("q", &[]),
            concept("k", &[]),
            concept("m", &[("subsumedBy", "p")])
        ])),
    )
    .await;
    assert_eq!(subsumes(app, name, "p", "k").await, "subsumes");
    assert_eq!(subsumes(app, name, "p", "m").await, "subsumes");

    app.post_status(
        "/import",
        load(json!([
            concept("p", &[]),
            concept("q", &[("child", "k")]),
            concept("k", &[]),
            concept("m", &[("subsumedBy", "q")])
        ])),
    )
    .await;
    for (a, b, outcome) in [
        ("p", "k", "not-subsumed"),
        ("p", "m", "not-subsumed"),
        ("q", "k", "subsumes"),
        ("q", "m", "subsumes"),
    ] {
        assert_eq!(subsumes(app, name, a, b).await, outcome, "{a} against {b}");
    }
    assert_eq!(select(app, name, "is-a", "p").await, strings(&["p"]));
    assert_eq!(
        select(app, name, "is-a", "q").await,
        strings(&["k", "m", "q"])
    );
}

/// A code system written through the REST API states its hierarchy the same
/// way, and an update replaces it.
async fn assert_written(app: &App) {
    let name = "written";
    let resource = |parent_of_k: &str| {
        let mut resource = code_system(
            name,
            json!({"property": [{"code": "subsumedBy", "uri": PARENT_URI, "type": "code"}]}),
            json!([
                concept("p", &[]),
                concept("q", &[]),
                concept("k", &[("subsumedBy", parent_of_k)])
            ]),
        )["resource"]
            .clone();
        resource["id"] = json!("ph-4131-written");
        resource
    };
    let (status, created) = app
        .put_status("/CodeSystem/ph-4131-written", resource("p"))
        .await;
    assert!(status.is_success(), "{status} {created}");
    assert_eq!(subsumes(app, name, "p", "k").await, "subsumes");
    assert_eq!(subsumes(app, name, "q", "k").await, "not-subsumed");

    let (status, updated) = app
        .put_status("/CodeSystem/ph-4131-written", resource("q"))
        .await;
    assert!(status.is_success(), "{status} {updated}");
    assert_eq!(subsumes(app, name, "p", "k").await, "not-subsumed");
    assert_eq!(subsumes(app, name, "q", "k").await, "subsumes");
    assert_eq!(select(app, name, "is-a", "q").await, strings(&["k", "q"]));
}

async fn assert_contract(app: App) {
    load(&app).await;
    for name in [DAG, CHILD, MIXED] {
        assert_dag(&app, name).await;
        assert_closure(&app, name).await;
    }
    assert_padded(&app).await;
    assert_stored(&app, DAG).await;
    assert_stored(&app, UNVERSIONED).await;
    assert_cycle(&app).await;
    assert_flat(&app).await;
    assert_not_hierarchy(&app).await;
    assert_folded(&app).await;
    assert_subsumes_refusals(&app).await;
    assert_replaced(&app).await;
    assert_written(&app).await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_property_hierarchy() {
    assert_contract(App::Sqlite(common::TestApp::with_resource_store())).await;
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn postgres_property_hierarchy() {
    assert_contract(App::Postgres(common::TestAppPg::new_isolated().await)).await;
}

// ── A database written by a server before #4131 ─────────────────────────────

/// The row that says the edges of stored parent/child properties were added.
const MARKER: &str = "#migration:property-hierarchy-4131";

/// Statements that put a database back to what a server before #4131 left:
/// no edge for a property other than `parent`, no closure for a code system
/// without edges, no marker. `{param}` is the placeholder of the marker.
fn downgrade_statements(param: &str) -> Vec<String> {
    let systems = "SELECT id FROM code_systems WHERE url LIKE 'http://ph-4131.example/cs/%'";
    vec![
        format!(
            "DELETE FROM concept_hierarchy WHERE system_id IN ({systems} AND url NOT LIKE '%/mixed' \
             AND url NOT LIKE '%/part-of' AND url NOT LIKE '%/no-meaning' \
             AND url NOT LIKE '%/cycle')"
        ),
        format!("DELETE FROM concept_closure WHERE system_id IN ({systems})"),
        format!("DELETE FROM bootstrap_imports WHERE path = {param}"),
    ]
}

/// What the upgraded server answers: the hierarchy the properties state, and
/// a concept of a code system without hierarchy within itself.
async fn assert_upgraded(app: &App) {
    for name in [DAG, CHILD, PADDED, UNVERSIONED] {
        assert_eq!(subsumes(app, name, "b", "d").await, "subsumes", "{name}");
        assert_eq!(
            subsumes(app, name, "a1", "c").await,
            "not-subsumed",
            "{name}"
        );
        assert_eq!(
            select(app, name, "generalizes", "c").await,
            strings(&["a", "b", "c", "root"]),
            "{name}"
        );
    }
    assert_eq!(subsumes(app, FOLDED, "Alpha", "Gamma").await, "subsumes");
    assert_eq!(select(app, FLAT, "is-a", "one").await, strings(&["one"]));
    assert_eq!(
        subsumes(app, NOT_HIERARCHY, "top", "mid").await,
        "not-subsumed"
    );
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_upgrade_adds_the_edges_stored_properties_state() {
    use helios_hts::backends::SqliteTerminologyBackend;
    use helios_hts::config::HtsConfig;
    use helios_hts::state::AppState;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("hts.db");
    let open = || {
        let backend = SqliteTerminologyBackend::new(path.to_str().unwrap()).unwrap();
        let pool = backend.pool().clone();
        let router = helios_hts::server::create_app(&HtsConfig::default(), AppState::new(backend));
        (App::Sqlite(common::TestApp::from_router(router)), pool)
    };

    let (app, pool) = open();
    load(&app).await;
    let count = |pool: &r2d2::Pool<r2d2_sqlite::SqliteConnectionManager>, sql: &str| -> i64 {
        pool.get()
            .unwrap()
            .query_row(sql, [], |row| row.get(0))
            .unwrap()
    };
    let edges = "SELECT COUNT(*) FROM concept_hierarchy";
    let closure = "SELECT COUNT(*) FROM concept_closure";
    let (edges_written, closure_written) = (count(&pool, edges), count(&pool, closure));
    {
        let conn = pool.get().unwrap();
        for statement in downgrade_statements("?1") {
            if statement.contains("?1") {
                conn.execute(&statement, [MARKER]).unwrap();
            } else {
                conn.execute(&statement, []).unwrap();
            }
        }
    }
    assert!(count(&pool, edges) < edges_written);
    drop((app, pool));

    // The next start.
    let (app, pool) = open();
    assert_eq!(count(&pool, edges), edges_written);
    assert_eq!(count(&pool, closure), closure_written);
    assert_upgraded(&app).await;
    drop((app, pool));

    // And the one after it changes nothing.
    let (app, pool) = open();
    assert_eq!(count(&pool, edges), edges_written);
    assert_eq!(count(&pool, closure), closure_written);
    assert_upgraded(&app).await;
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn postgres_upgrade_adds_the_edges_once_from_two_servers() {
    let url = common::TestAppPg::isolated_database_url().await;
    let app = App::Postgres(common::TestAppPg::connect(&url).await);
    load(&app).await;

    let (client, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    let count = |sql: &'static str| {
        let client = &client;
        async move { client.query_one(sql, &[]).await.unwrap().get::<_, i64>(0) }
    };
    let edges = "SELECT COUNT(*) FROM concept_hierarchy";
    let closure = "SELECT COUNT(*) FROM concept_closure";
    let (edges_written, closure_written) = (count(edges).await, count(closure).await);
    for statement in downgrade_statements("$1") {
        if statement.contains("$1") {
            client.execute(&statement, &[&MARKER]).await.unwrap();
        } else {
            client.execute(&statement, &[]).await.unwrap();
        }
    }
    assert!(count(edges).await < edges_written);
    drop(app);

    // Two servers start on the database at once.
    let (first, second) = tokio::join!(
        common::TestAppPg::connect(&url),
        common::TestAppPg::connect(&url)
    );
    assert_eq!(count(edges).await, edges_written);
    assert_eq!(count(closure).await, closure_written);
    let marker: i64 = client
        .query_one(
            "SELECT COUNT(*) FROM bootstrap_imports WHERE path = $1",
            &[&MARKER],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(marker, 1);
    assert_upgraded(&App::Postgres(first)).await;
    assert_upgraded(&App::Postgres(second)).await;

    // A later start changes nothing.
    let third = common::TestAppPg::connect(&url).await;
    assert_eq!(count(edges).await, edges_written);
    assert_eq!(count(closure).await, closure_written);
    assert_upgraded(&App::Postgres(third)).await;
}

// ── A closure over the row limit, of edges stated in properties ─────────────

/// A chain: every concept below the one before it, stated by a parent
/// property under a code of its own, which servers before #4131 did not
/// read. Small as a resource, and its closure has
/// `CHAIN_LEN * (CHAIN_LEN + 1) / 2` rows.
const CHAIN_LEN: usize = 100;
const CHAIN_CLOSURE: i64 = (CHAIN_LEN * (CHAIN_LEN + 1) / 2) as i64;
/// Over the closure of every code system of [`bundle`], under the chain's.
const LOW_LIMIT: usize = 4000;

fn chain_system(name: &str, length: usize) -> Value {
    let concepts: Vec<Value> = (0..length)
        .map(|n| {
            if n == 0 {
                concept("k0", &[])
            } else {
                concept(&format!("k{n}"), &[("subsumedBy", &format!("k{}", n - 1))])
            }
        })
        .collect();
    code_system(
        name,
        json!({"property": [{"code": "subsumedBy", "uri": PARENT_URI, "type": "code"}]}),
        Value::Array(concepts),
    )
}

/// The text of a `too-costly` refusal.
fn too_costly(status: StatusCode, outcome: &Value, what: &str) -> String {
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{what}: {outcome}"
    );
    assert_eq!(
        outcome["issue"][0]["code"], "too-costly",
        "{what}: {outcome}"
    );
    outcome["issue"][0]["details"]["text"]
        .as_str()
        .or(outcome["issue"][0]["diagnostics"].as_str())
        .unwrap_or_else(|| panic!("{what}: {outcome}"))
        .to_string()
}

fn chain_codes(range: std::ops::RangeInclusive<usize>) -> Vec<String> {
    let mut codes: Vec<String> = range.map(|n| format!("k{n}")).collect();
    codes.sort();
    codes
}

/// A code system whose closure was refused for its size: a request that
/// needs the hierarchy is refused by name, or answered rightly from the
/// edges; never answered from the closure that is not there. What needs
/// only the concepts and the edges is answered.
async fn assert_hierarchy_is_refused_not_wrong(app: &App, name: &str) {
    assert_hierarchy_of_a_chain_is_refused_not_wrong(app, name, CHAIN_LEN).await
}

async fn assert_hierarchy_of_a_chain_is_refused_not_wrong(app: &App, name: &str, length: usize) {
    let refusal = |status: StatusCode, outcome: &Value, what: &str| {
        let text = too_costly(status, outcome, what);
        assert!(text.contains(&url(name)), "{what}: {text}");
    };
    let mut refused = 0;

    let (status, outcome) = app
        .post_status("/CodeSystem/$subsumes", subsumes_request(name, "k0", "k5"))
        .await;
    if status == StatusCode::OK {
        assert!(outcome.to_string().contains("\"subsumes\""), "{outcome}");
    } else {
        refusal(status, &outcome, "$subsumes");
        refused += 1;
    }

    let last = length - 1;
    for (op, selected, has_k95) in [
        ("is-a", chain_codes(90..=last), true),
        ("descendent-of", chain_codes(91..=last), true),
        ("is-not-a", chain_codes(0..=89), false),
        ("generalizes", chain_codes(0..=90), false),
        ("descendent-leaf", chain_codes(last..=last), false),
    ] {
        let expand = json!({"resourceType": "Parameters", "parameter": [
            {"name": "valueSet", "resource": filtered(name, op, "k90")},
            {"name": "excludeNested", "valueBoolean": true}
        ]});
        let (status, outcome) = app.post_status("/ValueSet/$expand", expand).await;
        if status == StatusCode::OK {
            assert_eq!(codes_of(&outcome), selected, "{op}: {outcome}");
        } else {
            refusal(status, &outcome, op);
            refused += 1;
        }

        let validate = json!({"resourceType": "Parameters", "parameter": [
            {"name": "valueSet", "resource": filtered(name, op, "k90")},
            {"name": "system", "valueUri": url(name)},
            {"name": "code", "valueCode": "k95"}
        ]});
        let (status, outcome) = app.post_status("/ValueSet/$validate-code", validate).await;
        let what = format!("$validate-code {op}");
        if status == StatusCode::OK {
            let result = outcome["parameter"]
                .as_array()
                .and_then(|all| all.iter().find(|one| one["name"] == "result"))
                .and_then(|one| one["valueBoolean"].as_bool());
            assert_eq!(result, Some(has_k95), "{what}: {outcome}");
        } else {
            refusal(status, &outcome, &what);
            refused += 1;
        }
    }

    let implicit = format!("/ValueSet/$expand?url={}?fhir_vs=isa/k90", url(name));
    let (status, outcome) = app.get_status(&implicit).await;
    if status == StatusCode::OK {
        assert_eq!(codes_of(&outcome), chain_codes(90..=last), "{outcome}");
    } else {
        refusal(status, &outcome, "?fhir_vs=isa/");
        refused += 1;
    }
    assert!(refused > 0, "nothing reads the closure of {name}");

    // The concepts and the edges are stored: what reads them answers.
    let lookup = json!({"resourceType": "Parameters", "parameter": [
        {"name": "system", "valueUri": url(name)},
        {"name": "code", "valueCode": "k5"},
        {"name": "property", "valueCode": "parent"}
    ]});
    let found = app.post("/CodeSystem/$lookup", lookup).await;
    assert!(found.to_string().contains("k4"), "{found}");
    assert_eq!(
        select(app, name, "child-of", "k90").await,
        strings(&["k91"])
    );
}

async fn assert_chain_answers(app: &App, name: &str) {
    assert_eq!(subsumes(app, name, "k0", "k5").await, "subsumes");
    assert_eq!(subsumes(app, name, "k5", "k0").await, "subsumed-by");
    assert_eq!(
        select(app, name, "is-a", "k97").await,
        strings(&["k97", "k98", "k99"])
    );
}

/// The steps of an upgrade, with the closures built under a limit the chain
/// is over: the edges its properties state are added, its closure is refused
/// and it is named, every other closure is built, the next pass does not
/// measure it again, and a start under the limit of a release builds it.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_upgrade_refuses_a_closure_over_the_limit_and_builds_the_rest() {
    use helios_hts::backends::SqliteTerminologyBackend;
    use helios_hts::backends::sqlite::schema;
    use helios_hts::config::HtsConfig;
    use helios_hts::error::HtsError;
    use helios_hts::import::BundleImportBackend;
    use helios_hts::state::AppState;

    let name = "chain-upgrade-sqlite";
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("hts.db");
    let open = || {
        let backend = SqliteTerminologyBackend::new(path.to_str().unwrap()).unwrap();
        let pool = backend.pool().clone();
        let router =
            helios_hts::server::create_app(&HtsConfig::default(), AppState::new(backend.clone()));
        (
            App::Sqlite(common::TestApp::from_router(router)),
            pool,
            backend,
        )
    };
    let count = |pool: &r2d2::Pool<r2d2_sqlite::SqliteConnectionManager>, sql: &str| -> i64 {
        pool.get()
            .unwrap()
            .query_row(sql, [], |row| row.get(0))
            .unwrap()
    };
    let closure = "SELECT COUNT(*) FROM concept_closure";
    let refused = "SELECT COUNT(*) FROM concept_closure_refused";

    // A database as a server before #4131 left it, with the chain in it.
    let (app, pool, backend) = open();
    load(&app).await;
    let chain = json!({"resourceType": "Bundle", "type": "collection",
        "entry": [chain_system(name, CHAIN_LEN)]});
    let (status, imported) = app.post_status("/import", chain).await;
    assert!(status.is_success(), "{status} {imported}");
    assert_chain_answers(&app, name).await;
    let closure_written = count(&pool, closure);
    {
        let conn = pool.get().unwrap();
        for statement in downgrade_statements("?1") {
            if statement.contains("?1") {
                conn.execute(&statement, [MARKER]).unwrap();
            } else {
                conn.execute(&statement, []).unwrap();
            }
        }
    }

    // The upgrade, under a limit the chain is over.
    schema::migrate_property_hierarchy(&mut pool.get().unwrap()).unwrap();
    let limited = backend.clone().with_max_closure_rows(LOW_LIMIT);
    let built = BundleImportBackend::rebuild_missing_closures(&limited).await;
    let Err(HtsError::TooCostly(reason)) = built else {
        panic!("{built:?}");
    };
    assert!(reason.contains(&format!("{}|1.0.0", url(name))), "{reason}");
    assert_eq!(count(&pool, closure), closure_written - CHAIN_CLOSURE);
    assert_eq!(count(&pool, refused), 1);
    assert_upgraded(&app).await;
    assert_hierarchy_is_refused_not_wrong(&app, name).await;

    // The next pass under that limit does not build it, and is no error.
    let again = BundleImportBackend::rebuild_missing_closures(&limited).await;
    assert_eq!(again.unwrap(), 0);
    assert_eq!(count(&pool, closure), closure_written - CHAIN_CLOSURE);
    assert_hierarchy_is_refused_not_wrong(&app, name).await;
    drop((app, pool, backend, limited));

    // A start under a limit the chain fits in builds it.
    let (app, pool, _backend) = open();
    assert_eq!(count(&pool, closure), closure_written);
    assert_eq!(count(&pool, refused), 0);
    assert_chain_answers(&app, name).await;
    assert_upgraded(&app).await;
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn postgres_upgrade_refuses_a_closure_over_the_limit_and_builds_the_rest() {
    use helios_hts::backends::postgres::schema;
    use helios_hts::error::HtsError;
    use helios_hts::import::BundleImportBackend;

    let name = "chain-upgrade-postgres";
    let database = common::TestAppPg::isolated_database_url().await;
    let (app, limited) = common::TestAppPg::connect_with_closure_limit(&database, LOW_LIMIT).await;
    let app = App::Postgres(app);
    let (mut client, connection) = tokio_postgres::connect(&database, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    async fn count(client: &tokio_postgres::Client, sql: &str) -> i64 {
        client.query_one(sql, &[]).await.unwrap().get::<_, i64>(0)
    }
    let closure = "SELECT COUNT(*) FROM concept_closure";
    let refused = "SELECT COUNT(*) FROM concept_closure_refused";

    // A database as a server before #4131 left it, with the chain in it,
    // imported by a server with the limit of a release: this one would
    // refuse it.
    load(&app).await;
    {
        let unlimited = App::Postgres(common::TestAppPg::connect(&database).await);
        let chain = json!({"resourceType": "Bundle", "type": "collection",
            "entry": [chain_system(name, CHAIN_LEN)]});
        let (status, imported) = unlimited.post_status("/import", chain).await;
        assert!(status.is_success(), "{status} {imported}");
        assert_chain_answers(&unlimited, name).await;
    }
    let before = count(&client, closure).await - CHAIN_CLOSURE;
    for statement in downgrade_statements("$1") {
        if statement.contains("$1") {
            client.execute(&statement, &[&MARKER]).await.unwrap();
        } else {
            client.execute(&statement, &[]).await.unwrap();
        }
    }

    // The upgrade, under a limit the chain is over.
    schema::migrate_property_hierarchy_pg(&mut client)
        .await
        .unwrap();
    let built = BundleImportBackend::rebuild_missing_closures(&limited).await;
    let Err(HtsError::TooCostly(reason)) = built else {
        panic!("{built:?}");
    };
    assert!(reason.contains(&format!("{}|1.0.0", url(name))), "{reason}");
    assert_eq!(count(&client, closure).await, before);
    assert_eq!(count(&client, refused).await, 1);
    assert_upgraded(&app).await;
    assert_hierarchy_is_refused_not_wrong(&app, name).await;

    // The next pass under that limit does not build it, and is no error.
    let again = BundleImportBackend::rebuild_missing_closures(&limited).await;
    assert_eq!(again.unwrap(), 0);
    assert_eq!(count(&client, closure).await, before);
    drop(app);

    // Two servers that start under a limit the chain fits in build it, once.
    let (first, second) = tokio::join!(
        common::TestAppPg::connect(&database),
        common::TestAppPg::connect(&database)
    );
    assert_eq!(count(&client, closure).await, before + CHAIN_CLOSURE);
    assert_eq!(count(&client, refused).await, 0);
    for app in [App::Postgres(first), App::Postgres(second)] {
        assert_chain_answers(&app, name).await;
        assert_upgraded(&app).await;
    }
}

/// A chain long enough for its closure to pass what a `POST` or `PUT` may
/// give a code system (1,000,000 rows), and far below what an import may.
const REST_CHAIN_LEN: usize = 1500;
const REST_CHAIN_CLOSURE: i64 = (REST_CHAIN_LEN * (REST_CHAIN_LEN + 1) / 2) as i64;

/// The chain as a server before #4131 took it: the property that states the
/// hierarchy is one that server did not read. Declared here without the uri
/// that makes it a parent property, which [`DECLARE_PARENT_SQLITE`] and
/// [`DECLARE_PARENT_POSTGRES`] add to the stored resource afterwards.
fn chain_not_read_as_hierarchy(name: &str) -> Value {
    let mut system = chain_system(name, REST_CHAIN_LEN);
    system["resource"]["property"] = json!([{"code": "subsumedBy", "type": "code"}]);
    system
}

const DECLARE_PARENT_SQLITE: &str = r#"UPDATE code_systems SET resource_json = replace(
    resource_json, '{"code":"subsumedBy","type":"code"}',
    '{"code":"subsumedBy","uri":"http://hl7.org/fhir/concept-properties#parent","type":"code"}')
    WHERE url LIKE 'http://ph-4131.example/cs/rest-chain-%'"#;
const DECLARE_PARENT_POSTGRES: &str = r#"UPDATE code_systems SET resource_json = jsonb_set(
    resource_json, '{property}',
    '[{"code":"subsumedBy","uri":"http://hl7.org/fhir/concept-properties#parent","type":"code"}]')
    WHERE url LIKE 'http://ph-4131.example/cs/rest-chain-%'"#;

/// Stores the chain twice on a server that does not read its hierarchy:
/// with `PUT`, and in an import.
async fn store_rest_chains(app: &App, written: &str, imported: &str) {
    let mut resource = chain_not_read_as_hierarchy(written)["resource"].clone();
    resource["id"] = json!(written);
    let (status, created) = app
        .put_status(&format!("/CodeSystem/{written}"), resource)
        .await;
    assert!(status.is_success(), "{status} {created}");
    let import = json!({"resourceType": "Bundle", "type": "collection",
        "entry": [chain_not_read_as_hierarchy(imported)]});
    let (status, outcome) = app.post_status("/import", import).await;
    assert!(status.is_success(), "{status} {outcome}");
    assert_eq!(subsumes(app, written, "k0", "k5").await, "not-subsumed");
}

/// What the server answers after the start that read the hierarchy of both
/// chains: the imported one has its closure, the one written with `PUT` is
/// over the limit of that request and is refused, not answered wrongly.
async fn assert_rest_chain_is_refused_and_the_import_answers(
    app: &App,
    written: &str,
    imported: &str,
) {
    assert_eq!(subsumes(app, imported, "k0", "k1499").await, "subsumes");
    assert_eq!(
        select(app, imported, "is-a", "k1497").await,
        strings(&["k1497", "k1498", "k1499"])
    );
    assert_hierarchy_of_a_chain_is_refused_not_wrong(app, written, REST_CHAIN_LEN).await;
}

/// The start after an upgrade holds a code system that was written with
/// `PUT` to the closure limit of that request, and one that was imported to
/// the limit of an import: the first gets its edges and no closure, the
/// second is built, the server starts, and the next start changes nothing.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_start_holds_a_rest_written_code_system_to_the_rest_limit() {
    use helios_hts::backends::SqliteTerminologyBackend;
    use helios_hts::config::HtsConfig;
    use helios_hts::state::AppState;
    use helios_persistence::backends::sqlite::SqliteBackend;

    let (written, imported) = ("rest-chain-written-sqlite", "rest-chain-imported-sqlite");
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("hts.db");
    let open = || {
        let store = SqliteBackend::open(&path).unwrap();
        store.init_schema().unwrap();
        let backend = SqliteTerminologyBackend::new(path.to_str().unwrap()).unwrap();
        let pool = backend.pool().clone();
        let state = AppState::new(backend).with_resource_store(store);
        let router = helios_hts::server::create_app(&HtsConfig::default(), state);
        (App::Sqlite(common::TestApp::from_router(router)), pool)
    };
    let count = |pool: &r2d2::Pool<r2d2_sqlite::SqliteConnectionManager>, sql: &str, url: &str| {
        pool.get()
            .unwrap()
            .query_row(sql, [url], |row| row.get::<_, i64>(0))
            .unwrap()
    };
    let edges = "SELECT COUNT(*) FROM concept_hierarchy h JOIN code_systems s ON s.id = h.system_id
                 WHERE s.url = ?1";
    let closure = "SELECT COUNT(*) FROM concept_closure c JOIN code_systems s ON s.id = c.system_id
                   WHERE s.url = ?1";
    let refused = "SELECT COUNT(*) FROM concept_closure_refused r
                   JOIN code_systems s ON s.id = r.system_id WHERE s.url = ?1";

    let (app, pool) = open();
    store_rest_chains(&app, written, imported).await;
    {
        let conn = pool.get().unwrap();
        assert_eq!(conn.execute(DECLARE_PARENT_SQLITE, []).unwrap(), 2);
        conn.execute("DELETE FROM bootstrap_imports WHERE path = ?1", [MARKER])
            .unwrap();
    }
    drop((app, pool));

    for start in 0..2 {
        let (app, pool) = open();
        for name in [written, imported] {
            let edges = count(&pool, edges, &url(name));
            assert_eq!(edges, REST_CHAIN_LEN as i64 - 1, "{name}, start {start}");
        }
        assert_eq!(count(&pool, closure, &url(imported)), REST_CHAIN_CLOSURE);
        assert_eq!(count(&pool, refused, &url(imported)), 0);
        // What it had before, each concept within itself, and nothing more.
        assert_eq!(count(&pool, closure, &url(written)), REST_CHAIN_LEN as i64);
        assert_eq!(count(&pool, refused, &url(written)), 1);
        assert_rest_chain_is_refused_and_the_import_answers(&app, written, imported).await;
    }
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn postgres_start_holds_a_rest_written_code_system_to_the_rest_limit() {
    let (written, imported) = (
        "rest-chain-written-postgres",
        "rest-chain-imported-postgres",
    );
    let database = common::TestAppPg::isolated_database_url().await;
    let (client, connection) = tokio_postgres::connect(&database, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    async fn count(client: &tokio_postgres::Client, sql: &str, url: &str) -> i64 {
        client.query_one(sql, &[&url]).await.unwrap().get(0)
    }
    let edges = "SELECT COUNT(*) FROM concept_hierarchy h JOIN code_systems s ON s.id = h.system_id
                 WHERE s.url = $1";
    let closure = "SELECT COUNT(*) FROM concept_closure c JOIN code_systems s ON s.id = c.system_id
                   WHERE s.url = $1";
    let refused = "SELECT COUNT(*) FROM concept_closure_refused r
                   JOIN code_systems s ON s.id = r.system_id WHERE s.url = $1";

    let app = App::Postgres(common::TestAppPg::connect(&database).await);
    store_rest_chains(&app, written, imported).await;
    assert_eq!(
        client.execute(DECLARE_PARENT_POSTGRES, &[]).await.unwrap(),
        2
    );
    client
        .execute("DELETE FROM bootstrap_imports WHERE path = $1", &[&MARKER])
        .await
        .unwrap();
    drop(app);

    for start in 0..2 {
        let app = App::Postgres(common::TestAppPg::connect(&database).await);
        for name in [written, imported] {
            let edges = count(&client, edges, &url(name)).await;
            assert_eq!(edges, REST_CHAIN_LEN as i64 - 1, "{name}, start {start}");
        }
        assert_eq!(
            count(&client, closure, &url(imported)).await,
            REST_CHAIN_CLOSURE
        );
        assert_eq!(count(&client, refused, &url(imported)).await, 0);
        assert_eq!(
            count(&client, closure, &url(written)).await,
            REST_CHAIN_LEN as i64
        );
        assert_eq!(count(&client, refused, &url(written)).await, 1);
        assert_rest_chain_is_refused_and_the_import_answers(&app, written, imported).await;
    }
}

/// A code system whose hierarchy is stated in properties under another code
/// counts against the limit like any other when it is written: it is refused
/// and nothing of it is stored, as a resource and in an import.
async fn assert_writes_over_the_limit_are_refused(app: App, name: &str) {
    async fn not_stored(app: &App, name: &str) {
        let lookup = json!({"resourceType": "Parameters", "parameter": [
            {"name": "system", "valueUri": url(name)},
            {"name": "code", "valueCode": "k5"}
        ]});
        let (status, answer) = app.post_status("/CodeSystem/$lookup", lookup).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{answer}");
    }
    let refused = |status: StatusCode, outcome: &Value, what: &str| {
        let text = too_costly(status, outcome, what);
        assert!(text.contains(&url(name)), "{what}: {text}");
        assert!(text.contains(&LOW_LIMIT.to_string()), "{what}: {text}");
    };
    let resource = |length: usize| {
        let mut resource = chain_system(name, length)["resource"].clone();
        resource["id"] = json!(name);
        resource
    };

    // As a resource.
    let path = format!("/CodeSystem/{name}");
    let (status, outcome) = app.put_status(&path, resource(CHAIN_LEN)).await;
    refused(status, &outcome, "PUT");
    let (status, read) = app.get_status(&path).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{read}");
    not_stored(&app, name).await;
    let mut posted = resource(CHAIN_LEN);
    posted.as_object_mut().unwrap().remove("id");
    let (status, outcome) = app.post_status("/CodeSystem", posted).await;
    refused(status, &outcome, "POST");
    not_stored(&app, name).await;

    // In an import.
    let import = json!({"resourceType": "Bundle", "type": "collection",
        "entry": [chain_system(name, CHAIN_LEN)]});
    let (status, outcome) = app.post_status("/import", import).await;
    refused(status, &outcome, "/import");
    not_stored(&app, name).await;

    // Within the limit it is stored and answers; replacing it with one over
    // the limit is refused and keeps what was stored.
    let short = 20;
    let (status, created) = app.put_status(&path, resource(short)).await;
    assert!(status.is_success(), "{status} {created}");
    assert_eq!(subsumes(&app, name, "k0", "k19").await, "subsumes");
    let (status, outcome) = app.put_status(&path, resource(CHAIN_LEN)).await;
    refused(status, &outcome, "PUT over a stored one");
    assert_eq!(subsumes(&app, name, "k0", "k19").await, "subsumes");
    let lookup = json!({"resourceType": "Parameters", "parameter": [
        {"name": "system", "valueUri": url(name)},
        {"name": "code", "valueCode": "k50"}
    ]});
    let (status, answer) = app.post_status("/CodeSystem/$lookup", lookup).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{answer}");
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_refuses_a_write_whose_property_hierarchy_is_over_the_limit() {
    let app = App::Sqlite(common::TestApp::with_resource_store_and_closure_limit(
        LOW_LIMIT,
    ));
    assert_writes_over_the_limit_are_refused(app, "chain-write-sqlite").await;
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn postgres_refuses_a_write_whose_property_hierarchy_is_over_the_limit() {
    let database = common::TestAppPg::isolated_database_url().await;
    let (app, _backend) = common::TestAppPg::connect_with_closure_limit(&database, LOW_LIMIT).await;
    assert_writes_over_the_limit_are_refused(App::Postgres(app), "chain-write-postgres").await;
}

// ── The two stores give the same answers ────────────────────────────────────

/// Every request of the contract, asked of both stores: the answers are the
/// same, byte for byte, apart from what a server stamps on an answer.
#[cfg(all(feature = "sqlite", feature = "postgres"))]
#[tokio::test(flavor = "multi_thread")]
async fn both_stores_answer_alike() {
    let sqlite = App::Sqlite(common::TestApp::new());
    let postgres = App::Postgres(common::TestAppPg::new_isolated().await);
    load(&sqlite).await;
    load(&postgres).await;

    fn scrub(value: &mut Value) {
        match value {
            Value::Object(map) => {
                for key in ["timestamp", "identifier", "id", "meta"] {
                    map.remove(key);
                }
                map.values_mut().for_each(scrub);
            }
            Value::Array(items) => items.iter_mut().for_each(scrub),
            _ => {}
        }
    }

    let systems: [(&str, &[&str]); 7] = [
        (DAG, &DAG_CODES),
        (CHILD, &DAG_CODES),
        (MIXED, &DAG_CODES),
        (CYCLE, &["x", "y", "z", "out"]),
        (FLAT, &["one", "two"]),
        (FOLDED, &["Alpha", "Beta", "Gamma"]),
        (PART_OF, &["whole", "part"]),
    ];
    let mut requests: Vec<(String, Value)> = Vec::new();
    for (name, codes) in systems {
        for a in codes.iter().chain(&["nope"]) {
            for b in codes.iter().chain(&["nope"]) {
                requests.push(("/CodeSystem/$subsumes".into(), subsumes_request(name, a, b)));
            }
            for op in [
                "is-a",
                "descendent-of",
                "is-not-a",
                "child-of",
                "generalizes",
                "descendent-leaf",
                "in",
                "not-in",
            ] {
                requests.push((
                    "/ValueSet/$expand".into(),
                    json!({"resourceType": "Parameters", "parameter": [
                        {"name": "valueSet", "resource": filtered(name, op, a)}
                    ]}),
                ));
                for code in codes.iter() {
                    requests.push((
                        "/ValueSet/$validate-code".into(),
                        json!({"resourceType": "Parameters", "parameter": [
                            {"name": "valueSet", "resource": filtered(name, op, a)},
                            {"name": "system", "valueUri": url(name)},
                            {"name": "code", "valueCode": code}
                        ]}),
                    ));
                }
            }
            requests.push((
                "/CodeSystem/$lookup".into(),
                json!({"resourceType": "Parameters", "parameter": [
                    {"name": "system", "valueUri": url(name)},
                    {"name": "code", "valueCode": a}
                ]}),
            ));
        }
        requests.push((
            "/ValueSet/$expand".into(),
            json!({"resourceType": "Parameters", "parameter": [
                {"name": "valueSet", "resource": {
                    "resourceType": "ValueSet", "status": "active",
                    "url": format!("http://ph-4131.example/vs/{name}-all"),
                    "compose": {"include": [{"system": url(name)}]}}}
            ]}),
        ));
    }

    // The large code systems, for a handful of their codes.
    for (name, codes) in [
        (
            PADDED,
            vec!["root", "a", "c", "d", "lone", "pad0002", "nope"],
        ),
        (PADDED_FLAT, vec!["pad0002", "pad0003", "nope"]),
    ] {
        for a in &codes {
            for b in &codes {
                requests.push(("/CodeSystem/$subsumes".into(), subsumes_request(name, a, b)));
            }
            for op in [
                "is-a",
                "descendent-of",
                "is-not-a",
                "child-of",
                "generalizes",
                "descendent-leaf",
            ] {
                // Not with a text filter: the two stores rank what a search
                // finds differently, which is not about hierarchy.
                for extra in [json!([]), json!([{"name": "count", "valueInteger": 3}])] {
                    let mut parameter =
                        vec![json!({"name": "valueSet", "resource": filtered(name, op, a)})];
                    parameter.extend(extra.as_array().cloned().unwrap_or_default());
                    requests.push((
                        "/ValueSet/$expand".into(),
                        json!({"resourceType": "Parameters", "parameter": parameter}),
                    ));
                }
                for code in &codes {
                    requests.push((
                        "/ValueSet/$validate-code".into(),
                        json!({"resourceType": "Parameters", "parameter": [
                            {"name": "valueSet", "resource": filtered(name, op, a)},
                            {"name": "system", "valueUri": url(name)},
                            {"name": "code", "valueCode": code}
                        ]}),
                    ));
                }
            }
        }
    }
    // The stored value sets, by url.
    for name in [DAG, UNVERSIONED] {
        for (op, value) in STORED_FILTERS {
            requests.push((
                "/ValueSet/$expand".into(),
                json!({"resourceType": "Parameters", "parameter": [
                    {"name": "url", "valueUri": stored_url(name, op, value)}
                ]}),
            ));
            for code in DAG_CODES.iter().chain(&["nope"]) {
                requests.push((
                    "/ValueSet/$validate-code".into(),
                    validate_stored(name, op, value, code),
                ));
            }
        }
    }

    let mut differences = Vec::new();
    for (path, body) in &requests {
        let (sqlite_status, mut sqlite_answer) = sqlite.post_status(path, body.clone()).await;
        let (postgres_status, mut postgres_answer) = postgres.post_status(path, body.clone()).await;
        scrub(&mut sqlite_answer);
        scrub(&mut postgres_answer);
        if sqlite_status != postgres_status || sqlite_answer != postgres_answer {
            differences.push(format!(
                "{path} {body}\n  sqlite   {sqlite_status} {sqlite_answer}\n  postgres {postgres_status} {postgres_answer}"
            ));
        }
    }
    let shown: Vec<String> = differences
        .iter()
        .take(12)
        .map(|difference| difference.chars().take(1500).collect())
        .collect();
    assert!(
        differences.is_empty(),
        "{} of {} requests differ, the first of them:\n{}",
        differences.len(),
        requests.len(),
        shown.join("\n")
    );
}
