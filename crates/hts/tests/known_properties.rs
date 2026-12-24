//! The built-in concept properties (`notSelectable`, `status`, `inactive`,
//! `deprecated`) in `ValueSet.compose` filters, in `expansion.property` and in
//! `$validate-code`, through the same HTTP contract on both stores (#4127).
//!
//! Run with:
//!   `cargo test -p helios-hts --features sqlite,postgres --test known_properties`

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

    async fn post(&self, path: &str, body: Value) -> Value {
        let (status, response) = self.post_status(path, body).await;
        assert_eq!(status, StatusCode::OK, "{path}: {response}");
        response
    }
}

/// Declares `notSelectable` under the local code `abstract`; the other three
/// under their standard codes.
const DECLARED: &str = "http://kp-4127.example/cs/declared";
/// Declares nothing; its concepts use the standard codes.
const UNDECLARED: &str = "http://kp-4127.example/cs/undeclared";
/// Declares `notSelectable` and `status` with uris of its own: they are not
/// the standard properties.
const OTHER_URI: &str = "http://kp-4127.example/cs/other-uri";
/// Properties of its own, one declared with a uri and one without.
const CUSTOM: &str = "http://kp-4127.example/cs/custom";

const ALL: [&str; 7] = [
    "abstract",
    "active",
    "deprecated",
    "flagged-deprecated",
    "flagged-inactive",
    "plain",
    "retired",
];

/// The concepts of the `DECLARED` and `UNDECLARED` code systems, with
/// `not_selectable` as the code of the notSelectable property.
fn concepts(not_selectable: &str) -> Value {
    json!([
        {"code": "active", "display": "Active, selectable", "property": [
            {"code": not_selectable, "valueBoolean": false},
            {"code": "status", "valueCode": "active"}
        ]},
        {"code": "abstract", "display": "Active, not selectable", "property": [
            {"code": not_selectable, "valueBoolean": true},
            {"code": "status", "valueCode": "active"}
        ]},
        {"code": "retired", "display": "Status retired", "property": [
            {"code": "status", "valueCode": "retired"}
        ]},
        {"code": "deprecated", "display": "Status deprecated", "property": [
            {"code": "status", "valueCode": "deprecated"}
        ]},
        {"code": "flagged-inactive", "display": "Inactive property, no status", "property": [
            {"code": "inactive", "valueBoolean": true}
        ]},
        {"code": "flagged-deprecated", "display": "Deprecated property, no status", "property": [
            {"code": "deprecated", "valueBoolean": true}
        ]},
        {"code": "plain", "display": "No properties"}
    ])
}

fn stored_url(name: &str) -> String {
    format!("http://kp-4127.example/vs/stored-{name}")
}

/// A stored value set with one include.
fn stored(name: &str, include: Value) -> Value {
    json!({
        "resourceType": "ValueSet", "url": stored_url(name), "version": "1.0.0",
        "status": "active", "compose": {"include": [include]}
    })
}

