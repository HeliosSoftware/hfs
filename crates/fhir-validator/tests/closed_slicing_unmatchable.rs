//! Issue #3724: a slice with no matcher is one the engine can never put an
//! item in. In `closed` and `openAtEnd` slicing every item of that slice was
//! reported as matching no slice, so a valid resource failed.
//!
//! Two things change. A `type` discriminator that lands on a choice branch
//! (`type@value` with the slice typing `value[x]` as `Range`) now gets a
//! matcher, because the JSON key names the type, so a profile like IPS
//! radiology is matched in full. And when a slice still has no matcher, an
//! unmatched item is reported as a warning that names the slice, since it
//! may belong to it; `@default` does not absorb such an item.

use helios_fhir::FhirVersion;
use helios_fhir_validator::converter::convert;
use helios_fhir_validator::packs::core_registry;
use helios_fhir_validator::{
    CompositeResolver, ErrorKind, FhirSchema, SchemaRegistry, Severity, ValidationOptions,
    Validator,
};
use serde_json::{Value, json};
use std::sync::Arc;

const PROFILE: &str = "http://example.org/StructureDefinition/component-slices";

type Found = Vec<(Severity, ErrorKind, String)>;

/// `Observation.component` sliced by `type@value`, as IPS radiology does,
/// into a `string` slice and a `Range` slice.
fn component_profile(rules: &str) -> Value {
    json!({
        "resourceType": "StructureDefinition",
        "url": PROFILE,
        "name": "ComponentSlices",
        "status": "active",
        "kind": "resource",
        "abstract": false,
        "type": "Observation",
        "baseDefinition": "http://hl7.org/fhir/StructureDefinition/Observation",
        "derivation": "constraint",
        "differential": { "element": [
            { "id": "Observation", "path": "Observation" },
            { "id": "Observation.component", "path": "Observation.component",
              "slicing": { "discriminator": [{ "type": "type", "path": "value" }],
                           "rules": rules } },
            { "id": "Observation.component:text", "path": "Observation.component",
              "sliceName": "text" },
            { "id": "Observation.component:text.value[x]",
              "path": "Observation.component.value[x]", "type": [{ "code": "string" }] },
            { "id": "Observation.component:range", "path": "Observation.component",
              "sliceName": "range" },
            { "id": "Observation.component:range.value[x]",
              "path": "Observation.component.value[x]", "type": [{ "code": "Range" }] }
        ] }
    })
}

/// The same slicing written as FHIR Schema, with the `range` slice left
/// without a matcher, as the converter leaves a slice it cannot translate.
fn schema_with_matchless_slice(rules: &str, default: Option<Value>) -> FhirSchema {
    let mut slices = json!({
        "text": { "match": { "type": "type", "value": { "value": "string" } } },
        "range": {}
    });
    if let Some(default) = default {
        slices["@default"] = default;
    }
    serde_json::from_value(json!({
        "url": PROFILE,
        "name": "ComponentSlices",
        "kind": "resource",
        "type": "Observation",
        "derivation": "constraint",
        "base": "Observation",
        "elements": {
            "component": { "slicing": { "rules": rules, "slices": slices } }
        }
    }))
    .unwrap()
}

fn validator(schema: FhirSchema) -> Validator {
    let mut overlay = SchemaRegistry::new();
    assert!(overlay.insert(schema));
    Validator::new(Arc::new(CompositeResolver::new(vec![
        Arc::new(overlay),
        core_registry(FhirVersion::R4),
    ])))
}

fn issues(validator: &Validator, profile: &str, resource: &Value) -> Found {
    let options = ValidationOptions {
        profiles: vec![profile.to_string()],
        use_meta_profiles: false,
        ..Default::default()
    };
    validator
        .validate_sync(resource, &options)
        .errors
        .into_iter()
        .map(|e| (e.severity, e.kind, e.path))
        .collect()
}

fn observation(components: Value) -> Value {
    json!({
        "resourceType": "Observation",
        "status": "final",
        "code": { "text": "x" },
        "component": components
    })
}

fn range_component() -> Value {
    json!({ "code": { "text": "r" }, "valueRange": { "low": { "value": 1 } } })
}

fn string_component() -> Value {
    json!({ "code": { "text": "t" }, "valueString": "q" })
}

fn boolean_component() -> Value {
    json!({ "code": { "text": "b" }, "valueBoolean": true })
}

fn unmatched_error(index: usize) -> (Severity, ErrorKind, String) {
    (
        Severity::Error,
        ErrorKind::SliceUnmatched,
        format!("Observation.component.{index}"),
    )
}

fn unmatched_warning(index: usize) -> (Severity, ErrorKind, String) {
    (
        Severity::Warning,
        ErrorKind::SliceUnmatched,
        format!("Observation.component.{index}"),
    )
}

// --- a type discriminator on a choice branch is translated -----------------

#[test]
fn a_type_discriminator_on_a_choice_branch_gets_a_matcher() {
    let conversion = convert(&component_profile("closed")).expect("profile converts");
    assert!(conversion.warnings.is_empty(), "{:?}", conversion.warnings);
    let schema = serde_json::to_value(&conversion.schema).unwrap();
    let slices = &schema["elements"]["component"]["slicing"]["slices"];
    assert_eq!(
        slices["text"]["match"],
        json!({ "type": "type", "value": { "valueString": "string" } }),
        "{slices}"
    );
    assert_eq!(
        slices["range"]["match"],
        json!({ "type": "type", "value": { "valueRange": "Range" } }),
        "{slices}"
    );
}

