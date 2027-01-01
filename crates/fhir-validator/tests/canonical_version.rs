//! Issue #3976: a canonical that pins a version (`url|version`) resolves to
//! the schema loaded under its URL whatever that schema's version is. The
//! schema keeps the StructureDefinition's version, the loaded one is
//! applied, and the walk reports the difference, naming both versions.

use helios_fhir::FhirVersion;
use helios_fhir_validator::converter::convert;
use helios_fhir_validator::packs::core_registry;
use helios_fhir_validator::{
    CompositeResolver, ErrorKind, FhirSchema, SchemaRegistry, SchemaResolver, Severity,
    UnknownProfilePolicy, ValidationError, ValidationOptions, Validator,
};
use serde_json::{Value, json};
use std::sync::Arc;

const PROFILE: &str = "http://example.org/StructureDefinition/dated-patient";
const BUNDLE: &str = "http://example.org/StructureDefinition/coded-bundle";
const CODED: &str = "http://example.org/StructureDefinition/coded-observation";

/// A Patient profile at version `version` that requires `birthDate`.
fn dated_patient(version: Option<&str>) -> Value {
    let mut sd = json!({
        "resourceType": "StructureDefinition",
        "url": PROFILE,
        "name": "DatedPatient",
        "kind": "resource",
        "derivation": "constraint",
        "type": "Patient",
        "baseDefinition": "http://hl7.org/fhir/StructureDefinition/Patient",
        "differential": { "element": [
            { "path": "Patient" },
            { "id": "Patient.birthDate", "path": "Patient.birthDate", "min": 1 }
        ] }
    });
    if let Some(version) = version {
        sd["version"] = json!(version);
    }
    sd
}

/// An Observation profile at 2.0.1 that fixes `code` to `a`.
fn coded_observation() -> Value {
    json!({
        "resourceType": "StructureDefinition",
        "url": CODED,
        "version": "2.0.1",
        "name": "CodedObservation",
        "kind": "resource",
        "derivation": "constraint",
        "type": "Observation",
        "baseDefinition": "http://hl7.org/fhir/StructureDefinition/Observation",
        "differential": { "element": [
            { "path": "Observation" },
            { "id": "Observation.code", "path": "Observation.code",
              "patternCodeableConcept": { "coding": [{ "system": "http://example.org/cs", "code": "a" }] } }
        ] }
    })
}

/// A Bundle profile with one entry slot (1..1) for `slot_profile`, sliced
/// by profile.
fn coded_bundle(slot_profile: &str) -> Value {
    json!({
        "resourceType": "StructureDefinition",
        "url": BUNDLE,
        "name": "CodedBundle",
        "kind": "resource",
        "derivation": "constraint",
        "type": "Bundle",
        "baseDefinition": "http://hl7.org/fhir/StructureDefinition/Bundle",
        "differential": { "element": [
            { "path": "Bundle" },
            { "id": "Bundle.entry", "path": "Bundle.entry",
              "slicing": { "discriminator": [{ "type": "profile", "path": "resource" }], "rules": "open" } },
            { "id": "Bundle.entry:coded", "path": "Bundle.entry", "sliceName": "coded",
              "min": 1, "max": "1" },
            { "id": "Bundle.entry:coded.resource", "path": "Bundle.entry.resource", "min": 1,
              "type": [{ "code": "Observation", "profile": [slot_profile] }] }
        ] }
    })
}

fn resolver(sds: &[Value], schemas: Vec<FhirSchema>) -> Arc<dyn SchemaResolver> {
    let mut overlay = SchemaRegistry::new();
    for sd in sds {
        let conversion = convert(sd).expect("conversion");
        assert!(overlay.insert(conversion.schema));
    }
    for schema in schemas {
        assert!(overlay.insert(schema));
    }
    Arc::new(CompositeResolver::new(vec![
        Arc::new(overlay),
        core_registry(FhirVersion::R4),
    ]))
}

fn patient(claims: &[&str]) -> Value {
    json!({ "resourceType": "Patient", "meta": { "profile": claims } })
}

fn validate(
    resolver: Arc<dyn SchemaResolver>,
    resource: &Value,
    opts: &ValidationOptions,
) -> Vec<ValidationError> {
    Validator::new(resolver)
        .validate_sync(resource, opts)
        .errors
}