async fn load(app: &App) {
    let standard = |name: &str| format!("http://hl7.org/fhir/concept-properties#{name}");
    let bundle = json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": [
            {"resource": {
                "resourceType": "CodeSystem", "url": DECLARED, "version": "1.0.0",
                "status": "active", "content": "complete", "caseSensitive": true,
                "property": [
                    {"code": "abstract", "uri": standard("notSelectable"), "type": "boolean"},
                    {"code": "status", "uri": standard("status"), "type": "code"},
                    {"code": "inactive", "uri": standard("inactive"), "type": "boolean"},
                    {"code": "deprecated", "uri": standard("deprecated"), "type": "boolean"}
                ],
                "concept": concepts("abstract")
            }},
            {"resource": {
                "resourceType": "CodeSystem", "url": UNDECLARED, "version": "1.0.0",
                "status": "active", "content": "complete", "caseSensitive": true,
                "concept": concepts("notSelectable")
            }},
            {"resource": {
                "resourceType": "CodeSystem", "url": OTHER_URI, "version": "1.0.0",
                "status": "active", "content": "complete", "caseSensitive": true,
                "property": [
                    {"code": "notSelectable", "uri": "http://kp-4127.example/p#grouper",
                     "type": "boolean"},
                    {"code": "status", "uri": "http://kp-4127.example/p#workflow",
                     "type": "code"}
                ],
                "concept": [
                    {"code": "grouper", "display": "Grouper", "property": [
                        {"code": "notSelectable", "valueBoolean": true}
                    ]},
                    {"code": "parked", "display": "Parked", "property": [
                        {"code": "status", "valueCode": "retired"}
                    ]},
                    {"code": "leaf", "display": "Leaf"}
                ]
            }},
            {"resource": stored("whole", json!({"system": DECLARED}))},
            {"resource": stored("deprecated", json!({"system": DECLARED, "filter": [
                {"property": "deprecated", "op": "=", "value": "true"}]}))},
            {"resource": stored("no-status", json!({"system": DECLARED, "filter": [
                {"property": "status", "op": "exists", "value": "false"}]}))},
            {"resource": stored("active", json!({"system": DECLARED, "filter": [
                {"property": "inactive", "op": "not-in", "value": "true"}]}))},
            {"resource": {
                "resourceType": "CodeSystem", "url": CUSTOM, "version": "1.0.0",
                "status": "active", "content": "complete", "caseSensitive": true,
                "property": [
                    {"code": "colour", "uri": "http://kp-4127.example/p#colour", "type": "code"},
                    {"code": "mass", "type": "integer"}
                ],
                "concept": [
                    {"code": "apple", "display": "Apple", "property": [
                        {"code": "colour", "valueCode": "red"},
                        {"code": "mass", "valueInteger": 150}
                    ]},
                    {"code": "pear", "display": "Pear", "property": [
                        {"code": "colour", "valueCode": "green"}
                    ]},
                    {"code": "stone", "display": "Stone"}
                ]
            }}
        ]
    });
    let (status, imported) = app.post_status("/import", bundle).await;
    assert!(
        status == StatusCode::OK || status == StatusCode::MULTI_STATUS,
        "import: {status} {imported}"
    );
    assert_eq!(imported["code_systems"], 4, "{imported}");
    assert_eq!(imported["value_sets"], 4, "{imported}");
}

fn filtered(system: &str, property: &str, op: &str, value: &str) -> Value {
    json!({
        "resourceType": "ValueSet",
        "url": format!("http://kp-4127.example/vs/{property}-{op}-{value}"),
        "status": "active",
        "compose": {"include": [{
            "system": system,
            "filter": [{"property": property, "op": op, "value": value}],
        }]},
    })
}

async fn expand(app: &App, value_set: Value, extra: Value) -> Value {
    let mut parameter = vec![json!({"name": "valueSet", "resource": value_set})];
    parameter.extend(extra.as_array().cloned().unwrap_or_default());
    app.post(
        "/ValueSet/$expand",
        json!({"resourceType": "Parameters", "parameter": parameter}),
    )
    .await
}

fn contains(body: &Value) -> Vec<&Value> {
    body["expansion"]["contains"]
        .as_array()
        .into_iter()
        .flatten()
        .collect()
}

fn codes_of(body: &Value) -> Vec<String> {
    let mut codes: Vec<String> = contains(body)
        .iter()
        .filter_map(|e| e["code"].as_str().map(str::to_string))
        .collect();
    codes.sort();
    codes
}

fn entry<'a>(body: &'a Value, code: &str) -> &'a Value {
    contains(body)
        .into_iter()
        .find(|e| e["code"] == code)
        .unwrap_or_else(|| panic!("{code} not in {body}"))
}

const R5_EXTENSIONS: &str = "http://hl7.org/fhir/5.0/StructureDefinition/extension-ValueSet.";

