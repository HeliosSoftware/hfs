//! Over-long or non-primitive scalar operation parameters are refused with `400` before any
//! cache key, SQL parameter or error message is built from them.

#![cfg(feature = "sqlite")]

mod common;

use axum::http::StatusCode;
use common::{TestApp, bundles};
use helios_hts::operations::params::{MAX_SCALAR_PARAM_BYTES, MAX_VCL_URL_BYTES};
use serde_json::{Value, json};

fn too_long() -> String {
    "x".repeat(MAX_SCALAR_PARAM_BYTES + 1)
}

fn parameters(parameter: Value) -> String {
    json!({"resourceType": "Parameters", "parameter": parameter}).to_string()
}

fn assert_refused(status: StatusCode, body: &Value, param: &str, context: &str) {
    assert_eq!(status, StatusCode::BAD_REQUEST, "{context}: {body}");
    assert_eq!(body["resourceType"], "OperationOutcome", "{context}");
    let text = body["issue"][0]["details"]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(
        text.contains(&format!("'{param}'")),
        "{context}: the outcome must name the parameter, got {text:?}"
    );
    assert!(
        text.len() < 200,
        "{context}: the outcome must not echo the value"
    );
}

async fn seeded_app() -> TestApp {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::r4_bundle()).await;
    app
}

#[tokio::test]
async fn each_operation_refuses_an_over_long_scalar_in_a_post_body() {
    let app = seeded_app().await;
    let cases: Vec<(&str, &str, Value)> = vec![
        (
            "/CodeSystem/$lookup",
            "code",
            json!([
                {"name": "system", "valueUri": bundles::ANATOMY_CS_URL},
                {"name": "code", "valueCode": too_long()}
            ]),
        ),
        (
            "/CodeSystem/$lookup",
            "property",
            json!([
                {"name": "system", "valueUri": bundles::ANATOMY_CS_URL},
                {"name": "code", "valueCode": "arm"},
                {"name": "property", "valueCode": too_long()}
            ]),
        ),
        (
            "/CodeSystem/$validate-code",
            "display",
            json!([
                {"name": "url", "valueUri": bundles::ANATOMY_CS_URL},
                {"name": "code", "valueCode": "arm"},
                {"name": "display", "valueString": too_long()}
            ]),
        ),
        (
            "/ValueSet/$validate-code",
            "url",
            json!([
                {"name": "url", "valueUri": too_long()},
                {"name": "system", "valueUri": bundles::ANATOMY_CS_URL},
                {"name": "code", "valueCode": "arm"}
            ]),
        ),
        (
            "/ValueSet/$validate-code",
            "coding",
            json!([
                {"name": "url", "valueUri": bundles::LIMBS_VS_URL},
                {"name": "coding", "valueCoding": {
                    "system": bundles::ANATOMY_CS_URL,
                    "code": "arm",
                    "version": too_long()
                }}
            ]),
        ),
        (
            "/ValueSet/$expand",
            "filter",
            json!([
                {"name": "url", "valueUri": bundles::LIMBS_VS_URL},
                {"name": "filter", "valueString": too_long()}
            ]),
        ),
        (
            "/ValueSet/$expand",
            "displayLanguage",
            json!([
                {"name": "url", "valueUri": bundles::LIMBS_VS_URL},
                {"name": "displayLanguage", "valueCode": too_long()}
            ]),
        ),
        (
            "/CodeSystem/$subsumes",
            "codeA",
            json!([
                {"name": "system", "valueUri": bundles::ANATOMY_CS_URL},
                {"name": "codeA", "valueCode": too_long()},
                {"name": "codeB", "valueCode": "arm"}
            ]),
        ),
        (
            "/ConceptMap/$translate",
            "system",
            json!([
                {"name": "url", "valueUri": bundles::CM_URL_R4},
                {"name": "system", "valueUri": too_long()},
                {"name": "code", "valueCode": "arm"}
            ]),
        ),
        (
            "/ConceptMap/$closure",
            "name",
            json!([{"name": "name", "valueString": too_long()}]),
        ),
        (
            "/$closure",
            "name",
            json!([{"name": "name", "valueString": too_long()}]),
        ),
        (
            "/ConceptMap/$closure",
            "concept",
            json!([
                {"name": "name", "valueString": "limit-test"},
                {"name": "concept", "valueCoding": {
                    "system": bundles::ANATOMY_CS_URL,
                    "code": too_long()
                }}
            ]),
        ),
    ];

    for (path, param, parameter) in cases {
        let (status, body) = app.post_fhir(path, parameters(parameter)).await;
        assert_refused(status, &body, param, &format!("POST {path} ({param})"));
    }
}