fn with_policy(unknown_profile: UnknownProfilePolicy) -> ValidationOptions {
    ValidationOptions {
        unknown_profile,
        ..Default::default()
    }
}

fn version_issues(errors: &[ValidationError]) -> Vec<&ValidationError> {
    errors
        .iter()
        .filter(|e| e.kind == ErrorKind::UnknownProfile)
        .collect()
}

/// The profile was applied: its `birthDate` rule fired.
fn birth_date_required(errors: &[ValidationError]) -> bool {
    errors
        .iter()
        .any(|e| e.severity == Severity::Error && e.message.contains("birthDate"))
}

#[test]
fn the_converter_keeps_the_version() {
    let schema = convert(&dated_patient(Some("2.0.1"))).unwrap().schema;
    assert_eq!(schema.version.as_deref(), Some("2.0.1"));
    assert_eq!(convert(&dated_patient(None)).unwrap().schema.version, None);

    let core = core_registry(FhirVersion::R4);
    for name in ["Patient", "string", "HumanName"] {
        let schema = core.resolve(name).expect(name);
        assert_eq!(schema.version.as_deref(), Some("4.0.1"), "{name}");
    }
}

#[test]
fn a_claim_at_a_version_not_loaded_warns_and_applies_the_loaded_one() {
    let errors = validate(
        resolver(&[dated_patient(Some("2.0.1"))], vec![]),
        &patient(&[&format!("{PROFILE}|1.0.0")]),
        &ValidationOptions::default(),
    );
    let issues = version_issues(&errors);
    assert_eq!(issues.len(), 1, "{errors:?}");
    assert_eq!(issues[0].severity, Severity::Warning);
    assert_eq!(issues[0].path, "Patient");
    assert_eq!(
        issues[0].message,
        format!("version 1.0.0 of '{PROFILE}' is not loaded; version 2.0.1 is applied instead")
    );
    assert!(birth_date_required(&errors), "{errors:?}");
}

#[test]
fn the_unknown_profile_policy_sets_how_a_claim_is_reported() {
    let resolver = resolver(&[dated_patient(Some("2.0.1"))], vec![]);
    let claim = patient(&[&format!("{PROFILE}|1.0.0")]);

    let errors = validate(
        Arc::clone(&resolver),
        &claim,
        &with_policy(UnknownProfilePolicy::Error),
    );
    let issues = version_issues(&errors);
    assert_eq!(issues.len(), 1, "{errors:?}");
    assert_eq!(issues[0].severity, Severity::Error);

    let errors = validate(resolver, &claim, &with_policy(UnknownProfilePolicy::Ignore));
    assert!(version_issues(&errors).is_empty(), "{errors:?}");
    assert!(birth_date_required(&errors), "{errors:?}");
}

#[test]
fn a_claim_at_the_loaded_version_or_with_none_is_not_reported() {
    let resolver = resolver(&[dated_patient(Some("2.0.1"))], vec![]);
    for claim in [format!("{PROFILE}|2.0.1"), PROFILE.to_string()] {
        let errors = validate(
            Arc::clone(&resolver),
            &patient(&[&claim]),
            &with_policy(UnknownProfilePolicy::Error),
        );
        assert!(version_issues(&errors).is_empty(), "{claim}: {errors:?}");
        assert!(birth_date_required(&errors), "{claim}: {errors:?}");
    }
}

#[test]
fn a_schema_without_a_version_is_not_compared() {
    let errors = validate(
        resolver(&[dated_patient(None)], vec![]),
        &patient(&[&format!("{PROFILE}|1.0.0")]),
        &with_policy(UnknownProfilePolicy::Error),
    );
    assert!(version_issues(&errors).is_empty(), "{errors:?}");
    assert!(birth_date_required(&errors), "{errors:?}");
}

#[test]
fn a_canonical_claimed_twice_is_reported_once() {
    let claim = format!("{PROFILE}|1.0.0");
    let opts = ValidationOptions {
        profiles: vec![claim.clone()],
        ..Default::default()
    };
    let errors = validate(
        resolver(&[dated_patient(Some("2.0.1"))], vec![]),
        &patient(&[&claim]),
        &opts,
    );
    assert_eq!(version_issues(&errors).len(), 1, "{errors:?}");
}

