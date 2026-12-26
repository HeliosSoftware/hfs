#![cfg(feature = "R4")]

use helios_fhirpath::error::FhirPathError;
use helios_fhirpath::handlers::{
    MAX_VALIDATED_EXPRESSION_BYTES, evaluate_fhirpath, evaluate_fhirpath_r4,
};
use helios_fhirpath::models::FhirPathParameters;

fn request(expression: &str, validate: bool) -> FhirPathParameters {
    serde_json::from_value(serde_json::json!({
        "resourceType": "Parameters",
        "parameter": [
            { "name": "expression", "valueString": expression },
            { "name": "validate", "valueBoolean": validate },
            { "name": "resource", "resource": {
                "resourceType": "Patient", "name": [{ "family": "Chalmers" }]
            } }
        ]
    }))
    .unwrap()
}

fn chained(bytes: usize) -> String {
    format!("'{}'{}", "a".repeat(bytes), ".toString()".repeat(20))
}

async fn outcomes(expression: &str, validate: bool) -> [Result<(), FhirPathError>; 2] {
    [
        evaluate_fhirpath(None, axum::Json(request(expression, validate)))
            .await
            .map(|_| ()),
        evaluate_fhirpath_r4(None, axum::Json(request(expression, validate)))
            .await
            .map(|_| ()),
    ]
}

#[tokio::test]
async fn validate_refuses_an_expression_past_its_length_limit() {
    let long = chained(MAX_VALIDATED_EXPRESSION_BYTES);
    for outcome in outcomes(&long, true).await {
        match outcome {
            Err(FhirPathError::InvalidInput(message)) => {
                assert!(message.contains("validate parameter"), "{message}")
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn a_long_expression_is_still_evaluated_without_validate() {
    let long = chained(MAX_VALIDATED_EXPRESSION_BYTES);
    for outcome in outcomes(&long, false).await {
        assert!(outcome.is_ok(), "{outcome:?}");
    }
}

#[tokio::test]
async fn validate_analyses_an_expression_within_the_limit() {
    for outcome in outcomes(&chained(1_000), true).await {
        assert!(outcome.is_ok(), "{outcome:?}");
    }
}
