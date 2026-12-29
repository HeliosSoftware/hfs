//! Issue #3404: an item that matches more than one slice of one slicing is
//! reported as such. The validator used to apply both slices' schemas and
//! report each slice's `fixed` values against the other, with nothing saying
//! the item matched twice.
//!
//! A reslice also matches its parent. That pair is one membership, not two.

use helios_fhir::FhirVersion;
use helios_fhir_validator::converter::convert;
use helios_fhir_validator::packs::core_registry;
use helios_fhir_validator::{
    CompositeResolver, ErrorKind, FhirSchema, SchemaRegistry, SchemaResolver, ValidationError,
    ValidationOptions, Validator,
};
use serde_json::{Value, json};
use std::sync::Arc;

const CATEGORY: &str = "http://example.org/StructureDefinition/two-category-slices";
const IDENTIFIER: &str = "http://example.org/StructureDefinition/resliced-identifier";
const SYSTEM: &str = "http://example.org/cs";

/// Observation.category sliced by coding.code and coding.system. Slice A
/// fixes code `a`, slice B fixes code `b`, both 1..1.
fn two_category_slices() -> Value {
    json!({
        "resourceType": "StructureDefinition",
        "url": CATEGORY,
        "name": "TwoCategorySlices",
        "status": "active",
        "kind": "resource",
        "abstract": false,
        "type": "Observation",
        "baseDefinition": "http://hl7.org/fhir/StructureDefinition/Observation",
        "derivation": "constraint",
        "differential": { "element": [
            { "path": "Observation" },
            { "id": "Observation.category", "path": "Observation.category",
              "slicing": { "discriminator": [
                  { "type": "value", "path": "coding.code" },
                  { "type": "value", "path": "coding.system" }
              ], "rules": "open" } },
            { "id": "Observation.category:A", "path": "Observation.category",
              "sliceName": "A", "min": 1, "max": "1" },
            { "id": "Observation.category:A.coding.code", "path": "Observation.category.coding.code",
              "fixedCode": "a" },
            { "id": "Observation.category:A.coding.system", "path": "Observation.category.coding.system",
              "fixedUri": SYSTEM },
            { "id": "Observation.category:B", "path": "Observation.category",
              "sliceName": "B", "min": 1, "max": "1" },
            { "id": "Observation.category:B.coding.code", "path": "Observation.category.coding.code",
              "fixedCode": "b" },
            { "id": "Observation.category:B.coding.system", "path": "Observation.category.coding.system",
              "fixedUri": SYSTEM }
        ] }
    })
}

/// Patient.identifier sliced by system, with `mrn` resliced by use.
///
/// Written as a schema: a StructureDefinition reslice needs its own nested
/// slicing, and the converter builds every slice match from the element's
/// discriminators. The schema states the child matches directly.
fn resliced_identifier(children: Value) -> FhirSchema {
    let mut slices = json!({
        "mrn": {
            "match": { "type": "pattern", "value": { "system": "http://example.org/mrn" } },
            "min": 1,
            "max": 2
        }
    });
    for (name, slice) in children.as_object().expect("children") {
        slices[name] = slice.clone();
    }
    serde_json::from_value(json!({
        "url": IDENTIFIER,
        "name": "ReslicedIdentifier",
        "kind": "resource",
        "type": "Patient",
        "derivation": "constraint",
        "base": "Patient",
        "elements": {
            "identifier": {
                "slicing": { "rules": "open", "slices": slices }
            }
        }
    }))
    .expect("profile schema")
}

fn resolver_schema(schema: FhirSchema) -> Arc<dyn SchemaResolver> {
    let mut overlay = SchemaRegistry::new();
    assert!(overlay.insert(schema));
    Arc::new(CompositeResolver::new(vec![
        Arc::new(overlay),
        core_registry(FhirVersion::R4),
    ]))
}

