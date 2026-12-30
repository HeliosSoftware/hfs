//! Core `string` / `markdown` values longer than 1,048,576 characters are
//! structural errors. The primitive converter does not carry `string.value`'s
//! `maxLength`, so this lives next to the integer-range checks (#3927).
//! `HFS_MAX_BODY_SIZE` defaults to 128 MiB, so a request can carry such a
//! string; the engine still rejects it.
#![cfg(feature = "R4")]

use helios_fhir::FhirVersion;
use helios_fhir_validator::{Severity, ValidationOptions, Validator, packs};
use serde_json::json;

const STRING_MAX_CHARS: usize = 1_048_576;

fn structural_errors(resource: &serde_json::Value) -> Vec<String> {
    let validator = Validator::new(packs::core_registry(FhirVersion::R4));
    validator
        .validate_sync(resource, &ValidationOptions::default())
        .errors
        .into_iter()
        .filter(|e| e.severity == Severity::Error)
        .map(|e| serde_json::to_string(&e).unwrap())
        .collect()
}

#[test]
fn a_string_over_the_core_cap_is_an_error() {
    let family = "a".repeat(STRING_MAX_CHARS + 1);
    let errors = structural_errors(&json!({
        "resourceType": "Patient",
        "name": [{ "family": family }]
    }));
    assert!(
        errors
            .iter()
            .any(|e| e.contains("string length 1048577 exceeds 1048576 characters")),
        "{errors:#?}"
    );
}

#[test]
fn a_string_at_the_core_cap_is_accepted() {
    let family = "a".repeat(STRING_MAX_CHARS);
    let errors = structural_errors(&json!({
        "resourceType": "Patient",
        "name": [{ "family": family }]
    }));
    assert!(
        errors
            .iter()
            .all(|e| !e.contains("exceeds 1048576 characters")),
        "{errors:#?}"
    );
}

/// R5/R6: the cap is 1,048,576 *characters*, not UTF-8 bytes. A string whose
/// bytes exceed 1 MiB but whose character count does not must pass.
#[test]
fn a_multibyte_string_under_the_character_cap_is_accepted() {
    // U+20AC is three UTF-8 bytes. 400_000 of them is 1.2 MiB of bytes and
    // well under 1,048,576 characters.
    let family = "€".repeat(400_000);
    assert!(family.len() > STRING_MAX_CHARS);
    assert!(family.chars().count() < STRING_MAX_CHARS);
    let errors = structural_errors(&json!({
        "resourceType": "Patient",
        "name": [{ "family": family }]
    }));
    assert!(
        errors
            .iter()
            .all(|e| !e.contains("exceeds 1048576 characters")),
        "{errors:#?}"
    );
}

#[test]
fn a_markdown_over_the_core_cap_is_an_error() {
    let text = "a".repeat(STRING_MAX_CHARS + 1);
    let errors = structural_errors(&json!({
        "resourceType": "Observation",
        "status": "final",
        "code": { "text": "c" },
        "note": [{ "text": text }]
    }));
    assert!(
        errors
            .iter()
            .any(|e| e.contains("markdown length 1048577 exceeds 1048576 characters")),
        "{errors:#?}"
    );
}