/// The parts of the property entries of `holder`: the R5 `property` array, or
/// in an R4 answer the `<element>` extensions that stand for it. Each entry
/// is returned as `(part name, value)` pairs.
fn property_entries(holder: &Value, element: &str) -> Vec<Vec<(String, Value)>> {
    let value_of = |object: &Value| {
        object
            .as_object()
            .into_iter()
            .flatten()
            .find(|(key, _)| key.starts_with("value"))
            .map(|(_, value)| value.clone())
            .unwrap_or(Value::Null)
    };
    let native = holder["property"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| {
            vec![
                ("code".to_string(), p["code"].clone()),
                ("uri".to_string(), p["uri"].clone()),
                ("value".to_string(), value_of(p)),
            ]
        });
    let url = format!("{R5_EXTENSIONS}{element}");
    let extensions = holder["extension"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| e["url"] == url.as_str())
        .map(|e| {
            e["extension"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|part| {
                    (
                        part["url"].as_str().unwrap_or_default().to_string(),
                        value_of(part),
                    )
                })
                .collect::<Vec<_>>()
        });
    native.chain(extensions).collect()
}

fn part(entry: &[(String, Value)], name: &str) -> String {
    match entry.iter().find(|(key, _)| key == name).map(|(_, v)| v) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

/// The `(code, value)` pairs of the properties of a `contains` entry, sorted.
fn properties_of(entry: &Value) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = property_entries(entry, "expansion.contains.property")
        .iter()
        .map(|p| (part(p, "code"), part(p, "value")))
        .collect();
    pairs.sort();
    pairs
}

/// The `(code, uri)` pairs the expansion declares, sorted.
fn declared_of(body: &Value) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> =
        property_entries(&body["expansion"], "expansion.property")
            .iter()
            .map(|p| (part(p, "code"), part(p, "uri")))
            .collect();
    pairs.sort();
    pairs
}

fn without(left_out: &[&str]) -> Vec<&'static str> {
    ALL.into_iter().filter(|c| !left_out.contains(c)).collect()
}

/// Every operator on every built-in property, on a code system that declares
/// them (one under a local code) and on one that declares nothing. The
/// expectations are the rules of the tx-ecosystem IG: `notSelectable` and
/// `status` have a value only when stated or implied, `inactive` and
/// `deprecated` always have one, and a concept without a value is selected
/// only by `not-in` and by `exists = false`.
async fn assert_filters(app: &App) {
    let cases: Vec<(&str, &str, &str, Vec<&str>)> = vec![
        ("notSelectable", "=", "true", vec!["abstract"]),
        ("notSelectable", "=", "false", vec!["active"]),
        (
            "notSelectable",
            "in",
            "false,true",
            vec!["abstract", "active"],
        ),
        ("notSelectable", "not-in", "true", without(&["abstract"])),
        (
            "notSelectable",
            "exists",
            "true",
            vec!["abstract", "active"],
        ),
        (
            "notSelectable",
            "exists",
            "false",
            without(&["abstract", "active"]),
        ),
        ("status", "=", "retired", vec!["retired"]),
        ("status", "=", "inactive", vec!["flagged-inactive"]),
        (
            "status",
            "=",
            "deprecated",
            vec!["deprecated", "flagged-deprecated"],
        ),
        (
            "status",
            "in",
            "active,deprecated",
            vec!["abstract", "active", "deprecated", "flagged-deprecated"],
        ),
        (
            "status",
            "not-in",
            "active",
            without(&["abstract", "active"]),
        ),
        ("status", "exists", "true", without(&["plain"])),
        ("status", "exists", "false", vec!["plain"]),
        ("inactive", "=", "true", vec!["flagged-inactive", "retired"]),
        (
            "inactive",
            "=",
            "false",
            without(&["flagged-inactive", "retired"]),
        ),
        // Values are case-sensitive.
        ("inactive", "=", "TRUE", vec![]),
        ("inactive", "in", "true,false", without(&[])),
        (
            "inactive",
            "not-in",
            "true",
            without(&["flagged-inactive", "retired"]),
        ),
        ("inactive", "exists", "true", without(&[])),
        ("inactive", "exists", "false", vec![]),
        (
            "deprecated",
            "=",
            "true",
            vec!["deprecated", "flagged-deprecated"],
        ),
        ("deprecated", "in", "true,false", without(&[])),
        (
            "deprecated",
            "not-in",
            "true",
            without(&["deprecated", "flagged-deprecated"]),
        ),
        ("deprecated", "exists", "true", without(&[])),
        ("deprecated", "exists", "false", vec![]),
    ];
    for system in [DECLARED, UNDECLARED] {
        for (property, op, value, expected) in &cases {
            let body = expand(app, filtered(system, property, op, value), json!([])).await;
            assert_eq!(
                codes_of(&body),
                *expected,
                "{system}: {property} {op} {value}"
            );
            // The same filter after one that selects every concept: it then
            // narrows candidates instead of selecting from the code system.
            let mut second = filtered(system, property, op, value);
            second["compose"]["include"][0]["filter"] = json!([
                {"property": "inactive", "op": "exists", "value": "true"},
                {"property": property, "op": op, "value": value}
            ]);
            let body = expand(app, second, json!([])).await;
            assert_eq!(
                codes_of(&body),
                *expected,
                "{system}: after another filter, {property} {op} {value}"
            );
        }
    }
}

