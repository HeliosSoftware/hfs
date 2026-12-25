//! Issue #3973: FHIR JSON forbids empty objects and empty arrays, and an
//! empty `_element` sidecar must not satisfy a required primitive. The
//! structural pass reports these without the FHIRPath constraint pass.

use helios_fhir::FhirVersion;
use helios_fhir_validator::packs::core_registry;
use helios_fhir_validator::{ErrorKind, ValidationOptions, Validator};
use serde_json::{Value, json};

fn errors(resource: Value) -> Vec<(ErrorKind, String, String)> {
    Validator::new(core_registry(FhirVersion::R4))
        .validate_sync(&resource, &ValidationOptions::default())
        .errors
        .into_iter()
        .map(|e| (e.kind, e.path, e.message))
        .collect()
}

fn has(found: &[(ErrorKind, String, String)], kind: ErrorKind, path: &str, message: &str) -> bool {
    found
        .iter()
        .any(|(k, p, m)| *k == kind && p == path && m == message)
}

#[test]
fn empty_code_object_is_a_structural_error() {
    let found = errors(json!({
        "resourceType": "Observation",
        "status": "final",
        "code": {}
    }));
    assert!(
        has(
            &found,
            ErrorKind::EmptyObject,
            "Observation.code",
            "object must have some content"
        ),
        "{found:?}"
    );
}

#[test]
fn empty_coding_array_is_a_structural_error() {
    let found = errors(json!({
        "resourceType": "Observation",
        "status": "final",
        "code": { "text": "x", "coding": [] }
    }));
    assert!(
        has(
            &found,
            ErrorKind::EmptyArray,
            "Observation.code.coding",
            "array must not be empty"
        ),
        "{found:?}"
    );
}

#[test]
fn empty_status_sidecar_is_a_structural_error() {
    let found = errors(json!({
        "resourceType": "Observation",
        "status": "final",
        "code": { "text": "x" },
        "_status": {}
    }));
    assert!(
        has(
            &found,
            ErrorKind::EmptyObject,
            "Observation._status",
            "object must have some content"
        ),
        "{found:?}"
    );
}

#[test]
fn empty_sidecar_does_not_satisfy_required_status() {
    let found = errors(json!({
        "resourceType": "Observation",
        "code": { "text": "x" },
        "_status": {}
    }));
    assert!(
        has(
            &found,
            ErrorKind::Required,
            "Observation.status",
            "status is required"
        ),
        "{found:?}"
    );
    assert!(
        has(
            &found,
            ErrorKind::EmptyObject,
            "Observation._status",
            "object must have some content"
        ),
        "{found:?}"
    );
}

#[test]
fn empty_extension_array_on_sidecar_is_a_structural_error() {
    let found = errors(json!({
        "resourceType": "Observation",
        "code": { "text": "x" },
        "_status": { "extension": [] }
    }));
    assert!(
        has(
            &found,
            ErrorKind::EmptyArray,
            "Observation._status.extension",
            "array must not be empty"
        ),
        "{found:?}"
    );
    assert!(
        has(
            &found,
            ErrorKind::Required,
            "Observation.status",
            "status is required"
        ),
        "{found:?}"
    );
}

/// An empty container is reported once: no type, shape or unknown-element
/// finding is added to it, and an unknown key is only unknown.
#[test]
fn an_empty_container_is_reported_once() {
    for (resource, kind, path) in [
        (
            json!({ "resourceType": "Patient", "gender": {} }),
            ErrorKind::EmptyObject,
            "Patient.gender",
        ),
        (
            json!({ "resourceType": "Patient", "gender": [] }),
            ErrorKind::EmptyArray,
            "Patient.gender",
        ),
        (
            json!({ "resourceType": "Patient", "name": {} }),
            ErrorKind::EmptyObject,
            "Patient.name",
        ),
        (
            json!({ "resourceType": "Patient", "name": [{ "_given": [{}] }] }),
            ErrorKind::EmptyObject,
            "Patient.name.0._given.0",
        ),
        (
            json!({
                "resourceType": "Bundle",
                "type": "collection",
                "entry": [{ "resource": {} }]
            }),
            ErrorKind::EmptyObject,
            "Bundle.entry.0.resource",
        ),
        (
            json!({ "resourceType": "Patient", "bogus": {} }),
            ErrorKind::UnknownElement,
            "Patient.bogus",
        ),
        (
            json!({ "resourceType": "Patient", "_name": [] }),
            ErrorKind::UnknownElement,
            "Patient._name",
        ),
    ] {
        let found: Vec<_> = errors(resource.clone())
            .into_iter()
            .map(|(kind, path, _)| (kind, path))
            .collect();
        assert_eq!(found, [(kind, path.to_string())], "{resource}");
    }
}

/// `ele-1` says the same thing as the structural error, so it is not
/// evaluated on an empty object.
#[cfg(feature = "fhirpath")]
#[tokio::test]
async fn an_empty_object_is_not_reported_again_by_ele_1() {
    use helios_fhir_validator::EffectHandlers;
    use helios_fhir_validator::fhirpath_effects::FhirPathConstraintEvaluator;

    let validator = Validator::new(core_registry(FhirVersion::R4));
    let evaluator = FhirPathConstraintEvaluator::new();
    let suppress = ["dom-6".to_string()];
    let handlers = EffectHandlers {
        constraints: Some(&evaluator),
        suppress_constraints: &suppress,
        ..Default::default()
    };
    for (resource, path) in [
        (
            json!({ "resourceType": "Observation", "status": "final", "code": {} }),
            "Observation.code",
        ),
        (
            json!({ "resourceType": "Patient", "name": [{}] }),
            "Patient.name.0",
        ),
    ] {
        let found: Vec<_> = validator
            .validate(
                &resource,
                FhirVersion::R4,
                &ValidationOptions::default(),
                &handlers,
            )
            .await
            .into_iter()
            .map(|e| (e.kind, e.path))
            .collect();
        assert_eq!(
            found,
            [(ErrorKind::EmptyObject, path.to_string())],
            "{resource}"
        );
    }
}

#[test]
fn a_non_empty_sidecar_still_satisfies_required_status() {
    let found = errors(json!({
        "resourceType": "Observation",
        "code": { "text": "x" },
        "_status": {
            "extension": [{
                "url": "http://hl7.org/fhir/StructureDefinition/data-absent-reason",
                "valueCode": "unknown"
            }]
        }
    }));
    assert!(
        !found.iter().any(|(kind, path, _)| {
            *kind == ErrorKind::Required && path == "Observation.status"
        }),
        "{found:?}"
    );
    assert!(
        !found
            .iter()
            .any(|(kind, _, _)| matches!(kind, ErrorKind::EmptyObject | ErrorKind::EmptyArray)),
        "{found:?}"
    );
}

#[test]
fn a_valid_observation_stays_clean() {
    let found = errors(json!({
        "resourceType": "Observation",
        "status": "final",
        "code": { "text": "x" }
    }));
    assert!(found.is_empty(), "{found:?}");
}