#[tokio::test]
async fn each_operation_refuses_an_array_or_object_under_a_non_string_primitive_key() {
    // #3995: each string is under the limit, but the value used as text is not.
    let app = seeded_app().await;
    let chunk = "x".repeat(MAX_SCALAR_PARAM_BYTES);
    let chunks = json!([chunk.clone(), chunk.clone(), chunk]);
    let cases: Vec<(&str, &str, Value)> = vec![
        (
            "/ValueSet/$expand",
            "filter",
            json!([
                {"name": "url", "valueUri": bundles::LIMBS_VS_URL},
                {"name": "filter", "valueInteger": chunks}
            ]),
        ),
        (
            "/ValueSet/$expand",
            "count",
            json!([
                {"name": "url", "valueUri": bundles::LIMBS_VS_URL},
                {"name": "count", "valueDecimal": {"a": "b"}}
            ]),
        ),
        (
            "/CodeSystem/$lookup",
            "code",
            json!([
                {"name": "system", "valueUri": bundles::ANATOMY_CS_URL},
                {"name": "code", "valueBoolean": ["arm"]}
            ]),
        ),
        (
            "/ValueSet/$validate-code",
            "coding",
            json!([
                {"name": "url", "valueUri": bundles::LIMBS_VS_URL},
                {"name": "coding", "part": [
                    {"name": "system", "valueUri": bundles::ANATOMY_CS_URL},
                    {"name": "code", "valueInteger": ["arm"]}
                ]}
            ]),
        ),
        (
            "/ConceptMap/$translate",
            "code",
            json!([
                {"name": "url", "valueUri": bundles::CM_URL_R4},
                {"name": "system", "valueUri": bundles::ANATOMY_CS_URL},
                {"name": "code", "valueInteger": ["arm"]}
            ]),
        ),
    ];

    for (path, param, parameter) in cases {
        let (status, body) = app.post_fhir(path, parameters(parameter)).await;
        assert_refused(status, &body, param, &format!("POST {path} ({param})"));
    }
}

#[tokio::test]
async fn expand_reads_a_string_under_a_non_string_primitive_key() {
    let app = seeded_app().await;
    let expand = async |extra: Value| {
        let url = json!({"name": "url", "valueUri": bundles::LIMBS_VS_URL});
        let (status, body) = app
            .post_fhir("/ValueSet/$expand", parameters(json!([url, extra])))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let contains = body["expansion"]["contains"].as_array().cloned();
        contains
            .unwrap_or_default()
            .iter()
            .map(|c| c["code"].as_str().unwrap_or_default().to_string())
            .collect::<Vec<_>>()
    };

    // `null` carries no value, so this is the unfiltered expansion.
    let all = expand(json!({"name": "filter", "valueInteger": null})).await;
    assert!(all.len() > 1, "{all:?}");
    let filtered = expand(json!({"name": "filter", "valueInteger": "arm"})).await;
    assert_eq!(filtered, ["arm"]);
    let paged = expand(json!({"name": "count", "valueInteger": "1"})).await;
    assert_eq!(paged.len(), 1, "{paged:?}");
}

#[tokio::test]
async fn expand_refuses_an_over_long_number() {
    let app = seeded_app().await;
    let digits = "1".repeat(MAX_SCALAR_PARAM_BYTES + 1);
    for key in ["valueInteger", "valueDecimal"] {
        // Raw text: `json!` cannot build a number this long.
        let body = format!(
            r#"{{"resourceType": "Parameters", "parameter": [
                {{"name": "url", "valueUri": "{}"}},
                {{"name": "filter", "{key}": {digits}}}
            ]}}"#,
            bundles::LIMBS_VS_URL
        );
        let (status, body) = app.post_fhir("/ValueSet/$expand", body).await;
        assert_refused(status, &body, "filter", key);
    }
}

#[tokio::test]
async fn query_string_parameters_are_refused_too() {
    let app = seeded_app().await;
    let long = too_long();
    let cases = [
        (
            format!("/CodeSystem/$lookup?system=http://hts.test/anatomy&code={long}"),
            "code",
        ),
        (
            format!("/CodeSystem/$validate-code?url=http://hts.test/anatomy&code={long}"),
            "code",
        ),
        (
            format!("/ValueSet/$validate-code?url={long}&code=arm"),
            "url",
        ),
        (format!("/ValueSet/$expand?url={long}"), "url"),
        (
            format!("/CodeSystem/$subsumes?system=http://hts.test/anatomy&codeA=arm&codeB={long}"),
            "codeB",
        ),
        (
            format!("/ConceptMap/$translate?system=http://hts.test/anatomy&code={long}"),
            "code",
        ),
    ];

    for (path, param) in cases {
        let (status, body) = app.get_fhir(&path).await;
        let context = format!("GET {}", path.split('?').next().unwrap_or_default());
        assert_refused(status, &body, param, &context);
    }
}

