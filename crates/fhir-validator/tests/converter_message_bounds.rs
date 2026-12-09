//! A conversion error or warning stays short however much text the
//! StructureDefinition supplies: callers log these messages, so one stored
//! profile must not be able to write a log line as large as its request body.

use helios_fhir_validator::converter::{MAX_MESSAGE_CHARS, convert};
use serde_json::{Value, json};

const HUGE: usize = 1_000_000;

/// The longest rendering of a conversion error: the fixed prefix, the bounded
/// detail and the cut marker.
const MAX_ERROR_CHARS: usize = "malformed StructureDefinition: ".len() + MAX_MESSAGE_CHARS + 3;

fn profile(element: Value) -> Value {
    json!({
        "resourceType": "StructureDefinition",
        "url": "https://example.invalid/StructureDefinition/bounded",
        "name": "Bounded",
        "kind": "resource",
        "type": "Patient",
        "derivation": "constraint",
        "baseDefinition": "http://hl7.org/fhir/StructureDefinition/Patient",
        "differential": { "element": [
            { "id": "Patient", "path": "Patient" },
            element
        ]}
    })
}

fn error_of(element: Value) -> String {
    convert(&profile(element))
        .expect_err("conversion is refused")
        .to_string()
}

#[test]
fn a_malformed_slice_segment_is_not_echoed_whole() {
    let id = format!("Patient.{}:", "x".repeat(HUGE));
    let error = error_of(json!({ "id": id, "path": "Patient.x", "min": 0, "max": "1" }));
    assert!(error.contains("malformed slice segment"), "{error}");
    assert!(
        error.chars().count() <= MAX_ERROR_CHARS,
        "{} characters",
        error.chars().count()
    );
}

#[test]
fn a_value_serde_rejects_is_not_echoed_whole() {
    let error = error_of(json!({
        "id": "Patient.active",
        "path": "Patient.active",
        "min": "x".repeat(HUGE),
        "max": "1"
    }));
    assert!(
        error.starts_with("malformed StructureDefinition: element: "),
        "{}",
        &error[..80]
    );
    assert!(
        error.chars().count() <= MAX_ERROR_CHARS,
        "{} characters",
        error.chars().count()
    );
}

#[test]
fn a_message_of_multi_byte_text_is_cut_on_a_character_boundary() {
    let id = format!("Patient.{}:", "é".repeat(HUGE));
    let segment = error_of(json!({ "id": id, "path": "Patient.x", "min": 0, "max": "1" }));
    assert!(segment.contains("malformed slice segment"));
    assert!(segment.chars().count() <= MAX_ERROR_CHARS);

    let value = error_of(json!({
        "id": "Patient.active",
        "path": "Patient.active",
        "min": "é".repeat(HUGE),
        "max": "1"
    }));
    assert!(value.chars().count() <= MAX_ERROR_CHARS);
    assert!(value.ends_with("..."));
}

#[test]
fn a_warning_that_quotes_the_profile_is_bounded() {
    let path = format!("Patient.{}", "x".repeat(HUGE));
    let conversion = convert(&profile(json!({
        "path": path,
        "min": 0,
        "max": "1",
        "type": [{ "code": "string" }, { "code": "integer" }]
    })))
    .expect("conversion");
    assert!(!conversion.warnings.is_empty());
    for warning in &conversion.warnings {
        assert!(
            warning.chars().count() <= MAX_MESSAGE_CHARS + 3,
            "{} characters",
            warning.chars().count()
        );
    }
}

#[test]
fn a_short_message_is_left_as_it_is() {
    let error = error_of(json!({ "id": "Patient.name:", "path": "Patient.name" }));
    assert_eq!(
        error,
        "malformed StructureDefinition: element id 'Patient.name:': \
         malformed slice segment 'name:'"
    );

    let conversion = convert(&profile(json!({
        "path": "Patient.weird",
        "min": 0,
        "max": "1",
        "type": [{ "code": "string" }, { "code": "integer" }]
    })))
    .expect("conversion");
    assert!(
        conversion
            .warnings
            .iter()
            .any(|w| w == "Patient.weird: multiple types without [x]; using the first"),
        "{:?}",
        conversion.warnings
    );
}
