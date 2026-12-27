//! Issue #3972: a choice with one value branch and one sidecar-only
//! primitive branch is reported. A primitive branch that exists only as
//! its `_element` sidecar is an occurrence of that branch.

use helios_fhir::FhirVersion;
use helios_fhir_validator::packs::core_registry;
use helios_fhir_validator::{ErrorKind, ValidationOptions, Validator};
use serde_json::{Value, json};

fn validator() -> Validator {
    Validator::new(core_registry(FhirVersion::R4))
}

fn errors(resource: Value) -> Vec<(ErrorKind, String, String)> {
    validator()
        .validate_sync(&resource, &ValidationOptions::default())
        .errors
        .into_iter()
        .map(|e| (e.kind, e.path, e.message))
        .collect()
}

fn choice_errors(found: &[(ErrorKind, String, String)]) -> Vec<&(ErrorKind, String, String)> {
    found
        .iter()
        .filter(|(kind, _, _)| *kind == ErrorKind::Choice)
        .collect()
}

fn absent_reason() -> Value {
    json!({
        "extension": [{
            "url": "http://hl7.org/fhir/StructureDefinition/data-absent-reason",
            "valueCode": "unknown"
        }]
    })
}

fn observation(extra: Value) -> Value {
    let mut resource = json!({
        "resourceType": "Observation",
        "status": "final",
        "code": { "text": "x" }
    });
    for (key, value) in extra.as_object().expect("extra object") {
        resource[key] = value.clone();
    }
    resource
}

#[test]
fn a_value_branch_and_a_sidecar_only_primitive_branch_are_a_choice() {
    let found = errors(observation(json!({
        "valueInteger": 1,
        "_valueString": absent_reason()
    })));
    let choice = choice_errors(&found);
    assert_eq!(choice.len(), 1, "{found:?}");
    assert_eq!(choice[0].1, "Observation.value");
    assert_eq!(
        choice[0].2,
        "only one choice for value allowed, but multiple found: valueInteger, valueString"
    );
}

#[test]
fn a_sidecar_before_the_value_branch_still_names_both_in_document_order() {
    let found = errors(observation(json!({
        "_valueString": absent_reason(),
        "valueInteger": 1
    })));
    let choice = choice_errors(&found);
    assert_eq!(choice.len(), 1, "{found:?}");
    assert_eq!(
        choice[0].2,
        "only one choice for value allowed, but multiple found: valueString, valueInteger"
    );
}

#[test]
fn a_value_branch_with_its_own_sidecar_is_not_a_choice() {
    let found = errors(observation(json!({
        "valueString": "ok",
        "_valueString": absent_reason()
    })));
    assert!(choice_errors(&found).is_empty(), "{found:?}");
}

#[test]
fn a_sidecar_only_primitive_branch_alone_is_not_a_choice() {
    let found = errors(observation(json!({
        "_valueString": absent_reason()
    })));
    assert!(choice_errors(&found).is_empty(), "{found:?}");
}

#[test]
fn two_sidecar_only_primitive_branches_are_a_choice() {
    let found = errors(observation(json!({
        "_valueInteger": absent_reason(),
        "_valueString": absent_reason()
    })));
    let choice = choice_errors(&found);
    assert_eq!(choice.len(), 1, "{found:?}");
    assert_eq!(choice[0].1, "Observation.value");
    assert_eq!(
        choice[0].2,
        "only one choice for value allowed, but multiple found: valueInteger, valueString"
    );
}

#[test]
fn a_null_sidecar_is_not_a_choice_branch() {
    let found = errors(observation(json!({
        "valueInteger": 1,
        "_valueString": null
    })));
    assert!(choice_errors(&found).is_empty(), "{found:?}");
}

#[test]
fn two_value_branches_still_report_a_choice() {
    let found = errors(observation(json!({
        "valueInteger": 1,
        "valueString": "x"
    })));
    let choice = choice_errors(&found);
    assert_eq!(choice.len(), 1, "{found:?}");
    assert_eq!(
        choice[0].2,
        "only one choice for value allowed, but multiple found: valueInteger, valueString"
    );
}
