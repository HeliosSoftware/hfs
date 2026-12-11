//! `resolve()` of absolute references (#3214): an absolute URL names a resource
//! of the evaluation only when it equals a full URL the context knows, or when
//! it lies under the context's own base URL. Its trailing `Type/id` alone never
//! picks a resource, as it may name one on another server; it only gives the
//! type of the data-free stub returned when nothing matches.

use std::sync::Arc;

use helios_fhir::{FhirResource, r4};
use helios_fhirpath::{EvaluationContext, evaluate_expression};
use helios_fhirpath_support::EvaluationResult;

fn resource(json: serde_json::Value) -> FhirResource {
    let resource: r4::Resource = serde_json::from_value(json).expect("valid R4 resource");
    FhirResource::R4(Box::new(resource))
}

/// An Observation whose subject is `subject`, evaluated next to a local
/// `Patient/123`.
fn context(subject: &str) -> EvaluationContext {
    let observation = resource(serde_json::json!({
        "resourceType": "Observation", "id": "obs", "status": "final",
        "code": { "text": "x" },
        "subject": { "reference": subject }
    }));
    let patient = resource(serde_json::json!({
        "resourceType": "Patient", "id": "123", "name": [{ "family": "Local" }]
    }));
    EvaluationContext::new(vec![observation, patient])
}

fn family(context: &EvaluationContext) -> Option<String> {
    match evaluate_expression("Observation.subject.resolve().name.family.first()", context)
        .expect("evaluate")
    {
        EvaluationResult::String(family, _, _) => Some(family),
        EvaluationResult::Empty => None,
        other => panic!("unexpected result {other:?}"),
    }
}

/// Whether `resolve()` still reports the reference's type, through the
/// data-free typed stub when nothing matches.
fn is_patient(context: &EvaluationContext) -> bool {
    match evaluate_expression("Observation.subject.resolve() is Patient", context)
        .expect("evaluate")
    {
        EvaluationResult::Boolean(is_patient, _, _) => is_patient,
        other => panic!("unexpected result {other:?}"),
    }
}

#[test]
fn a_relative_reference_resolves_as_before() {
    assert_eq!(family(&context("Patient/123")).as_deref(), Some("Local"));
}

#[test]
fn an_absolute_reference_to_another_server_does_not_pick_the_local_resource() {
    let remote = "https://other-hospital.example/fhir/Patient/123";
    let without_base = context(remote);
    assert_eq!(family(&without_base), None);
    assert!(is_patient(&without_base));

    let mut with_base = context(remote);
    with_base.set_local_base_url("https://hfs.example/fhir");
    assert_eq!(family(&with_base), None);
    assert!(is_patient(&with_base));
}

#[test]
fn an_absolute_reference_under_the_local_base_resolves() {
    let mut context = context("https://hfs.example/fhir/Patient/123");
    context.set_local_base_url("https://hfs.example/fhir/");
    assert_eq!(context.local_base_url(), Some("https://hfs.example/fhir/"));
    assert_eq!(family(&context).as_deref(), Some("Local"));
}

#[test]
fn the_local_base_reaches_lambda_scopes() {
    let mut context = context("https://hfs.example/fhir/Patient/123");
    context.set_local_base_url("https://hfs.example/fhir");
    let result = evaluate_expression(
        "Observation.subject.where(resolve().name.family = 'Local').exists()",
        &context,
    )
    .expect("evaluate");
    assert!(
        matches!(result, EvaluationResult::Boolean(true, _, _)),
        "{result:?}"
    );
}

#[test]
fn an_absolute_reference_equal_to_a_full_url_resolves_without_a_base() {
    let full_url = "https://other-hospital.example/fhir/Patient/123";
    let mut context = context(full_url);
    context.set_resolution_full_urls(Arc::new(vec![None, Some(full_url.to_string())]));
    assert_eq!(family(&context).as_deref(), Some("Local"));
}

#[test]
fn replacing_the_resolution_scope_drops_its_full_urls() {
    let full_url = "https://other-hospital.example/fhir/Patient/123";
    let mut context = context(full_url);
    context.set_resolution_full_urls(Arc::new(vec![None, Some(full_url.to_string())]));
    let pool = Arc::clone(&context.resources);
    context.set_resolution_scope(pool);
    assert_eq!(family(&context), None);
}