/// `$validate-code` agrees with `$expand` about a filtered value set.
async fn assert_validate_agrees_with_expand(app: &App) {
    let cases = [
        ("notSelectable", "exists", "false"),
        ("status", "exists", "false"),
        ("status", "not-in", "active"),
        ("inactive", "not-in", "true"),
        ("deprecated", "=", "true"),
        ("deprecated", "not-in", "true"),
    ];
    for (property, op, value) in cases {
        let value_set = filtered(DECLARED, property, op, value);
        let expanded = codes_of(&expand(app, value_set.clone(), json!([])).await);
        for code in ALL {
            let body = app
                .post(
                    "/ValueSet/$validate-code",
                    json!({"resourceType": "Parameters", "parameter": [
                        {"name": "valueSet", "resource": value_set},
                        {"name": "system", "valueUri": DECLARED},
                        {"name": "code", "valueCode": code},
                        {"name": "abstract", "valueBoolean": true}
                    ]}),
                )
                .await;
            assert_eq!(
                parameter(&body, "result")["valueBoolean"],
                json!(expanded.iter().any(|c| c == code)),
                "{property} {op} {value}, code {code}: {body}"
            );
        }
    }
}

fn parameter<'a>(body: &'a Value, name: &str) -> &'a Value {
    body["parameter"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|p| p["name"] == name)
        .unwrap_or(&Value::Null)
}

fn issues_with<'a>(body: &'a Value, message_id: &str) -> Vec<&'a Value> {
    parameter(body, "issues")["resource"]["issue"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|issue| {
            issue["extension"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|e| e["valueString"] == message_id)
        })
        .collect()
}

/// A property declared with a uri of its own is not the standard one: a
/// filter on it compares the stored values, and it does not make a concept
/// abstract or inactive in the expansion.
async fn assert_other_uri_is_another_property(app: &App) {
    let body = expand(
        app,
        filtered(OTHER_URI, "notSelectable", "=", "true"),
        json!([]),
    )
    .await;
    assert_eq!(codes_of(&body), ["grouper"]);
    assert!(entry(&body, "grouper").get("abstract").is_none(), "{body}");

    // The literal property: `leaf` has no value, so `exists = false` finds
    // it, where the standard `inactive`-like rules would not apply.
    let body = expand(
        app,
        filtered(OTHER_URI, "status", "exists", "false"),
        json!([]),
    )
    .await;
    assert_eq!(codes_of(&body), ["grouper", "leaf"]);

    let body = expand(
        app,
        json!({"resourceType": "ValueSet", "status": "active",
               "compose": {"include": [{"system": OTHER_URI}]}}),
        json!([]),
    )
    .await;
    assert_eq!(codes_of(&body), ["grouper", "leaf", "parked"]);
    for code in ["grouper", "leaf", "parked"] {
        let e = entry(&body, code);
        assert!(e.get("abstract").is_none(), "{code}: {body}");
    }
}

