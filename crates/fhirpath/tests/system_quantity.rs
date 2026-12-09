//! The `value` and `unit` of a System.Quantity, and a FHIR Quantity that has
//! only unit text against a quantity with a unit code (upstream
//! `testSystemQuantity`, `testLessThan33`, `testLessOrEqual30` and
//! `testGreaterThan30`, FHIR/fhir-test-cases@feda1833).
//!
//! A System.Quantity has a `value` (a Decimal) and a `unit` (a String: the
//! UCUM code, or a calendar duration keyword), whether it is a literal or the
//! result of an operator or of `toQuantity()`. The display `unit` of a FHIR
//! Quantity is text, not a code: with no `code` beside it, the quantity does
//! not compare with, equal or add to one that has a unit code.

use std::str::FromStr;

use helios_fhir::FhirResource;
use helios_fhir::r4::{Observation, Parameters};
use helios_fhirpath::{EvaluationContext, evaluate_expression};
use helios_fhirpath_support::EvaluationResult;
use rust_decimal::Decimal;
use serde_json::json;

fn empty_context() -> EvaluationContext {
    EvaluationContext::new_empty_with_default_version()
}

/// An Observation whose value is the FHIR Quantity `185 '[lb_av]'`, shown as `lbs`.
fn observation_context() -> EvaluationContext {
    let observation: Observation = serde_json::from_value(json!({
        "resourceType": "Observation",
        "status": "final",
        "code": { "text": "Body weight" },
        "valueQuantity": {
            "value": 185,
            "unit": "lbs",
            "system": "http://unitsofmeasure.org",
            "code": "[lb_av]"
        }
    }))
    .unwrap();
    EvaluationContext::new(vec![FhirResource::R4(Box::new(
        helios_fhir::r4::Resource::Observation(Box::new(observation)),
    ))])
}

/// Quantities by position: 0 and 1 have no unit, 2 and 3 are `1 tablets` as
/// text, 4 is `10 mg` as text, 5 is `1 mg/dL` as text and 6 is `2 mg/dL` with
/// the UCUM code.
fn quantities_context() -> EvaluationContext {
    let ucum = "http://unitsofmeasure.org";
    let parameters: Parameters = serde_json::from_value(json!({
        "resourceType": "Parameters",
        "parameter": [
            { "name": "no-unit", "valueQuantity": { "value": 1 } },
            { "name": "no-unit-2", "valueQuantity": { "value": 1 } },
            { "name": "tablets", "valueQuantity": { "value": 1, "unit": "tablets" } },
            { "name": "tablets-2", "valueQuantity": { "value": 1, "unit": "tablets" } },
            { "name": "text-mg", "valueQuantity": { "value": 10, "unit": "mg" } },
            { "name": "text-mg-dl", "valueQuantity": { "value": 1, "unit": "mg/dL" } },
            { "name": "code-mg-dl", "valueQuantity":
                { "value": 2, "unit": "mg/dL", "system": ucum, "code": "mg/dL" } }
        ]
    }))
    .unwrap();
    EvaluationContext::new(vec![FhirResource::R4(Box::new(
        helios_fhir::r4::Resource::Parameters(Box::new(parameters)),
    ))])
}

fn eval(expression: &str, context: &EvaluationContext) -> EvaluationResult {
    evaluate_expression(expression, context)
        .unwrap_or_else(|error| panic!("{expression} failed: {error}"))
}

/// The expression gives one System.String with this text.
fn assert_string_in(expression: &str, context: &EvaluationContext, expected: &str) {
    match eval(expression, context) {
        EvaluationResult::String(actual, type_info, _) => {
            assert_eq!(actual, expected, "{expression}");
            let type_info = type_info.unwrap_or_else(|| panic!("{expression}: no type"));
            assert_eq!(type_info.namespace, "System", "{expression}");
        }
        other => panic!("{expression}: expected the string {expected:?}, got {other:?}"),
    }
}

fn assert_string(expression: &str, expected: &str) {
    assert_string_in(expression, &empty_context(), expected);
}

/// The expression gives one System.Decimal with this value.
fn assert_decimal(expression: &str, expected: &str) {
    match eval(expression, &empty_context()) {
        EvaluationResult::Decimal(actual, type_info, _) => {
            assert_eq!(actual, Decimal::from_str(expected).unwrap(), "{expression}");
            let type_info = type_info.unwrap_or_else(|| panic!("{expression}: no type"));
            assert_eq!(type_info.namespace, "System", "{expression}");
        }
        other => panic!("{expression}: expected the decimal {expected}, got {other:?}"),
    }
}

