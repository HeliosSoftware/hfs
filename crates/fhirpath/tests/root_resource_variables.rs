//! `%resource`, `%context` and `%rootResource` stay the record a context was
//! built on after `set_resolution_scope` widens the resources to a pool. They
//! used to return every resource of the pool.

use std::sync::Arc;

use helios_fhir::FhirResource;
use helios_fhirpath::{EvaluationContext, EvaluationResult, evaluate_expression};

fn patient(id: &str) -> FhirResource {
    let patient: helios_fhir::r4::Patient = serde_json::from_value(serde_json::json!({
        "resourceType": "Patient", "id": id
    }))
    .unwrap();
    FhirResource::R4(Box::new(helios_fhir::r4::Resource::Patient(Box::new(
        patient,
    ))))
}

fn strings(result: EvaluationResult) -> Vec<String> {
    match result {
        EvaluationResult::String(s, _, _) => vec![s],
        EvaluationResult::Collection { items, .. } => items.into_iter().flat_map(strings).collect(),
        EvaluationResult::Empty => vec![],
        other => panic!("unexpected result {other:?}"),
    }
}

fn ids(expression: &str, context: &EvaluationContext) -> Vec<String> {
    strings(evaluate_expression(expression, context).expect("evaluates"))
}

#[test]
fn a_widened_pool_does_not_change_the_root_resource() {
    let mut context = EvaluationContext::new(vec![patient("b")]);
    context.set_resolution_scope(Arc::new(vec![patient("a"), patient("b"), patient("c")]));

    for expression in [
        "%resource.id",
        "%context.id",
        "%rootResource.id",
        "id",
        "Patient.id",
        "%resource.where(id.exists()).id",
        "defineVariable('x', 1).id",
    ] {
        assert_eq!(ids(expression, &context), ["b"], "{expression}");
    }
}

#[test]
fn a_child_context_inherits_the_root_resource() {
    let mut parent = EvaluationContext::new(vec![patient("b")]);
    let pool = Arc::new(vec![patient("a"), patient("b")]);
    parent.set_resolution_scope(Arc::clone(&pool));

    let mut child = EvaluationContext::new(vec![]);
    child.set_resolution_scope(pool);
    child.inherit_resolution_root(&parent);

    assert_eq!(ids("%resource.id", &child), ["b"]);
    assert_eq!(ids("%rootResource.id", &parent.clone()), ["b"]);
}

#[test]
fn several_resources_without_a_pool_are_all_in_scope() {
    let context = EvaluationContext::new(vec![patient("a"), patient("b")]);
    assert_eq!(ids("%resource.id", &context), ["a", "b"]);
}