/// `exists` on a property of the code system's own.
async fn assert_exists_on_own_property(app: &App) {
    let body = expand(app, filtered(CUSTOM, "mass", "exists", "true"), json!([])).await;
    assert_eq!(codes_of(&body), ["apple"]);
    let body = expand(app, filtered(CUSTOM, "mass", "exists", "false"), json!([])).await;
    assert_eq!(codes_of(&body), ["pear", "stone"]);
    let body = expand(app, filtered(CUSTOM, "colour", "exists", "true"), json!([])).await;
    assert_eq!(codes_of(&body), ["apple", "pear"]);

    let (status, body) = app
        .post_status(
            "/ValueSet/$expand",
            json!({"resourceType": "Parameters", "parameter": [
                {"name": "valueSet", "resource": filtered(CUSTOM, "colour", "exists", "maybe")}
            ]}),
        )
        .await;
    assert!(status.is_client_error(), "{status}: {body}");
}

/// A code that is not active carries its `status` in the expansion, stated or
/// implied, and the expansion declares the property; nothing else is returned
/// or declared unless it is asked for.
async fn assert_status_in_expansion(app: &App) {
    let whole = json!({"resourceType": "ValueSet", "status": "active",
                       "compose": {"include": [{"system": DECLARED}]}});
    let body = expand(app, whole.clone(), json!([])).await;
    assert_eq!(codes_of(&body), ALL);
    let status = |value: &str| vec![("status".to_string(), value.to_string())];
    assert_eq!(properties_of(entry(&body, "retired")), status("retired"));
    assert_eq!(
        properties_of(entry(&body, "deprecated")),
        status("deprecated")
    );
    assert_eq!(
        properties_of(entry(&body, "flagged-inactive")),
        status("inactive")
    );
    assert_eq!(
        properties_of(entry(&body, "flagged-deprecated")),
        status("deprecated")
    );
    for code in ["active", "abstract", "plain"] {
        assert!(
            properties_of(entry(&body, code)).is_empty(),
            "{code}: {body}"
        );
    }
    assert_eq!(entry(&body, "abstract")["abstract"], true, "{body}");
    assert_eq!(entry(&body, "retired")["inactive"], true, "{body}");
    assert_eq!(entry(&body, "flagged-inactive")["inactive"], true, "{body}");
    assert!(
        entry(&body, "deprecated").get("inactive").is_none(),
        "{body}"
    );
    assert_eq!(
        declared_of(&body),
        [(
            "status".to_string(),
            "http://hl7.org/fhir/concept-properties#status".to_string()
        )]
    );

    // Nothing to report: no declaration.
    let body = expand(
        app,
        filtered(DECLARED, "status", "exists", "false"),
        json!([]),
    )
    .await;
    assert_eq!(codes_of(&body), ["plain"]);
    assert!(declared_of(&body).is_empty(), "{body}");

    // Asked for: the active codes carry it too.
    let body = expand(
        app,
        whole,
        json!([{"name": "property", "valueString": "status"}]),
    )
    .await;
    assert_eq!(properties_of(entry(&body, "active")), status("active"));
    assert!(properties_of(entry(&body, "plain")).is_empty(), "{body}");
}