fn assert_boolean_in(expression: &str, context: &EvaluationContext, expected: bool) {
    assert_eq!(
        eval(expression, context),
        EvaluationResult::boolean(expected),
        "{expression}"
    );
}

fn assert_empty_in(expression: &str, context: &EvaluationContext) {
    assert_eq!(
        eval(expression, context),
        EvaluationResult::Empty,
        "{expression}"
    );
}

#[test]
fn a_literal_has_a_value_and_a_unit() {
    assert_decimal("(3 'mg').value", "3");
    assert_decimal("(2.50 'mg').value", "2.50");
    assert_string("(3 'mg').unit", "mg");
    assert_string("(3 days).unit", "days");
    assert_string("(1 day).unit", "day");
    assert_string("(2 '{tablets}').unit", "{tablets}");
}

#[test]
fn value_is_a_decimal_and_unit_is_a_string() {
    let context = empty_context();
    assert_boolean_in("(3 'mg').value is Decimal", &context, true);
    assert_boolean_in("(3 'mg').value is Integer", &context, false);
    assert_boolean_in("(3 'mg').unit is String", &context, true);
    assert_boolean_in("(3 'mg').value = 3", &context, true);
}

#[test]
fn any_other_member_of_a_quantity_is_an_error() {
    let context = empty_context();
    for expression in [
        "(3 'mg').code",
        "(3 'mg').system",
        "(3 'mg').comparator",
        "(1 'g' + 1 'mg').code",
        "5.toQuantity().code",
    ] {
        let error = evaluate_expression(expression, &context).unwrap_err();
        assert!(error.contains("System.Quantity"), "{expression}: {error}");
    }
    // A FHIR Quantity has them: it is FHIR content, not a System.Quantity.
    assert_eq!(
        eval("Observation.value.system", &observation_context()).to_string_value(),
        "http://unitsofmeasure.org"
    );
    assert_empty_in("Observation.value.comparator", &observation_context());
}

#[test]
fn the_result_of_an_operator_has_a_value_and_a_unit() {
    assert_decimal("(1 'g' + 1 'mg').value", "1001");
    assert_string("(1 'g' + 1 'mg').unit", "mg");
    assert_string("(2 'mg' * 3).unit", "mg");
    assert_string("(2 * 3 days).unit", "days");
    assert_boolean_in("(2 'kg' - 500 'g').value = 1500", &empty_context(), true);
}

#[test]
fn converting_a_unit_does_not_add_precision_to_the_value() {
    assert_string("(1 week + 1 day).value.toString()", "8");
    assert_string("(1 'g' + 1 'mg').value.toString()", "1001");
}

#[test]
fn the_result_of_to_quantity_has_a_value_and_a_unit() {
    assert_string("'3 \\'mg\\''.toQuantity().unit", "mg");
    assert_decimal("'3 \\'mg\\''.toQuantity().value", "3");
    assert_string("5.toQuantity().unit", "1");
    assert_decimal("5.toQuantity().value", "5");
}

#[test]
fn a_fhir_quantity_in_arithmetic_gives_its_ucum_code_as_the_unit() {
    let context = observation_context();
    assert_string_in("(Observation.value + 1 'kg').unit", &context, "[lb_av]");
    // The FHIR Quantity itself is still FHIR content: its `unit` is the text.
    assert_eq!(
        eval("Observation.value.unit", &context).to_string_value(),
        "lbs"
    );
    assert_eq!(
        eval("Observation.value.code", &context).to_string_value(),
        "[lb_av]"
    );
}

#[test]
fn a_sum_of_calendar_durations_is_in_the_plural_keyword() {
    assert_string("(4 days + 1 day).unit", "days");
    assert_string("(1 day + 4 days).unit", "days");
    assert_string("(1 year + 1 year).unit", "years");
    assert_string("(2 years - 1 year).unit", "years");
    assert_string("(1 day + 1).unit", "days");
    assert_string("(1 week + 1 day).unit", "days");
    assert_string("(1 year + 6 months).unit", "months");
    assert_string("(4 days + 1 day).toString()", "5 days");
    assert_string("(1 year + 1 year).toString()", "2 years");
}

#[test]
fn a_calendar_keyword_and_its_ucum_unit_add_in_the_ucum_unit() {
    assert_string("(4 days + 1 'd').unit", "d");
    assert_string("(4 'd' + 1 day).unit", "d");
    assert_string("(1 week - 1 'wk').unit", "wk");
    assert_decimal("(4 days + 1 'd').value", "5");
}

