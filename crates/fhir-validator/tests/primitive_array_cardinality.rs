//! Issue #3971: `min`/`max` on a primitive array count every position that
//! has a value or an `_element` sidecar item with content. Extra sidecar
//! positions beyond the value array are elements.

use helios_fhir::FhirVersion;
use helios_fhir_validator::converter::convert;
use helios_fhir_validator::packs::core_registry;
use helios_fhir_validator::{
    CompositeResolver, ErrorKind, FhirSchema, SchemaRegistry, ValidationOptions, Validator,
};
use serde_json::{Value, json};
use std::sync::Arc;

const GIVEN_BOUNDS: &str = "http://example.org/StructureDefinition/given-bounds";

fn profile(url: &str, elements: Vec<Value>) -> Value {
    json!({
        "resourceType": "StructureDefinition",
        "url": url,
        "name": "Probe",
        "status": "active",
        "kind": "resource",
        "abstract": false,
        "type": "Patient",
        "baseDefinition": "http://hl7.org/fhir/StructureDefinition/Patient",
        "derivation": "constraint",
        "differential": { "element": elements }
    })
}

fn converted(sd: &Value) -> FhirSchema {
    let conversion = convert(sd).expect("profile converts");
    assert!(conversion.warnings.is_empty(), "{:?}", conversion.warnings);
    conversion.schema
}

fn validator(schema: FhirSchema) -> Validator {
    let mut overlay = SchemaRegistry::new();
    assert!(overlay.insert(schema));
    Validator::new(Arc::new(CompositeResolver::new(vec![
        Arc::new(overlay),
        core_registry(FhirVersion::R4),
    ])))
}

fn errors(
    validator: &Validator,
    profile: &str,
    resource: Value,
) -> Vec<(ErrorKind, String, String)> {
    let options = ValidationOptions {
        profiles: vec![profile.to_string()],
        use_meta_profiles: false,
        ..Default::default()
    };
    validator
        .validate_sync(&resource, &options)
        .errors
        .into_iter()
        .map(|e| (e.kind, e.path, e.message))
        .collect()
}

fn given_bounds() -> Validator {
    validator(converted(&profile(
        GIVEN_BOUNDS,
        vec![
            json!({ "id": "Patient", "path": "Patient" }),
            json!({ "id": "Patient.name", "path": "Patient.name" }),
            json!({
                "id": "Patient.name.given",
                "path": "Patient.name.given",
                "min": 2,
                "max": "3"
            }),
        ],
    )))
}

fn patient_with_given(name: Value) -> Value {
    json!({ "resourceType": "Patient", "name": [name] })
}

fn absent_reason() -> Value {
    json!({
        "extension": [{
            "url": "http://hl7.org/fhir/StructureDefinition/data-absent-reason",
            "valueCode": "unknown"
        }]
    })
}

fn cardinality_at(
    found: &[(ErrorKind, String, String)],
    kind: ErrorKind,
) -> Vec<&(ErrorKind, String, String)> {
    found
        .iter()
        .filter(|(k, path, _)| *k == kind && path == "Patient.name.0.given")
        .collect()
}

#[test]
fn extra_sidecar_positions_count_toward_max() {
    let validator = given_bounds();
    let found = errors(
        &validator,
        GIVEN_BOUNDS,
        patient_with_given(json!({
            "given": ["a", "b", "c"],
            "_given": [null, null, null, absent_reason()]
        })),
    );
    let max = cardinality_at(&found, ErrorKind::Max);
    assert_eq!(max.len(), 1, "{found:?}");
    assert_eq!(max[0].2, "expected 3 < 4");
}

#[test]
fn a_sidecar_item_fills_min_when_the_value_array_is_short() {
    let validator = given_bounds();
    let found = errors(
        &validator,
        GIVEN_BOUNDS,
        patient_with_given(json!({
            "given": ["a"],
            "_given": [null, absent_reason()]
        })),
    );
    assert!(
        cardinality_at(&found, ErrorKind::Min).is_empty(),
        "{found:?}"
    );
    assert!(
        cardinality_at(&found, ErrorKind::Max).is_empty(),
        "{found:?}"
    );
}

/// #3973: a sidecar item without content is not an element, so it neither
/// fills `min` nor exceeds `max`.
#[test]
fn sidecar_items_without_content_do_not_count() {
    let validator = given_bounds();
    for empty in [json!({}), json!({ "extension": [] })] {
        let short = errors(
            &validator,
            GIVEN_BOUNDS,
            patient_with_given(json!({ "given": ["a"], "_given": [null, empty] })),
        );
        let min = cardinality_at(&short, ErrorKind::Min);
        assert_eq!(min.len(), 1, "{short:?}");
        assert_eq!(min[0].2, "expected 2 > 1");

        let full = errors(
            &validator,
            GIVEN_BOUNDS,
            patient_with_given(json!({
                "given": ["a", "b", "c"],
                "_given": [null, null, null, empty]
            })),
        );
        assert!(cardinality_at(&full, ErrorKind::Max).is_empty(), "{full:?}");
    }
}

#[test]
fn value_only_and_sidecar_only_arrays_keep_their_counts() {
    let validator = given_bounds();

    let value_ok = errors(
        &validator,
        GIVEN_BOUNDS,
        patient_with_given(json!({ "given": ["a", "b"] })),
    );
    assert!(
        cardinality_at(&value_ok, ErrorKind::Min).is_empty()
            && cardinality_at(&value_ok, ErrorKind::Max).is_empty(),
        "{value_ok:?}"
    );

    let sidecar_ok = errors(
        &validator,
        GIVEN_BOUNDS,
        patient_with_given(json!({ "_given": [absent_reason(), absent_reason()] })),
    );
    assert!(
        cardinality_at(&sidecar_ok, ErrorKind::Min).is_empty()
            && cardinality_at(&sidecar_ok, ErrorKind::Max).is_empty(),
        "{sidecar_ok:?}"
    );

    let value_short = errors(
        &validator,
        GIVEN_BOUNDS,
        patient_with_given(json!({ "given": ["a"] })),
    );
    let min = cardinality_at(&value_short, ErrorKind::Min);
    assert_eq!(min.len(), 1, "{value_short:?}");
    assert_eq!(min[0].2, "expected 2 > 1");

    let sidecar_short = errors(
        &validator,
        GIVEN_BOUNDS,
        patient_with_given(json!({ "_given": [absent_reason()] })),
    );
    let min = cardinality_at(&sidecar_short, ErrorKind::Min);
    assert_eq!(min.len(), 1, "{sidecar_short:?}");
    assert_eq!(min[0].2, "expected 2 > 1");

    let value_long = errors(
        &validator,
        GIVEN_BOUNDS,
        patient_with_given(json!({ "given": ["a", "b", "c", "d"] })),
    );
    let max = cardinality_at(&value_long, ErrorKind::Max);
    assert_eq!(max.len(), 1, "{value_long:?}");
    assert_eq!(max[0].2, "expected 3 < 4");

    let sidecar_long = errors(
        &validator,
        GIVEN_BOUNDS,
        patient_with_given(json!({
            "_given": [absent_reason(), absent_reason(), absent_reason(), absent_reason()]
        })),
    );
    let max = cardinality_at(&sidecar_long, ErrorKind::Max);
    assert_eq!(max.len(), 1, "{sidecar_long:?}");
    assert_eq!(max[0].2, "expected 3 < 4");
}