/// The `property` request parameter and `ValueSet.compose.property`, as a
/// list and as the `*` wildcard.
async fn assert_requested_properties(app: &App) {
    let whole = |compose_extra: Value| {
        let mut compose = json!({"include": [{"system": CUSTOM}]});
        if let (Some(target), Some(extra)) = (compose.as_object_mut(), compose_extra.as_object()) {
            target.extend(extra.clone());
        }
        json!({"resourceType": "ValueSet", "status": "active", "compose": compose})
    };
    let colour = (
        "colour".to_string(),
        "http://kp-4127.example/p#colour".to_string(),
    );
    let mass = ("mass".to_string(), String::new());

    // Not asked for: no properties, no declarations.
    let body = expand(app, whole(json!({})), json!([])).await;
    assert_eq!(codes_of(&body), ["apple", "pear", "stone"]);
    assert!(declared_of(&body).is_empty(), "{body}");
    assert!(properties_of(entry(&body, "apple")).is_empty(), "{body}");

    // One by name, plus one the code system does not have: the unknown one
    // is neither returned nor declared.
    let body = expand(
        app,
        whole(json!({})),
        json!([
            {"name": "property", "valueString": "colour"},
            {"name": "property", "valueString": "no-such-property"}
        ]),
    )
    .await;
    assert_eq!(
        properties_of(entry(&body, "apple")),
        [("colour".to_string(), "red".to_string())]
    );
    assert_eq!(declared_of(&body), std::slice::from_ref(&colour));

    // The wildcard: everything the concepts have.
    let everything = [
        ("colour".to_string(), "red".to_string()),
        ("mass".to_string(), "150".to_string()),
    ];
    let body = expand(
        app,
        whole(json!({})),
        json!([{"name": "property", "valueString": "*"}]),
    )
    .await;
    assert_eq!(properties_of(entry(&body, "apple")), everything);
    assert_eq!(
        properties_of(entry(&body, "pear")),
        [("colour".to_string(), "green".to_string())]
    );
    assert!(properties_of(entry(&body, "stone")).is_empty(), "{body}");
    assert_eq!(declared_of(&body), [colour.clone(), mass.clone()]);

    // The value set asks: the R5 element, and its R4 extension.
    let extension = |values: &[&str]| {
        json!({"extension": values.iter().map(|v| json!({
            "url": "http://hl7.org/fhir/5.0/StructureDefinition/extension-ValueSet.compose.property",
            "valueString": v
        })).collect::<Vec<_>>()})
    };
    for compose_extra in [
        json!({"property": ["colour", "mass"]}),
        json!({"property": ["*"]}),
        extension(&["colour", "mass"]),
        extension(&["*"]),
    ] {
        let body = expand(app, whole(compose_extra.clone()), json!([])).await;
        assert_eq!(
            properties_of(entry(&body, "apple")),
            everything,
            "{compose_extra}: {body}"
        );
        assert_eq!(
            declared_of(&body),
            [colour.clone(), mass.clone()],
            "{compose_extra}: {body}"
        );
    }
}

