//! Issue #3975: a `resourceType` is the name of a resource type, not any
//! key the schema registry happens to hold.

use helios_fhir::FhirVersion;
use helios_fhir_validator::{
    CompositeResolver, FhirSchema, SchemaRegistry, SchemaResolver, ValidationOptions, Validator,
};
use serde_json::{Value, json};
use std::sync::Arc;

const PROFILE_NAME: &str = "PatientProfile";
const PROFILE_URL: &str = "http://example.org/StructureDefinition/PatientProfile";

fn resolver() -> Arc<dyn SchemaResolver> {
    let mut overlay = SchemaRegistry::new();
    let profile: FhirSchema = serde_json::from_value(json!({
        "url": PROFILE_URL,
        "name": PROFILE_NAME,
        "kind": "resource",
        "type": "Patient",
        "derivation": "constraint",
        "base": "Patient"
    }))
    .expect("profile schema");
    assert!(overlay.insert(profile));
    Arc::new(CompositeResolver::new(vec![
        Arc::new(overlay),
        helios_fhir_validator::packs::core_registry(FhirVersion::R4),
    ]))
}

fn unknown_schema_messages(resource: &Value) -> Vec<String> {
    Validator::new(resolver())
        .validate_sync(resource, &ValidationOptions::default())
        .errors
        .into_iter()
        .filter(|e| e.kind == helios_fhir_validator::ErrorKind::UnknownSchema)
        .map(|e| e.message)
        .collect()
}

fn assert_unknown(resource: &Value, spelling: &str) {
    let messages = unknown_schema_messages(resource);
    assert!(
        messages
            .iter()
            .any(|m| m.contains(&format!("could not resolve schema '{spelling}'"))),
        "{spelling}: {messages:?}"
    );
}

fn nested_patient(contained_type: &str) -> Value {
    json!({
        "resourceType": "Patient",
        "contained": [{ "resourceType": contained_type, "family": "x" }]
    })
}

#[test]
fn a_concrete_resource_type_is_accepted_at_the_root_and_nested() {
    assert!(
        unknown_schema_messages(&json!({ "resourceType": "Patient" })).is_empty(),
        "plain Patient"
    );
    assert!(
        unknown_schema_messages(&json!({
            "resourceType": "Patient",
            "contained": [{
                "resourceType": "Observation",
                "status": "final",
                "code": { "text": "x" }
            }]
        }))
        .is_empty(),
        "contained Observation"
    );
}

#[test]
fn a_canonical_url_is_not_a_resource_type() {
    let url = "http://hl7.org/fhir/StructureDefinition/Patient";
    assert_unknown(&json!({ "resourceType": url, "gender": "male" }), url);
    assert_unknown(
        &nested_patient("http://hl7.org/fhir/StructureDefinition/Observation"),
        "http://hl7.org/fhir/StructureDefinition/Observation",
    );
}

#[test]
fn a_datatype_name_is_not_a_resource_type() {
    assert_unknown(
        &json!({ "resourceType": "HumanName", "family": "x" }),
        "HumanName",
    );
    assert_unknown(&nested_patient("HumanName"), "HumanName");
}

#[test]
fn a_profile_name_is_not_a_resource_type() {
    assert_unknown(
        &json!({ "resourceType": PROFILE_NAME, "gender": "male" }),
        PROFILE_NAME,
    );
    assert_unknown(&nested_patient(PROFILE_NAME), PROFILE_NAME);
}

#[test]
fn a_name_with_a_version_suffix_is_not_a_resource_type() {
    assert_unknown(
        &json!({ "resourceType": "Patient|4.0.1", "gender": "male" }),
        "Patient|4.0.1",
    );
    assert_unknown(&nested_patient("Observation|x"), "Observation|x");
}

