//! An expression cannot build a collection above the evaluator's item limit
//! (1,000,000 items). `combine()` inside `aggregate()` doubles a collection at
//! each step and chained `select()` calls multiply it, so a short expression
//! used to ask for gigabytes, and the failed allocation aborted the process
//! (#3494). The two expressions upstream keeps for this in the `hacker` group
//! of `tests-fhir-r5.xml` are evaluated here.

use helios_fhir::FhirResource;
use helios_fhirpath::{EvaluationContext, EvaluationResult, evaluate_expression};

const LIMIT: i64 = 1_000_000;

/// `testHackerCollectionCombine`: a collection doubled 29 times.
const HACKER_COLLECTION_COMBINE: &str = "(1|2|3|4|5|6|7|8|9|10|11|12|13|14|15|16|17|18|19|20|21|22|23|24|25|26|27|28|29|30).aggregate(iif($total.empty(), {} | 1, $total.combine($total))).count()";

/// `testHackerCollectionDescendants`: the fourth power of the number of
/// descendants of the resource.
const HACKER_COLLECTION_DESCENDANTS: &str = "Patient.descendants().select(%resource.descendants()).select(%resource.descendants()).select(%resource.descendants()).count()";

fn empty_context() -> EvaluationContext {
    EvaluationContext::new(vec![])
}

/// A Patient with few descendants, nearly all of them short strings, so that
/// a collection of them stays small in memory.
fn patient_context() -> EvaluationContext {
    let given: Vec<String> = (0..38).map(|n| format!("g{n}")).collect();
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

fn refused(expression: &str, context: &EvaluationContext) -> String {
    match evaluate_expression(expression, context) {
        Err(error) => {
            let message = error.to_string();
            assert!(
                message.contains("would build a collection of more than 1000000 items"),
                "{expression}: {message}"
            );
            message
        }
        Ok(result) => panic!(
            "expected a refusal of {expression}, got {} items",
            result.count()
        ),
    }
}

fn integer(expression: &str, context: &EvaluationContext) -> i64 {
    let result = evaluate_expression(expression, context).expect("evaluates");
    match &result {
        EvaluationResult::Integer(value, _, _) => *value,
        EvaluationResult::Collection { items, .. } if items.len() == 1 => match &items[0] {
            EvaluationResult::Integer(value, _, _) => *value,
            other => panic!("{expression}: expected an integer, got {other:?}"),
        },
        other => panic!("{expression}: expected an integer, got {other:?}"),
    }
}

/// `'a'` doubled `steps` times: a string of 2^`steps` bytes.
fn doubled(steps: usize) -> String {
    format!("'a'{}", ".select($this + $this)".repeat(steps))
}

/// A collection doubled `steps` times from one item: 2^`steps` items.
fn doubled_collection(steps: usize) -> String {
    let numbers: Vec<String> = (0..=steps).map(|n| n.to_string()).collect();
    format!(
        "({}).aggregate($total.combine($total))",
        numbers.join(" | ")
    )
}

#[test]
fn combine_in_aggregate_is_refused() {
    let message = refused(HACKER_COLLECTION_COMBINE, &empty_context());
    assert!(message.contains("'combine'"), "{message}");
}

#[test]
fn descendants_multiplied_by_select_is_refused() {
    let context = patient_context();
    let descendants = integer("Patient.descendants().count()", &context);
    assert!(
        descendants.pow(4) > LIMIT && descendants.pow(3) < LIMIT / 4,
        "the fixture has {descendants} descendants"
    );
    let message = refused(HACKER_COLLECTION_DESCENDANTS, &context);
    assert!(message.contains("'select'"), "{message}");
}

#[test]
fn a_collection_under_the_limit_is_built() {
    let context = patient_context();
    assert_eq!(
        integer(&format!("{}.count()", doubled_collection(17)), &context),
        1 << 17
    );

    let descendants = integer("Patient.descendants().count()", &context);
    assert_eq!(
        integer(
            "Patient.descendants().select(%resource.descendants()).select(%resource.descendants()).count()",
            &context
        ),
        descendants.pow(3)
    );
}

#[test]
fn split_and_to_chars_are_refused_before_they_allocate() {
    let context = empty_context();
    let two_megabytes = doubled(21);
    let message = refused(&format!("{two_megabytes}.split('').count()"), &context);
    assert!(message.contains("'split'"), "{message}");
    refused(&format!("{two_megabytes}.split('a').count()"), &context);
    let message = refused(&format!("{two_megabytes}.toChars().count()"), &context);
    assert!(message.contains("'toChars'"), "{message}");

    let kilobyte = doubled(10);
    assert_eq!(
        integer(&format!("{kilobyte}.split('').count()"), &context),
        1 << 10
    );
    assert_eq!(
        integer(&format!("{kilobyte}.split('a').count()"), &context),
        (1 << 10) + 1
    );
    assert_eq!(
        integer(&format!("{kilobyte}.toChars().count()"), &context),
        1 << 10
    );
}
