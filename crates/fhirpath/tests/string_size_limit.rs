//! An expression cannot build a string above the evaluator's size limit
//! (8 MiB). A string doubled at each step used to ask for gigabytes within
//! about 30 steps, and the failed allocation aborted the process. A string
//! that comes from the data is passed through whatever its size.

use helios_fhir::FhirResource;
use helios_fhirpath::{EvaluationContext, EvaluationResult, evaluate_expression};

const LIMIT: usize = 8 * 1024 * 1024;

/// `'a'` doubled `steps` times: a string of 2^`steps` bytes.
fn doubled(steps: usize) -> String {
    format!("'a'{}", ".select($this + $this)".repeat(steps))
}

fn empty_context() -> EvaluationContext {
    EvaluationContext::new(vec![])
}

fn refused(expression: &str, context: &EvaluationContext) -> String {
    match evaluate_expression(expression, context) {
        Err(error) => {
            let message = error.to_string();
            assert!(
                message.contains("would build a string longer than"),
                "{message}"
            );
            message
        }
        Ok(result) => panic!(
            "expected a refusal, got {} bytes",
            string_len(&result).unwrap_or(0)
        ),
    }
}

fn string_len(result: &EvaluationResult) -> Option<usize> {
    match result {
        EvaluationResult::String(s, _, _) => Some(s.len()),
        EvaluationResult::Collection { items, .. } if items.len() == 1 => string_len(&items[0]),
        _ => None,
    }
}

fn evaluated_len(expression: &str, context: &EvaluationContext) -> usize {
    let result = evaluate_expression(expression, context).expect("evaluates");
    string_len(&result).expect("one string")
}

#[test]
fn a_string_under_the_limit_is_built() {
    assert_eq!(evaluated_len(&doubled(20), &empty_context()), 1 << 20);
    assert_eq!(evaluated_len(&doubled(23), &empty_context()), LIMIT);
}

#[test]
fn a_string_doubled_past_the_limit_is_refused() {
    let context = empty_context();
    refused(&doubled(24), &context);
    refused(&doubled(34), &context);
    refused(&format!("{}.select($this & $this)", doubled(23)), &context);
}

#[test]
fn repeat_cannot_double_a_string_past_the_limit() {
    refused("'a'.repeat($this + $this).count()", &empty_context());
}

#[test]
fn replace_is_refused_before_it_allocates() {
    let megabyte = doubled(20);
    let expression = format!("{megabyte}.select($this.replace('a', $this))");
    refused(&expression, &empty_context());

    let between_every_character = format!("{megabyte}.replace('', 'bbbbbbbbbbbbbbbb')");
    refused(&between_every_character, &empty_context());
}

#[test]
fn replace_matches_is_refused_once_it_passes_the_limit() {
    let expression = format!(
        "{}.replaceMatches('a', '$0$0$0$0$0$0$0$0$0$0')",
        doubled(20)
    );
    refused(&expression, &empty_context());

    let within = format!("{}.replaceMatches('a', '$0$0')", doubled(20));
    assert_eq!(evaluated_len(&within, &empty_context()), 2 << 20);
}

#[test]
fn join_is_refused_before_it_allocates() {
    let megabyte = doubled(20);
    let ten = format!("{megabyte}{}", format!(".combine({megabyte})").repeat(9));
    refused(&format!("({ten}).join('')"), &empty_context());

    let four = format!("{megabyte}{}", format!(".combine({megabyte})").repeat(3));
    assert_eq!(
        evaluated_len(&format!("({four}).join('-')"), &empty_context()),
        (4 << 20) + 3
    );
}

#[test]
fn a_string_from_the_data_passes_through_whatever_its_size() {
    let family = "z".repeat(LIMIT + 1024);
    let patient: helios_fhir::r4::Patient = serde_json::from_value(serde_json::json!({
        "resourceType": "Patient",
        "id": "p1",
        "name": [{ "family": family }]
    }))
    .unwrap();
    let context = EvaluationContext::new(vec![FhirResource::R4(Box::new(
        helios_fhir::r4::Resource::Patient(Box::new(patient)),
    ))]);

    for expression in [
        "name.family",
        "name.family.first()",
        "name.family.upper()",
        "name.family.join('')",
        "name.family.replace('q', 'r')",
        "name.family.replaceMatches('q', 'r')",
    ] {
        assert_eq!(
            evaluated_len(expression, &context),
            LIMIT + 1024,
            "{expression}"
        );
    }
    assert_eq!(
        evaluate_expression("name.family.length()", &context).unwrap(),
        evaluate_expression(&format!("{}", LIMIT + 1024), &context).unwrap()
    );

    refused("name.family + 'x'", &context);
}