#[test]
fn a_core_profile_claimed_at_another_release_names_the_loaded_one() {
    let errors = validate(
        core_registry(FhirVersion::R4),
        &patient(&["http://hl7.org/fhir/StructureDefinition/Patient|3.0.2"]),
        &ValidationOptions::default(),
    );
    let issues = version_issues(&errors);
    assert_eq!(issues.len(), 1, "{errors:?}");
    assert!(
        issues[0].message.contains("version 3.0.2") && issues[0].message.contains("4.0.1"),
        "{}",
        issues[0].message
    );
}

/// The base chain is not the instance's claim: a mismatch there is a
/// warning whatever the policy, and the base is still applied.
#[test]
fn a_base_pinned_to_another_version_warns_once() {
    let child: FhirSchema = serde_json::from_value(json!({
        "url": "http://example.org/StructureDefinition/child",
        "version": "1.0.0",
        "name": "Child",
        "kind": "resource",
        "derivation": "constraint",
        "type": "Patient",
        "base": format!("{PROFILE}|1.0.0")
    }))
    .unwrap();
    let errors = validate(
        resolver(&[dated_patient(Some("2.0.1"))], vec![child]),
        &patient(&["http://example.org/StructureDefinition/child"]),
        &with_policy(UnknownProfilePolicy::Error),
    );
    let issues = version_issues(&errors);
    assert_eq!(issues.len(), 1, "{errors:?}");
    assert_eq!(issues[0].severity, Severity::Warning);
    assert!(birth_date_required(&errors), "{errors:?}");
}

fn bundle(entries: Vec<Value>) -> Value {
    let entries: Vec<Value> = entries
        .into_iter()
        .enumerate()
        .map(|(index, resource)| {
            json!({
                "fullUrl": format!("urn:uuid:00000000-0000-0000-0000-00000000000{index}"),
                "resource": resource
            })
        })
        .collect();
    json!({ "resourceType": "Bundle", "type": "collection", "entry": entries })
}

fn observation(code: &str, claims: &[&str]) -> Value {
    let mut resource = json!({
        "resourceType": "Observation", "status": "final",
        "code": { "coding": [{ "system": "http://example.org/cs", "code": code }] }
    });
    if !claims.is_empty() {
        resource["meta"] = json!({ "profile": claims });
    }
    resource
}

fn bundle_errors(slot_profile: &str, entries: Vec<Value>) -> Vec<ValidationError> {
    let opts = ValidationOptions {
        profiles: vec![BUNDLE.to_string()],
        ..with_policy(UnknownProfilePolicy::Error)
    };
    validate(
        resolver(&[coded_bundle(slot_profile), coded_observation()], vec![]),
        &bundle(entries),
        &opts,
    )
}

/// A claim fills a profile slice without being checked, so it is compared
/// the way lookup works: a version on either side does not keep it out.
#[test]
fn a_pinned_claim_fills_a_profile_slice() {
    for (slot, claim) in [
        (CODED.to_string(), format!("{CODED}|1.0.0")),
        (format!("{CODED}|2.0.1"), CODED.to_string()),
        (format!("{CODED}|2.0.1"), format!("{CODED}|1.0.0")),
    ] {
        // Code `b` does not fit the profile: only the claim puts the entry
        // in the slot.
        let errors = bundle_errors(&slot, vec![observation("b", &[&claim])]);
        assert!(
            errors.iter().all(|e| e.kind != ErrorKind::SliceCardinality),
            "{slot} / {claim}: {errors:?}"
        );
    }
}

#[test]
fn a_slice_profile_at_another_version_is_applied_and_reported_once() {
    let errors = bundle_errors(
        &format!("{CODED}|1.0.0"),
        vec![observation("a", &[]), observation("c", &[])],
    );
    assert!(
        errors.iter().all(|e| e.kind != ErrorKind::SliceCardinality),
        "{errors:?}"
    );
    let issues = version_issues(&errors);
    assert_eq!(issues.len(), 1, "{errors:?}");
    assert_eq!(issues[0].severity, Severity::Warning);
    assert_eq!(issues[0].path, "Bundle");
    assert!(
        issues[0].message.contains("1.0.0") && issues[0].message.contains("2.0.1"),
        "{}",
        issues[0].message
    );
}