/// `$validate-code` on a deprecated code: valid, with a warning and the
/// `status` parameter, whether the code system says so with `status` or with
/// the `deprecated` flag, and whether or not the code is in the value set.
async fn assert_deprecated_validation(app: &App) {
    let validate = |value_set: &'static str, code: &'static str| async move {
        app.post(
            "/ValueSet/$validate-code",
            json!({"resourceType": "Parameters", "parameter": [
                {"name": "url", "valueUri": stored_url(value_set)},
                {"name": "system", "valueUri": DECLARED},
                {"name": "code", "valueCode": code}
            ]}),
        )
        .await
    };
    for code in ["deprecated", "flagged-deprecated"] {
        let body = validate("deprecated", code).await;
        assert_eq!(parameter(&body, "result")["valueBoolean"], true, "{body}");
        assert_eq!(
            parameter(&body, "status")["valueCode"],
            "deprecated",
            "{body}"
        );
        assert!(parameter(&body, "inactive").is_null(), "{body}");
        let warnings = issues_with(&body, "DEPRECATED_CONCEPT_FOUND");
        assert_eq!(warnings.len(), 1, "{body}");
        assert_eq!(warnings[0]["severity"], "warning", "{body}");
        let text = warnings[0]["details"]["text"].as_str().unwrap_or_default();
        assert!(text.contains(code) && text.contains("deprecated"), "{body}");
        assert_eq!(parameter(&body, "message")["valueString"], text, "{body}");

        let body = validate("no-status", code).await;
        assert_eq!(parameter(&body, "result")["valueBoolean"], false, "{body}");
        assert_eq!(
            parameter(&body, "status")["valueCode"],
            "deprecated",
            "{body}"
        );
        assert_eq!(
            issues_with(&body, "DEPRECATED_CONCEPT_FOUND").len(),
            1,
            "{body}"
        );
    }
    for code in ["active", "plain", "retired", "flagged-inactive"] {
        let body = validate("whole", code).await;
        assert_eq!(
            parameter(&body, "result")["valueBoolean"],
            true,
            "{code}: {body}"
        );
        assert!(
            issues_with(&body, "DEPRECATED_CONCEPT_FOUND").is_empty(),
            "{code}: {body}"
        );
    }

    // An inactive code a filter leaves out: reported on the `code` parameter.
    for code in ["flagged-inactive", "retired"] {
        let body = validate("active", code).await;
        assert_eq!(parameter(&body, "result")["valueBoolean"], false, "{body}");
        let warnings = issues_with(&body, "INACTIVE_CONCEPT_FOUND");
        assert_eq!(warnings.len(), 1, "{body}");
        assert_eq!(warnings[0]["expression"], json!(["code"]), "{body}");
    }
    let body = validate("active", "deprecated").await;
    assert_eq!(parameter(&body, "result")["valueBoolean"], true, "{body}");
    assert!(
        issues_with(&body, "INACTIVE_CONCEPT_FOUND").is_empty(),
        "{body}"
    );
}

/// A CodeableConcept with an inactive coding: the warning names that coding
/// by its index, whichever coding the answer is about.
async fn assert_inactive_coding_is_named(app: &App) {
    for (codes, answer, inactive_idx) in [
        (["active", "flagged-inactive"], "active", 1),
        (["flagged-inactive", "active"], "flagged-inactive", 0),
    ] {
        let body = app
            .post(
                "/ValueSet/$validate-code",
                json!({"resourceType": "Parameters", "parameter": [
                    {"name": "url", "valueUri": stored_url("whole")},
                    {"name": "codeableConcept", "valueCodeableConcept": {"coding": [
                        {"system": DECLARED, "code": codes[0]},
                        {"system": DECLARED, "code": codes[1]}
                    ]}}
                ]}),
            )
            .await;
        assert_eq!(parameter(&body, "result")["valueBoolean"], true, "{body}");
        assert_eq!(parameter(&body, "code")["valueCode"], answer, "{body}");
        assert_eq!(
            parameter(&body, "inactive")["valueBoolean"] == true,
            answer == "flagged-inactive",
            "{body}"
        );
        let warnings = issues_with(&body, "INACTIVE_CONCEPT_FOUND");
        assert_eq!(warnings.len(), 1, "{body}");
        let path = json!([format!("CodeableConcept.coding[{inactive_idx}]")]);
        assert_eq!(warnings[0]["expression"], path, "{body}");
        assert_eq!(warnings[0]["location"], path, "{body}");
        let text = warnings[0]["details"]["text"].as_str().unwrap_or_default();
        assert!(text.contains("flagged-inactive"), "{body}");
        assert_eq!(parameter(&body, "message")["valueString"], text, "{body}");
    }
}

async fn assert_contract(app: App) {
    load(&app).await;
    assert_filters(&app).await;
    assert_validate_agrees_with_expand(&app).await;
    assert_other_uri_is_another_property(&app).await;
    assert_exists_on_own_property(&app).await;
    assert_status_in_expansion(&app).await;
    assert_requested_properties(&app).await;
    assert_deprecated_validation(&app).await;
    assert_inactive_coding_is_named(&app).await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_known_properties() {
    assert_contract(App::Sqlite(common::TestApp::new())).await;
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn postgres_known_properties() {
    assert_contract(App::Postgres(common::TestAppPg::new_isolated().await)).await;
}