#[test]
fn a_profile_that_takes_a_resource_type_name_does_not_hide_the_type() {
    // Da Vinci PDex publishes `pdex-provenance` with `"name": "Provenance"`.
    // Overlay lookup by that name returns the constraint; the instance is
    // still a Provenance.
    let mut overlay = SchemaRegistry::new();
    let profile: FhirSchema = serde_json::from_value(json!({
        "url": "http://hl7.org/fhir/us/davinci-pdex/StructureDefinition/pdex-provenance",
        "name": "Provenance",
        "kind": "resource",
        "type": "Provenance",
        "derivation": "constraint",
        "base": "Provenance"
    }))
    .expect("profile schema");
    assert!(overlay.insert(profile));
    let resolver = Arc::new(CompositeResolver::new(vec![
        Arc::new(overlay),
        helios_fhir_validator::packs::core_registry(FhirVersion::R4),
    ]));
    let errors = Validator::new(resolver)
        .validate_sync(
            &json!({
                "resourceType": "Bundle",
                "type": "collection",
                "entry": [{
                    "resource": {
                        "resourceType": "Provenance",
                        "recorded": "2020-01-01T00:00:00Z",
                        "agent": [{ "who": { "display": "x" } }],
                        "target": [{ "reference": "Patient/1" }]
                    }
                }]
            }),
            &ValidationOptions::default(),
        )
        .errors;
    assert!(
        errors.iter().all(|e| {
            e.kind != helios_fhir_validator::ErrorKind::UnknownSchema
                || !e.message.contains("Provenance")
        }),
        "{errors:?}"
    );
}

#[test]
fn a_versioned_canonical_profile_claim_still_resolves() {
    let errors = Validator::new(resolver())
        .validate_sync(
            &json!({
                "resourceType": "Patient",
                "meta": { "profile": ["http://hl7.org/fhir/StructureDefinition/Patient|4.0.1"] }
            }),
            &ValidationOptions::default(),
        )
        .errors;
    assert!(
        errors.iter().all(
            |e| e.kind != helios_fhir_validator::ErrorKind::UnknownSchema
                && e.kind != helios_fhir_validator::ErrorKind::UnknownProfile
        ),
        "{errors:?}"
    );
}

/// An overlay profile that carries its type's name and adds a rule the core
/// type does not have: `location` is required.
fn provenance_named_profile(base: &str) -> Arc<dyn SchemaResolver> {
    let mut overlay = SchemaRegistry::new();
    let profile: FhirSchema = serde_json::from_value(json!({
        "url": NAMED_LIKE_ITS_TYPE_URL,
        "name": "Provenance",
        "kind": "resource",
        "type": "Provenance",
        "derivation": "constraint",
        "base": base,
        "required": ["location"]
    }))
    .expect("profile schema");
    assert!(overlay.insert(profile));
    Arc::new(CompositeResolver::new(vec![
        Arc::new(overlay),
        helios_fhir_validator::packs::core_registry(FhirVersion::R4),
    ]))
}

const NAMED_LIKE_ITS_TYPE_URL: &str = "http://example.org/StructureDefinition/provenance-located";
const PROVENANCE_BASES: [&str; 2] = [
    "Provenance",
    "http://hl7.org/fhir/StructureDefinition/Provenance",
];

fn provenance(claimed: bool) -> Value {
    let mut resource = json!({
        "resourceType": "Provenance",
        "recorded": "2020-01-01T00:00:00Z",
        "agent": [{ "who": { "display": "x" } }],
        "target": [{ "reference": "Patient/1" }]
    });
    if claimed {
        resource["meta"] = json!({ "profile": [NAMED_LIKE_ITS_TYPE_URL] });
    }
    resource
}

fn required_messages(base: &str, resource: &Value, options: &ValidationOptions) -> Vec<String> {
    Validator::new(provenance_named_profile(base))
        .validate_sync(resource, options)
        .errors
        .into_iter()
        .filter(|e| e.kind == helios_fhir_validator::ErrorKind::Required)
        .map(|e| e.message)
        .collect()
}

#[test]
fn a_claimed_profile_named_like_its_type_is_still_enforced() {
    for base in PROVENANCE_BASES {
        let messages = required_messages(base, &provenance(true), &ValidationOptions::default());
        assert!(
            messages.iter().any(|m| m.contains("location")),
            "base {base}: {messages:?}"
        );
    }
}

#[test]
fn a_requested_profile_named_like_its_type_is_still_enforced() {
    let options = ValidationOptions {
        profiles: vec![NAMED_LIKE_ITS_TYPE_URL.to_string()],
        ..Default::default()
    };
    for base in PROVENANCE_BASES {
        let messages = required_messages(base, &provenance(false), &options);
        assert!(
            messages.iter().any(|m| m.contains("location")),
            "base {base}: {messages:?}"
        );
    }
}

#[test]
fn a_profile_named_like_its_type_binds_only_an_instance_that_claims_it() {
    for base in PROVENANCE_BASES {
        let messages = required_messages(base, &provenance(false), &ValidationOptions::default());
        assert!(messages.is_empty(), "base {base}: {messages:?}");
    }
}