#[tokio::test]
async fn instance_level_operations_are_refused_too() {
    let app = seeded_app().await;

    let (status, body) = app
        .post_fhir(
            "/CodeSystem/anatomy/$lookup",
            parameters(json!([{"name": "code", "valueCode": too_long()}])),
        )
        .await;
    assert_refused(status, &body, "code", "POST /CodeSystem/{id}/$lookup");

    let path = format!("/ValueSet/limbs/$expand?filter={}", too_long());
    let (status, body) = app.get_fhir(&path).await;
    assert_refused(status, &body, "filter", "GET /ValueSet/{id}/$expand");

    let (status, body) = app
        .post_fhir(
            "/ConceptMap/anatomy-r4/$translate",
            parameters(json!([
                {"name": "system", "valueUri": bundles::ANATOMY_CS_URL},
                {"name": "code", "valueCode": too_long()}
            ])),
        )
        .await;
    assert_refused(status, &body, "code", "POST /ConceptMap/{id}/$translate");
}

#[tokio::test]
async fn an_over_long_parameter_name_is_refused() {
    let app = seeded_app().await;
    let (status, body) = app
        .post_fhir(
            "/CodeSystem/$lookup",
            parameters(json!([
                {"name": "system", "valueUri": bundles::ANATOMY_CS_URL},
                {"name": "code", "valueCode": "arm"},
                {"name": too_long(), "valueString": "a"}
            ])),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["resourceType"], "OperationOutcome");
}

