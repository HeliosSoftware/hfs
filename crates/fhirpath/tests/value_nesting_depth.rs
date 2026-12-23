use helios_fhir::FhirResource;
use helios_fhirpath::{EvaluationContext, evaluate_expression};

fn patient_with_given_names(count: usize) -> EvaluationContext {
    let given: Vec<String> = (0..count).map(|n| format!("g{n}")).collect();
    let patient: helios_fhir::r4::Patient = serde_json::from_value(serde_json::json!({
        "resourceType": "Patient",
        "id": "p1",
        "name": [{ "given": given }]
    }))
    .unwrap();
    EvaluationContext::new(vec![FhirResource::R4(Box::new(
        helios_fhir::r4::Resource::Patient(Box::new(patient)),
    ))])
}

fn outcome(expression: &'static str, items: usize) -> Result<usize, String> {
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(move || {
            evaluate_expression(expression, &patient_with_given_names(items))
                .map(|result| result.count())
                .map_err(|error| error.to_string())
        })
        .unwrap()
        .join()
        .unwrap()
}

#[test]
fn aggregate_cannot_nest_a_value_without_bound() {
    let message = outcome(
        "Patient.name.given.aggregate(Extension { extension: $total }, 0)",
        100_000,
    )
    .unwrap_err();
    assert!(message.contains("nested"), "{message}");
}

#[test]
fn repeat_cannot_nest_a_value_without_bound() {
    let message = outcome("1.repeat(Extension { extension: $this })", 1).unwrap_err();
    assert!(message.contains("nested"), "{message}");
}

#[test]
fn a_value_nested_a_few_levels_is_built() {
    assert_eq!(
        outcome(
            "Patient.name.given.aggregate(Extension { extension: $total }, 0)",
            20
        ),
        Ok(1)
    );
}

#[test]
fn the_limit_is_128_levels() {
    const NEST: &str = "Patient.name.given.aggregate(Extension { extension: $total }, 0)";
    assert_eq!(outcome(NEST, 128), Ok(1));
    let message = outcome(NEST, 129).unwrap_err();
    assert!(
        message.contains("nested more than 128 levels deep"),
        "{message}"
    );
}

#[test]
fn a_selector_holds_a_resource_and_a_collection() {
    assert_eq!(
        outcome(
            "Extension { extension: %resource, value: Patient.name.given }",
            50
        ),
        Ok(1)
    );
}