#[test]
fn a_calendar_year_or_month_in_a_string_is_the_ucum_unit() {
    assert_string("'1 year'.toQuantity().unit", "a");
    assert_string("'2 months'.toQuantity().unit", "mo");
    assert_string("'1 year'.toQuantity().toString()", "1 'a'");
    assert_boolean_in(
        "'1 year'.toQuantity().toString().toQuantity() = '1 year'.toQuantity()",
        &empty_context(),
        true,
    );
}

#[test]
fn a_calendar_keyword_of_a_week_or_less_in_a_string_is_kept() {
    let context = empty_context();
    assert_string("'1 day'.toQuantity().unit", "day");
    assert_string("'2 weeks'.toQuantity().unit", "weeks");
    assert_string("'1 day'.toQuantity().toString()", "1 day");
    // It is still the same quantity as the literal and as the UCUM unit.
    assert_boolean_in("'1 day'.toQuantity() = 1 day", &context, true);
    assert_boolean_in("'1 day'.toQuantity() = 1 'd'", &context, true);
    assert_boolean_in("'7 days'.toQuantity() = 1 week", &context, true);
    assert_boolean_in(
        "(@2020-01-01 + '1 day'.toQuantity()) = @2020-01-02",
        &context,
        true,
    );
}

#[test]
fn unit_text_does_not_order_against_a_unit_code() {
    let context = quantities_context();
    let text = "Parameters.parameter[5].value";
    let code = "Parameters.parameter[6].value";
    for op in ["<", "<=", ">", ">="] {
        assert_empty_in(&format!("{text} {op} {code}"), &context);
        assert_empty_in(&format!("{code} {op} {text}"), &context);
        assert_empty_in(&format!("{text} {op} 5 'mg/dL'"), &context);
        assert_empty_in(&format!("5 'mg/dL' {op} {text}"), &context);
    }
    assert_empty_in("Parameters.parameter[4].value > 5 'mg'", &context);
}

#[test]
fn unit_text_is_not_equal_or_equivalent_to_a_unit_code() {
    let context = quantities_context();
    let text = "Parameters.parameter[4].value";
    assert_empty_in(&format!("{text} = 10 'mg'"), &context);
    assert_empty_in(&format!("10 'mg' = {text}"), &context);
    assert_empty_in(&format!("{text} != 10 'mg'"), &context);
    assert_boolean_in(&format!("{text} ~ 10 'mg'"), &context, false);
    assert_boolean_in(&format!("10 'mg' ~ {text}"), &context, false);
    assert_boolean_in(&format!("{text} !~ 10 'mg'"), &context, true);
    assert_empty_in(
        "Parameters.parameter[5].value = Parameters.parameter[6].value",
        &context,
    );
}

#[test]
fn unit_text_does_not_add_to_a_unit_code() {
    let context = quantities_context();
    let text = "Parameters.parameter[4].value";
    assert_empty_in(&format!("{text} + 1 'mg'"), &context);
    assert_empty_in(&format!("1 'mg' + {text}"), &context);
    assert_empty_in(&format!("{text} - 1 'mg'"), &context);
}

#[test]
fn two_quantities_with_only_unit_text_compare_by_the_text() {
    let context = quantities_context();
    let tablets = "Parameters.parameter[2].value";
    let tablets_2 = "Parameters.parameter[3].value";
    assert_boolean_in(&format!("{tablets} <= {tablets_2}"), &context, true);
    assert_boolean_in(&format!("{tablets} < {tablets_2}"), &context, false);
    assert_boolean_in(&format!("{tablets} = {tablets_2}"), &context, true);
    assert_boolean_in(&format!("{tablets} ~ {tablets_2}"), &context, true);
    // Different text on the two sides: not comparable.
    assert_empty_in(
        &format!("{tablets} < Parameters.parameter[4].value"),
        &context,
    );
}

#[test]
fn quantities_with_unit_codes_still_compare() {
    let context = quantities_context();
    let code = "Parameters.parameter[6].value";
    assert_boolean_in(&format!("{code} > 1 'mg/dL'"), &context, true);
    assert_boolean_in(&format!("{code} = 2 'mg/dL'"), &context, true);
    assert_boolean_in(&format!("{code} ~ 2 'mg/dL'"), &context, true);
    // Two quantities with no unit at all are plain numbers to each other.
    assert_boolean_in(
        "Parameters.parameter[0].value = Parameters.parameter[1].value",
        &context,
        true,
    );
    assert_boolean_in("Observation.value > 80 'kg'", &observation_context(), true);
}
