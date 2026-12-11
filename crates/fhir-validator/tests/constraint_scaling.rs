//! Constraint evaluation on a resource with a long array (#3207), end to
//! end: the embedded R4 pack's invariants, evaluated by helios-fhirpath
//! through the deferred-effects pipeline.
//!
//! Run with: `cargo test -p helios-fhir-validator --features fhirpath`

#![cfg(all(feature = "fhirpath", feature = "R4"))]

use helios_fhir::FhirVersion;
use helios_fhir_validator::fhirpath_effects::FhirPathConstraintEvaluator;
use helios_fhir_validator::packs::core_registry;
use helios_fhir_validator::{
    EffectHandlers, ErrorKind, Severity, ValidationError, ValidationOptions, Validator,
};
use serde_json::json;
use std::time::{Duration, Instant};

/// A Patient with `contacts` contacts: five constrained nodes each.
fn patient(contacts: usize) -> serde_json::Value {
    let contacts: Vec<_> = (0..contacts)
        .map(|i| {
            json!({
                "name": {"family": format!("c{i}"), "given": ["a"]},
                "telecom": [{"system": "phone", "value": "555"}],
                "address": {"line": ["1 Main St"], "city": "X"},
                "period": {"start": "2020-01-01"}
            })
        })
        .collect();
    json!({"resourceType": "Patient", "contact": contacts})
}

async fn validate(
    resource: &serde_json::Value,
    evaluator: &FhirPathConstraintEvaluator,
) -> Vec<ValidationError> {
    // dom-6 (narrative present) fires on every test resource; the server
    // suppresses it by default too.
    let suppress = vec!["dom-6".to_string()];
    let handlers = EffectHandlers {
        constraints: Some(evaluator),
        suppress_constraints: &suppress,
        ..Default::default()
    };
    Validator::new(core_registry(FhirVersion::R4))
        .validate(
            resource,
            FhirVersion::R4,
            &ValidationOptions::default(),
            &handlers,
        )
        .await
}

/// Each contact's constraints used to copy the whole `contact` array, so
/// 2000 contacts took minutes; they take well under a second in a release
/// build and a few seconds unoptimised. The bound is far above that so a
/// busy runner does not trip it, and far below what the copying cost.
#[tokio::test]
async fn a_long_array_does_not_make_each_constraint_slower() {
    let resource = patient(2000);
    let started = Instant::now();
    let errors = validate(&resource, &FhirPathConstraintEvaluator::new()).await;
    let took = started.elapsed();

    assert_eq!(errors, vec![], "the resource is valid");
    assert!(
        took < Duration::from_secs(60),
        "validating 2000 contacts took {took:?}"
    );
}

/// The invariants are still evaluated on the node they attach to: pat-1 on
/// one contact out of many is reported at that contact.
#[tokio::test]
async fn a_violation_deep_in_a_long_array_is_reported_at_its_index() {
    let mut resource = patient(300);
    resource["contact"][217] = json!({"gender": "male"});
    let errors = validate(&resource, &FhirPathConstraintEvaluator::new()).await;

    let pat1: Vec<_> = errors
        .iter()
        .filter(|e| e.extra.get("constraint") == Some(&json!("pat-1")))
        .map(|e| e.path.as_str())
        .collect();
    assert_eq!(pat1, ["Patient.contact.217"], "{errors:?}");
}

/// A StructureDefinition profiling Patient whose differential has `elements`
/// extension slices.
fn structure_definition(elements: usize) -> serde_json::Value {
    let mut element = vec![json!({"id": "Patient", "path": "Patient"})];
    element.extend((0..elements).map(|i| {
        json!({
            "id": format!("Patient.extension:slice{i}"),
            "path": "Patient.extension",
            "sliceName": format!("slice{i}"),
            "short": "One slice of many"
        })
    }));
    json!({
        "resourceType": "StructureDefinition",
        "id": "many-elements",
        "url": "http://example.org/StructureDefinition/many-elements",
        "name": "ManyElements",
        "status": "draft",
        "kind": "resource",
        "abstract": false,
        "type": "Patient",
        "baseDefinition": "http://hl7.org/fhir/StructureDefinition/Patient",
        "derivation": "constraint",
        "differential": {"element": element}
    })
}

/// One invariant of a StructureDefinition with thousands of elements runs
/// for minutes (#3764). The budget ends it while it runs: validation ends
/// near the budget and reports the constraints that were not evaluated. The
/// bound is far above the budget so a busy runner does not trip it, and far
/// below what the invariant costs when left to run.
#[tokio::test]
async fn one_long_constraint_does_not_outlast_the_time_budget() {
    let resource = structure_definition(4000);
    let evaluator =
        FhirPathConstraintEvaluator::new().with_time_budget(Some(Duration::from_millis(200)));
    let started = Instant::now();
    let errors = validate(&resource, &evaluator).await;
    let took = started.elapsed();

    assert!(
        errors.iter().any(|error| {
            error.kind == ErrorKind::FhirpathConstraint
                && error.severity == Severity::Error
                && error.path == "StructureDefinition"
                && error.message.ends_with(
                    "FHIRPath constraints were not evaluated: \
                     the time budget for one resource's constraints (200 ms) ran out",
                )
        }),
        "{errors:?}"
    );
    assert!(
        took < Duration::from_secs(60),
        "validating with a 200 ms budget took {took:?}"
    );
}

/// Out of budget, the resource is not valid: one error says how many
/// constraints were never evaluated.
#[tokio::test]
async fn running_out_the_time_budget_is_one_error() {
    let resource = patient(50);
    let evaluator = FhirPathConstraintEvaluator::new().with_time_budget(Some(Duration::ZERO));
    let errors = validate(&resource, &evaluator).await;

    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].kind, ErrorKind::FhirpathConstraint);
    assert_eq!(errors[0].severity, Severity::Error);
    assert_eq!(errors[0].path, "Patient");
    let message = &errors[0].message;
    assert!(
        message.ends_with(
            "FHIRPath constraints were not evaluated: \
             the time budget for one resource's constraints (0 ms) ran out"
        ),
        "{message}"
    );
    let (count, rest) = message.split_once(" of ").unwrap();
    assert_eq!(
        Some(count),
        rest.split(' ').next(),
        "all of them: {message}"
    );
    assert!(count.parse::<usize>().unwrap() >= 250, "{message}");
}
