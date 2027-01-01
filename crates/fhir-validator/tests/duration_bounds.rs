//! Duration-relative minValue / maxValue on date / dateTime / instant (#3927).

use helios_fhir_validator::{FhirSchema, SchemaRegistry, Severity, ValidationOptions, Validator};
use serde_json::{Value, json};
use std::sync::Arc;

/// 2020-01-15T00:00:00Z
const NOW: i64 = 1_579_046_400_000;

fn duration(code: &str, value: u32) -> Value {
    json!({
        "value": value,
        "system": "http://unitsofmeasure.org",
        "code": code
    })
}

fn named(v: Value) -> FhirSchema {
    serde_json::from_value(v).expect("schema parses")
}

fn validator(resource: Value) -> Validator {
    let mut registry = SchemaRegistry::new();
    registry.insert_named("Rec", named(resource));
    registry.insert_named("code", named(json!({ "kind": "primitive-type" })));
    registry.insert_named("date", named(json!({ "kind": "primitive-type" })));
    registry.insert_named("dateTime", named(json!({ "kind": "primitive-type" })));
    Validator::new(Arc::new(registry))
}

fn errors(validator: &Validator, resource: &Value) -> Vec<String> {
    let opts = ValidationOptions {
        now_unix_ms: Some(NOW),
        ..Default::default()
    };
    validator
        .validate_sync(resource, &opts)
        .errors
        .into_iter()
        .filter(|e| e.severity == Severity::Error)
        .map(|e| serde_json::to_string(&e).unwrap())
        .collect()
}

#[test]
fn a_date_older_than_now_minus_duration_is_an_error() {
    let validator = validator(json!({
        "kind": "resource", "type": "Rec",
        "elements": {
            "resourceType": { "type": "code" },
            "birthDate": { "type": "date", "minValue": duration("d", 1) }
        }
    }));
    let too_old = errors(
        &validator,
        &json!({ "resourceType": "Rec", "birthDate": "2020-01-13" }),
    );
    assert!(
        too_old
            .iter()
            .any(|e| e.contains("minValue") && e.contains("2020-01-13")),
        "{too_old:#?}"
    );
    let on_the_bound = errors(
        &validator,
        &json!({ "resourceType": "Rec", "birthDate": "2020-01-14" }),
    );
    assert!(
        on_the_bound.iter().all(|e| !e.contains("minValue")),
        "{on_the_bound:#?}"
    );
}

#[test]
fn a_zoned_datetime_past_now_plus_duration_is_an_error() {
    let validator = validator(json!({
        "kind": "resource", "type": "Rec",
        "elements": {
            "resourceType": { "type": "code" },
            "when": { "type": "dateTime", "maxValue": duration("h", 2) }
        }
    }));
    let too_late = errors(
        &validator,
        &json!({ "resourceType": "Rec", "when": "2020-01-15T03:00:00Z" }),
    );
    assert!(
        too_late
            .iter()
            .any(|e| e.contains("maxValue") && e.contains("2020-01-15T03:00:00Z")),
        "{too_late:#?}"
    );
    let offset_on_the_bound = errors(
        &validator,
        &json!({ "resourceType": "Rec", "when": "2020-01-15T07:30:00+05:30" }),
    );
    assert!(
        offset_on_the_bound.iter().all(|e| !e.contains("maxValue")),
        "{offset_on_the_bound:#?}"
    );
}

#[test]
fn an_unzoned_datetime_is_not_compared_to_a_duration() {
    let validator = validator(json!({
        "kind": "resource", "type": "Rec",
        "elements": {
            "resourceType": { "type": "code" },
            "when": { "type": "dateTime", "maxValue": duration("h", 2) }
        }
    }));
    let unzoned = errors(
        &validator,
        &json!({ "resourceType": "Rec", "when": "2020-01-15T03:00:00" }),
    );
    assert!(
        unzoned.iter().all(|e| !e.contains("maxValue")),
        "{unzoned:#?}"
    );
}

#[test]
fn a_calendar_duration_is_not_evaluated() {
    let validator = validator(json!({
        "kind": "resource", "type": "Rec",
        "elements": {
            "resourceType": { "type": "code" },
            "birthDate": { "type": "date", "minValue": duration("a", 1) }
        }
    }));
    let ancient = errors(
        &validator,
        &json!({ "resourceType": "Rec", "birthDate": "1800-01-01" }),
    );
    assert!(
        ancient.iter().all(|e| !e.contains("minValue")),
        "{ancient:#?}"
    );
}