#[tokio::test]
async fn a_value_at_the_limit_is_not_refused_for_its_length() {
    let app = seeded_app().await;
    let (status, body) = app
        .post_fhir(
            "/CodeSystem/$lookup",
            parameters(json!([
                {"name": "system", "valueUri": bundles::ANATOMY_CS_URL},
                {"name": "code", "valueCode": "x".repeat(MAX_SCALAR_PARAM_BYTES)}
            ])),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn inline_resources_are_exempt() {
    let app = seeded_app().await;
    let (status, body) = app
        .post_fhir(
            "/ValueSet/$expand",
            parameters(json!([{
                "name": "valueSet",
                "resource": {
                    "resourceType": "ValueSet",
                    "url": "http://hts.test/vs/long-description",
                    "status": "active",
                    "description": too_long(),
                    "compose": {"include": [{"system": bundles::ANATOMY_CS_URL}]}
                }
            }])),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["resourceType"], "ValueSet");

    let (status, body) = app
        .post_fhir(
            "/ValueSet/$validate-code",
            parameters(json!([
                {"name": "system", "valueUri": bundles::ANATOMY_CS_URL},
                {"name": "code", "valueCode": "arm"},
                {
                    "name": "valueSet",
                    "resource": {
                        "resourceType": "ValueSet",
                        "url": "http://hts.test/vs/long-description",
                        "status": "active",
                        "description": too_long(),
                        "compose": {"include": [{"system": bundles::ANATOMY_CS_URL}]}
                    }
                }
            ])),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["resourceType"], "Parameters");
}

#[tokio::test]
async fn batch_validate_refuses_a_top_level_scalar_and_reports_an_item_scalar() {
    let app = seeded_app().await;

    let (status, body) = app
        .post_fhir(
            "/ValueSet/$batch-validate-code",
            parameters(json!([{"name": "url", "valueUri": too_long()}])),
        )
        .await;
    assert_refused(status, &body, "url", "POST /ValueSet/$batch-validate-code");

    let (status, body) = app
        .post_fhir(
            "/ValueSet/$batch-validate-code",
            parameters(json!([
                {"name": "url", "valueUri": bundles::LIMBS_VS_URL},
                {"name": "validation", "resource": {
                    "resourceType": "Parameters",
                    "parameter": [
                        {"name": "system", "valueUri": bundles::ANATOMY_CS_URL},
                        {"name": "code", "valueCode": too_long()}
                    ]
                }}
            ])),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let item = &body["parameter"][0]["resource"];
    assert_eq!(item["resourceType"], "OperationOutcome", "{body}");
    assert_eq!(item["issue"][0]["code"], "invalid", "{body}");

    let (status, body) = app
        .post_fhir(
            "/ValueSet/$batch-validate-code",
            parameters(json!([
                {"name": "url", "valueUri": bundles::LIMBS_VS_URL},
                {"name": "validation", "resource": {
                    "resourceType": "Parameters",
                    "parameter": [
                        {"name": "system", "valueUri": bundles::ANATOMY_CS_URL},
                        {"name": "code", "valueCode": "arm"},
                        {"name": "display", "valueInteger": ["a"]}
                    ]
                }}
            ])),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let item = &body["parameter"][0]["resource"];
    assert_eq!(item["resourceType"], "OperationOutcome", "{body}");
    let text = item["issue"][0]["details"]["text"].as_str();
    assert!(text.is_some_and(|t| t.contains("'display'")), "{body}");
}

/// A VCL implicit value set URL whose expression is `terms` copies of
/// `(anatomy)arm`, percent-encoded.
fn vcl_url(terms: usize) -> String {
    let expression = vec![format!("({})arm", bundles::ANATOMY_CS_URL); terms].join(",");
    let encoded: String = expression
        .bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'.' | b'-' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect();
    format!("http://fhir.org/VCL?v1={encoded}")
}

#[tokio::test]
async fn a_vcl_url_longer_than_the_scalar_limit_is_still_evaluated() {
    let app = seeded_app().await;
    // About 58 KiB of expression: under the VCL parser's 64 KiB limit, far
    // over the scalar limit once percent-encoded.
    let url = vcl_url(2000);
    assert!(url.len() > 10 * MAX_SCALAR_PARAM_BYTES && url.len() <= MAX_VCL_URL_BYTES);

    let (status, body) = app
        .post_fhir(
            "/ValueSet/$expand",
            parameters(json!([{"name": "url", "valueUri": url}])),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["expansion"]["contains"][0]["code"], "arm", "{body}");

    let (status, body) = app
        .post_fhir(
            "/ValueSet/$validate-code",
            parameters(json!([
                {"name": "url", "valueUri": url},
                {"name": "system", "valueUri": bundles::ANATOMY_CS_URL},
                {"name": "code", "valueCode": "arm"}
            ])),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let result = body["parameter"]
        .as_array()
        .and_then(|p| p.iter().find(|p| p["name"] == "result"));
    assert_eq!(
        result.map(|p| &p["valueBoolean"]),
        Some(&json!(true)),
        "{body}"
    );

    let (status, body) = app
        .post_fhir(
            "/ValueSet/$batch-validate-code",
            parameters(json!([
                {"name": "url", "valueUri": url},
                {"name": "validation", "resource": {
                    "resourceType": "Parameters",
                    "parameter": [
                        {"name": "system", "valueUri": bundles::ANATOMY_CS_URL},
                        {"name": "code", "valueCode": "arm"}
                    ]
                }}
            ])),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["parameter"][0]["resource"]["resourceType"], "Parameters",
        "{body}"
    );
}

#[tokio::test]
async fn the_vcl_url_exemption_is_bounded_and_covers_nothing_else() {
    let app = seeded_app().await;
    let prefix = "http://fhir.org/VCL?v1=";

    // Longer than any percent-encoded expression the VCL parser would accept.
    let too_long_vcl = format!("{prefix}{}", "a".repeat(MAX_VCL_URL_BYTES));
    let (status, body) = app
        .post_fhir(
            "/ValueSet/$expand",
            parameters(json!([{"name": "url", "valueUri": too_long_vcl}])),
        )
        .await;
    assert_refused(status, &body, "url", "POST /ValueSet/$expand (VCL url)");

    // Another parameter of a VCL request keeps the scalar limit.
    let (status, body) = app
        .post_fhir(
            "/ValueSet/$expand",
            parameters(json!([
                {"name": "url", "valueUri": vcl_url(300)},
                {"name": "filter", "valueString": too_long()}
            ])),
        )
        .await;
    assert_refused(status, &body, "filter", "POST /ValueSet/$expand (filter)");

    // The operations that do not take a VCL URL keep the scalar limit for it.
    let (status, body) = app
        .post_fhir(
            "/CodeSystem/$validate-code",
            parameters(json!([
                {"name": "url", "valueUri": vcl_url(300)},
                {"name": "code", "valueCode": "arm"}
            ])),
        )
        .await;
    assert_refused(status, &body, "url", "POST /CodeSystem/$validate-code");
}
