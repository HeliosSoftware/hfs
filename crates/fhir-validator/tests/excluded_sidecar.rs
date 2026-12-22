//! Issue #3970: a prohibited primitive is present when only its `_element`
//! sidecar is. The same holds for a prohibited choice group's primitive
//! branch.

use helios_fhir::FhirVersion;
use helios_fhir_validator::converter::convert;
use helios_fhir_validator::packs::core_registry;
use helios_fhir_validator::{
    CompositeResolver, ErrorKind, FhirSchema, SchemaRegistry, ValidationOptions, Validator,
};
use serde_json::{Value, json};
use std::sync::Arc;

const NO_BIRTH_DATE: &str = "http://example.org/StructureDefinition/no-birthdate";
const NO_GIVEN: &str = "http://example.org/StructureDefinition/no-given";
const NO_DECEASED: &str = "http://example.org/StructureDefinition/no-deceased";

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

fn excluded_at(found: &[(ErrorKind, String, String)], path: &str, key: &str) -> bool {
    found.iter().any(|(kind, p, message)| {
        *kind == ErrorKind::Excluded
            && p == path
            && message == &format!("excluded property {key} is present")
    })
}

fn absent_reason() -> Value {
    json!({
        "extension": [{
            "url": "http://hl7.org/fhir/StructureDefinition/data-absent-reason",
            "valueCode": "unknown"
        }]
    })
}

#[test]
fn a_scalar_primitive_sidecar_is_excluded() {
    let validator = validator(converted(&profile(
        NO_BIRTH_DATE,
        vec![
            json!({ "id": "Patient", "path": "Patient" }),
            json!({ "id": "Patient.birthDate", "path": "Patient.birthDate", "max": "0" }),
        ],
    )));

    let with_value = errors(
        &validator,
        NO_BIRTH_DATE,
        json!({ "resourceType": "Patient", "birthDate": "2000-01-01" }),
    );
    assert!(
        excluded_at(&with_value, "Patient.birthDate", "birthDate"),
        "{with_value:?}"
    );

    let sidecar_only = errors(
        &validator,
        NO_BIRTH_DATE,
        json!({ "resourceType": "Patient", "_birthDate": absent_reason() }),
    );
    assert!(
        excluded_at(&sidecar_only, "Patient.birthDate", "birthDate"),
        "{sidecar_only:?}"
    );

    let null_sidecar = errors(
        &validator,
        NO_BIRTH_DATE,
        json!({ "resourceType": "Patient", "_birthDate": null }),
    );
    assert!(
        !null_sidecar
            .iter()
            .any(|(kind, _, _)| *kind == ErrorKind::Excluded),
        "{null_sidecar:?}"
    );
}

#[test]
fn an_array_primitive_sidecar_is_excluded() {
    let validator = validator(converted(&profile(
        NO_GIVEN,
        vec![
            json!({ "id": "Patient", "path": "Patient" }),
            json!({ "id": "Patient.name", "path": "Patient.name" }),
            json!({ "id": "Patient.name.given", "path": "Patient.name.given", "max": "0" }),
        ],
    )));

    let with_value = errors(
        &validator,
        NO_GIVEN,
        json!({ "resourceType": "Patient", "name": [{ "given": ["Ann"] }] }),
    );
    assert!(
        excluded_at(&with_value, "Patient.name.0.given", "given"),
        "{with_value:?}"
    );

    let sidecar_only = errors(
        &validator,
        NO_GIVEN,
        json!({ "resourceType": "Patient", "name": [{ "_given": [absent_reason()] }] }),
    );
    assert!(
        excluded_at(&sidecar_only, "Patient.name.0.given", "given"),
        "{sidecar_only:?}"
    );

    let null_item = errors(
        &validator,
        NO_GIVEN,
        json!({ "resourceType": "Patient", "name": [{ "_given": [null] }] }),
    );
    assert!(
        !null_item
            .iter()
            .any(|(kind, _, _)| *kind == ErrorKind::Excluded),
        "{null_item:?}"
    );
}

#[test]
fn a_prohibited_choice_branch_sidecar_is_excluded() {
    let validator = validator(converted(&profile(
        NO_DECEASED,
        vec![
            json!({ "id": "Patient", "path": "Patient" }),
            json!({ "id": "Patient.deceased[x]", "path": "Patient.deceased[x]", "max": "0" }),
        ],
    )));

    let with_value = errors(
        &validator,
        NO_DECEASED,
        json!({ "resourceType": "Patient", "deceasedBoolean": true }),
    );
    assert!(
        excluded_at(&with_value, "Patient.deceased", "deceased"),
        "{with_value:?}"
    );

    let sidecar_only = errors(
        &validator,
        NO_DECEASED,
        json!({ "resourceType": "Patient", "_deceasedDateTime": absent_reason() }),
    );
    assert!(
        excluded_at(&sidecar_only, "Patient.deceased", "deceased"),
        "{sidecar_only:?}"
    );

    let null_sidecar = errors(
        &validator,
        NO_DECEASED,
        json!({ "resourceType": "Patient", "_deceasedDateTime": null }),
    );
    assert!(
        !null_sidecar
            .iter()
            .any(|(kind, _, _)| *kind == ErrorKind::Excluded),
        "{null_sidecar:?}"
    );
}