fn resolver(sd: &Value) -> Arc<dyn SchemaResolver> {
    let conversion = convert(sd).expect("conversion");
    resolver_schema(conversion.schema)
}

fn validate(sd: &Value, profile: &str, resource: &Value) -> Vec<ValidationError> {
    validate_with(resolver(sd), profile, resource)
}

fn validate_with(
    resolver: Arc<dyn SchemaResolver>,
    profile: &str,
    resource: &Value,
) -> Vec<ValidationError> {
    let opts = ValidationOptions {
        profiles: vec![profile.to_string()],
        ..Default::default()
    };
    Validator::new(resolver)
        .validate_sync(resource, &opts)
        .errors
}

fn observation(categories: Vec<Value>) -> Value {
    json!({
        "resourceType": "Observation",
        "status": "final",
        "code": { "text": "x" },
        "category": categories
    })
}

fn category(codes: &[&str]) -> Value {
    let coding: Vec<Value> = codes
        .iter()
        .map(|code| json!({ "system": SYSTEM, "code": code }))
        .collect();
    json!({ "coding": coding })
}

fn ambiguous(errors: &[ValidationError]) -> Vec<&ValidationError> {
    errors
        .iter()
        .filter(|e| e.kind == ErrorKind::SliceAmbiguous)
        .collect()
}

#[test]
fn one_item_matching_two_slices_is_reported_once_and_names_them() {
    let errors = validate(
        &two_category_slices(),
        CATEGORY,
        &observation(vec![category(&["a", "b"])]),
    );
    let found = ambiguous(&errors);
    assert_eq!(found.len(), 1, "{errors:?}");
    assert_eq!(found[0].path, "Observation.category.0");
    assert_eq!(
        found[0].message,
        "item matches more than one slice: 'A', 'B'"
    );
    assert!(
        errors.iter().all(|e| e.kind != ErrorKind::FixedValue),
        "the cross-slice fixed errors are not reported: {errors:?}"
    );
    // The item still counts toward both slices, so neither min fails.
    assert!(
        errors.iter().all(|e| e.kind != ErrorKind::SliceCardinality),
        "{errors:?}"
    );
}

#[test]
fn the_same_codings_in_two_items_are_not_ambiguous() {
    let errors = validate(
        &two_category_slices(),
        CATEGORY,
        &observation(vec![category(&["a"]), category(&["b"])]),
    );
    assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn a_reslice_and_its_parent_are_one_match() {
    let schema = resliced_identifier(json!({
        "mrn/primary": {
            "reslice": "mrn",
            "match": { "type": "pattern", "value": { "use": "official" } },
            "min": 1,
            "max": 1
        }
    }));
    let errors = validate_with(
        resolver_schema(schema),
        IDENTIFIER,
        &json!({
            "resourceType": "Patient",
            "identifier": [{
                "system": "http://example.org/mrn",
                "value": "1",
                "use": "official"
            }]
        }),
    );
    assert!(ambiguous(&errors).is_empty(), "{errors:?}");
    assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn two_reslices_of_one_parent_are_ambiguous() {
    // Both children match on the same `use`, so one identifier matches the
    // parent and both children.
    let child = json!({
        "reslice": "mrn",
        "match": { "type": "pattern", "value": { "use": "official" } }
    });
    let schema = resliced_identifier(json!({
        "mrn/primary": child.clone(),
        "mrn/secondary": child
    }));
    let errors = validate_with(
        resolver_schema(schema),
        IDENTIFIER,
        &json!({
            "resourceType": "Patient",
            "identifier": [{
                "system": "http://example.org/mrn",
                "value": "1",
                "use": "official"
            }]
        }),
    );
    let found = ambiguous(&errors);
    assert_eq!(found.len(), 1, "{errors:?}");
    assert_eq!(found[0].path, "Patient.identifier.0");
    assert_eq!(
        found[0].message,
        "item matches more than one slice: 'mrn/primary', 'mrn/secondary'"
    );
}