#[test]
fn closed_slicing_on_a_choice_type_accepts_its_items_and_rejects_others() {
    let validator = validator(convert(&component_profile("closed")).unwrap().schema);

    let valid = observation(json!([range_component(), string_component()]));
    let found = issues(&validator, PROFILE, &valid);
    assert!(found.is_empty(), "{found:?}");

    let outside = observation(json!([boolean_component(), range_component()]));
    let found = issues(&validator, PROFILE, &outside);
    assert_eq!(found, [unmatched_error(0)]);
}

#[test]
fn open_at_end_slicing_on_a_choice_type_accepts_its_items_and_rejects_others() {
    let validator = validator(convert(&component_profile("openAtEnd")).unwrap().schema);

    let valid = observation(json!([range_component(), string_component()]));
    let found = issues(&validator, PROFILE, &valid);
    assert!(found.is_empty(), "{found:?}");

    let outside = observation(json!([boolean_component(), range_component()]));
    let found = issues(&validator, PROFILE, &outside);
    assert_eq!(found, [unmatched_error(0)]);
}

// --- a slice that still has no matcher ---------------------------------------

#[test]
fn closed_slicing_with_a_matchless_slice_warns_instead_of_rejecting() {
    let validator = validator(schema_with_matchless_slice("closed", None));
    let resource = observation(json!([range_component(), string_component()]));
    let found = issues(&validator, PROFILE, &resource);
    assert_eq!(found, [unmatched_warning(0)]);

    let options = ValidationOptions {
        profiles: vec![PROFILE.to_string()],
        use_meta_profiles: false,
        ..Default::default()
    };
    let outcome = validator.validate_sync(&resource, &options);
    let message = &outcome.errors[0].message;
    assert!(
        message.contains("slice 'range' cannot be matched"),
        "{message}"
    );
    assert!(message.contains("closed slicing"), "{message}");
}

#[test]
fn open_at_end_slicing_with_a_matchless_slice_warns_instead_of_rejecting() {
    let validator = validator(schema_with_matchless_slice("openAtEnd", None));
    let resource = observation(json!([range_component(), string_component()]));
    let found = issues(&validator, PROFILE, &resource);
    assert_eq!(found, [unmatched_warning(0)]);
}

/// `@default` cannot tell its own items from the matchless slice's: its
/// schema is not applied to them, its `min` is not enforced, and each such
/// item is reported as a warning.
#[test]
fn default_slice_does_not_absorb_an_item_a_matchless_slice_may_hold() {
    let validator = validator(schema_with_matchless_slice(
        "closed",
        Some(json!({ "min": 1, "schema": { "required": ["interpretation"] } })),
    ));
    let resource = observation(json!([range_component(), string_component()]));
    let found = issues(&validator, PROFILE, &resource);
    assert_eq!(found, [unmatched_warning(0)]);
}

/// Control: with every slice matchable, `@default` works as before.
#[test]
fn default_slice_still_absorbs_when_every_slice_can_match() {
    let schema: FhirSchema = serde_json::from_value(json!({
        "url": PROFILE,
        "name": "ComponentSlices",
        "kind": "resource",
        "type": "Observation",
        "derivation": "constraint",
        "base": "Observation",
        "elements": {
            "component": { "slicing": { "rules": "closed", "slices": {
                "text": { "match": { "type": "type", "value": { "value": "string" } } },
                "@default": { "schema": { "required": ["interpretation"] } }
            } } }
        }
    }))
    .unwrap();
    let validator = validator(schema);
    let resource = observation(json!([range_component(), string_component()]));
    let found = issues(&validator, PROFILE, &resource);
    assert_eq!(
        found,
        [(
            Severity::Error,
            ErrorKind::Required,
            "Observation.component.0.interpretation".to_string()
        )]
    );
}

/// The R4 core lipid profile slices `DiagnosticReport.result` closed by
/// `profile@resolve()`, which the core pack is built without. A report that
/// claims it is no longer rejected result by result.
#[test]
fn the_core_lipid_profile_warns_rather_than_rejecting_every_result() {
    let validator = Validator::new(core_registry(FhirVersion::R4));
    let resource = json!({
        "resourceType": "DiagnosticReport",
        "status": "final",
        "code": { "coding": [{ "system": "http://loinc.org", "code": "57698-3" }] },
        "result": [
            { "reference": "Observation/cholesterol" },
            { "reference": "Observation/triglyceride" }
        ]
    });
    let found = issues(
        &validator,
        "http://hl7.org/fhir/StructureDefinition/lipidprofile",
        &resource,
    );
    let unmatched: Vec<_> = found
        .iter()
        .filter(|(_, kind, _)| *kind == ErrorKind::SliceUnmatched)
        .collect();
    assert_eq!(unmatched.len(), 2, "{found:?}");
    assert!(
        unmatched
            .iter()
            .all(|(severity, _, _)| *severity == Severity::Warning),
        "{found:?}"
    );
}
