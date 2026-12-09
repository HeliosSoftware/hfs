//! `+` and `-` on Quantities, a Quantity and a plain number in `=`, and the
//! operand types of `&` (upstream `testQuantityArithmetic` and
//! `testResultTypes88`, FHIR/fhir-test-cases@a8cff5e8).
//!
//! The dimensions of the two Quantities have to be the same, not the units,
//! and the result is in the more granular unit. A plain number, or a unit of
//! `'1'`, counts in the other side's unit when that unit has a dimension.
//! Calendar years and months only go with each other.

use std::str::FromStr;

use helios_fhir::FhirResource;
use helios_fhir::r4::Observation;
use helios_fhirpath::{EvaluationContext, evaluate_expression};
use helios_fhirpath_support::EvaluationResult;
use rust_decimal::Decimal;
use serde_json::json;

fn empty_context() -> EvaluationContext {
    EvaluationContext::new_empty_with_default_version()
}

/// An Observation whose value is the FHIR Quantity `185 '[lb_av]'`.
fn observation_context() -> EvaluationContext {
    let observation: Observation = serde_json::from_value(json!({
        "resourceType": "Observation",
        "id": "example",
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
    let resource = FhirResource::R4(Box::new(helios_fhir::r4::Resource::Observation(Box::new(
        observation,
    ))));
    EvaluationContext::new(vec![resource])
}

fn eval(expression: &str, context: &EvaluationContext) -> EvaluationResult {
    evaluate_expression(expression, context)
        .unwrap_or_else(|error| panic!("{expression} failed: {error}"))
}

/// The expression gives one System.Quantity with this value and unit.
fn assert_quantity(expression: &str, value: &str, unit: &str) {
    assert_quantity_in(expression, &empty_context(), value, unit);
}

fn assert_quantity_in(expression: &str, context: &EvaluationContext, value: &str, unit: &str) {
    match eval(expression, context) {
        EvaluationResult::Quantity(actual, actual_unit, type_info, _) => {
            assert_eq!(
                (actual, actual_unit.as_str()),
                (Decimal::from_str(value).unwrap(), unit),
                "{expression}"
            );
            let type_info = type_info.unwrap_or_else(|| panic!("{expression}: no type"));
            assert_eq!(
                (type_info.namespace.as_str(), type_info.name.as_str()),
                ("System", "Quantity"),
                "{expression}"
            );
        }
        other => panic!("{expression}: expected {value} '{unit}', got {other:?}"),
    }
}

fn assert_empty(expression: &str) {
    assert_eq!(
        eval(expression, &empty_context()),
        EvaluationResult::Empty,
        "{expression}"
    );
}

fn assert_boolean(expression: &str, expected: bool) {
    assert_eq!(
        eval(expression, &empty_context()),
        EvaluationResult::boolean(expected),
        "{expression}"
    );
}

fn assert_error(expression: &str) {
    let outcome = evaluate_expression(expression, &empty_context());
    assert!(
        outcome.is_err(),
        "{expression}: expected an error, got {outcome:?}"
    );
}

#[test]
fn the_same_unit_adds_and_subtracts() {
    assert_quantity("1 'mg' + 2 'mg'", "3", "mg");
    assert_quantity("5 'mg' - 2 'mg'", "3", "mg");
    assert_quantity("2 'mg' - 5 'mg'", "-3", "mg");
    assert_quantity("1.5 'mg' + 2.25 'mg'", "3.75", "mg");
    assert_quantity("1 '1' + 1", "2", "1");
    assert_quantity("1 '1' - 3 '1'", "-2", "1");
}

#[test]
fn different_units_of_one_dimension_give_the_more_granular_unit() {
    assert_quantity("3 'm' + 3 'cm'", "303", "cm");
    assert_quantity("3 'm' - 3 'cm'", "297", "cm");
    assert_quantity("3 'cm' + 3 'm'", "303", "cm");
    assert_quantity("3 'cm' - 3 'm'", "-297", "cm");
    assert_quantity("1 'mg' + 2 'ug'", "1002", "ug");
    assert_quantity("1 'g' - 1 'mg'", "999", "mg");
    assert_quantity("1 'kg' + 1 'g'", "1001", "g");
    assert_quantity("1 'L' + 1 'mL'", "1001", "mL");
    assert_quantity("1 'h' + 30 'min'", "90", "min");
    assert_quantity("1 'g/L' + 1 'mg/dL'", "101", "mg/dL");
    assert_boolean("(3 'm' + 3 'cm') = 3.03 'm'", true);
    assert_boolean("(1 'kg' - 1 'g') ~ 999 'g'", true);
}

#[test]
fn different_dimensions_and_invalid_units_give_empty() {
    for expression in [
        "1 'mg' + 1 'cm'",
        "1 'mg' - 1 'cm'",
        "1 'm' + 1 'm2'",
        "1 'kg' + 1 'L'",
        "1 'mg' + 1 'zz'",
        "1 'zz' - 1 'mg'",
        "2 '{tablets}' + 1 'mg'",
        "{} + 1 'mg'",
        "1 'mg' - {}",
    ] {
        assert_empty(expression);
    }
}

#[test]
fn calendar_durations_from_week_down_are_the_ucum_units() {
    assert_boolean("(1 day + 2 days) = 3 days", true);
    assert_boolean("(3 days - 1 day) = 2 days", true);
    assert_boolean("(1 day + 12 hours) = 36 hours", true);
    assert_boolean("(1 week + 1 day) = 8 days", true);
    assert_boolean("(1 day + 12 'h') = 36 'h'", true);
    assert_boolean("(1 hour - 30 minutes) = 30 minutes", true);
    assert_quantity("1 hour - 30 minutes", "30", "minutes");
    assert_quantity("3 days - 1 day", "2", "days");
}

#[test]
fn calendar_years_and_months_only_go_with_each_other() {
    assert_boolean("(1 year + 1 year) = 2 years", true);
    assert_boolean("(2 years - 1 year) = 1 year", true);
    assert_boolean("(1 year + 6 months) = 18 months", true);
    assert_quantity("1 year + 6 months", "18", "months");
    assert_quantity("1 year - 6 months", "6", "months");
    for expression in [
        "1 year + 1 day",
        "1 day + 1 year",
        "1 month - 1 week",
        "1 year + 1 'a'",
        "1 'a' - 1 year",
        "1 month + 1 'mo'",
        "1 year + 1 'd'",
    ] {
        assert_empty(expression);
    }
}

#[test]
fn a_plain_number_counts_in_the_other_sides_unit() {
    assert_quantity("1 'mg' + 1", "2", "mg");
    assert_quantity("1 + 1 'mg'", "2", "mg");
    assert_quantity("3 'mg' - 1", "2", "mg");
    assert_quantity("1 - 3 'mg'", "-2", "mg");
    assert_quantity("1.5 + 1 'mg'", "2.5", "mg");
    assert_quantity("1 'mg' - 0.25", "0.75", "mg");
    assert_quantity("1 'mg' + 1 '1'", "2", "mg");
    assert_quantity("1 '1' + 1 'mg'", "2", "mg");
    assert_boolean("(1 day + 1) = 2 days", true);
    assert_boolean("(1 year + 1) = 2 years", true);
    assert_boolean("(1 'mg' + 1) is System.Quantity", true);
}

#[test]
fn a_number_and_a_unit_without_a_dimension_convert_as_ucum_has_it() {
    assert_quantity("5 '%' + 1", "105", "%");
    assert_quantity("5 '%' + 1 '1'", "105", "%");
    assert_quantity("50 '%' - 0.25", "25", "%");
    assert_quantity("1 '10*3' + 1", "1001", "1");
    assert_quantity("2 '{tablets}' + 1", "3", "{tablets}");
    assert_quantity("1 + 2 '{tablets}'", "3", "{tablets}");
}

#[test]
fn a_number_is_not_equal_to_a_quantity_with_a_dimension() {
    assert_boolean("1 'mg' = 1", false);
    assert_boolean("1 = 1 'mg'", false);
    assert_boolean("1 'mg' = 1.0", false);
    assert_boolean("1.0 = 1 'mg'", false);
    assert_boolean("1 'mg' != 1", true);
    assert_boolean("1 'mg' ~ 1", false);
    // A unit of '1' is the number.
    assert_boolean("1 '1' = 1", true);
    // Ordering still needs commensurable units, and two Quantities that are
    // not commensurable are still not comparable for equality.
    assert_empty("1 'mg' > 0");
    assert_empty("1 'mg' = 1 'cm'");
}

#[test]
fn the_result_is_a_system_quantity() {
    assert_boolean("(1 'mg' + 2 'mg') is System.Quantity", true);
    assert_boolean("(1 'mg' + 2 'mg') is FHIR.Quantity", false);
    assert_boolean("(1 'mg' + 2 'mg') is Quantity", false);
    assert_boolean("(1 day + 2 days) is System.Quantity", true);
    assert_boolean("(1 'mg' - 2 'mg').type().namespace = 'System'", true);
}

#[test]
fn a_fhir_quantity_adds_and_subtracts_as_a_system_quantity() {
    let context = observation_context();
    assert_quantity_in(
        "Observation.value + 15 '[lb_av]'",
        &context,
        "200",
        "[lb_av]",
    );
    assert_quantity_in(
        "Observation.value - 185 '[lb_av]'",
        &context,
        "0",
        "[lb_av]",
    );
    assert_quantity_in(
        "15 '[lb_av]' + Observation.value",
        &context,
        "200",
        "[lb_av]",
    );
    assert_quantity_in(
        "Observation.value + Observation.value",
        &context,
        "370",
        "[lb_av]",
    );
    assert_quantity_in("Observation.value + 1", &context, "186", "[lb_av]");
    for (expression, expected) in [
        (
            "(Observation.value + 15 '[lb_av]') is System.Quantity",
            true,
        ),
        ("(Observation.value + 15 '[lb_av]') is FHIR.Quantity", false),
        // 1 kg is about 2.2046 lb, and [lb_av] is the more granular unit.
        (
            "(Observation.value + 1 'kg') > 187.2 '[lb_av]' and (Observation.value + 1 'kg') < 187.3 '[lb_av]'",
            true,
        ),
        // 185 lb is about 83.91 kg.
        (
            "(Observation.value - 1 'kg') > 82.9 'kg' and (Observation.value - 1 'kg') < 83 'kg'",
            true,
        ),
    ] {
        assert_eq!(
            eval(expression, &context),
            EvaluationResult::boolean(expected),
            "{expression}"
        );
    }
    assert_eq!(
        eval("Observation.value + 1 'cm'", &context),
        EvaluationResult::Empty
    );
}

#[test]
fn the_wrong_operand_types_are_refused() {
    for expression in [
        "1 'mg' + 'a'",
        "'a' + 1 'mg'",
        "1 'mg' - true",
        "(1 'mg' | 2 'mg') + 1 'mg'",
        "1 'mg' div 2",
        "1 'mg' mod 2",
        "@2015-01-01 + 1",
    ] {
        assert_error(expression);
    }
}

#[test]
fn concatenation_is_for_strings() {
    let context = empty_context();
    assert_eq!(
        eval("'a' & 'b'", &context),
        EvaluationResult::string("ab".to_string())
    );
    assert_eq!(
        eval("'a' & {}", &context),
        EvaluationResult::string("a".to_string())
    );
    assert_eq!(
        eval("{} & {}", &context),
        EvaluationResult::string(String::new())
    );
    for expression in [
        "1 & 'a'",
        "'a' & 1",
        "(1 & 'a') is String",
        "1 'mg' & 'a'",
        "1.5 & 'a'",
        "true & 'a'",
        "@2015-01-01 & 'a'",
        "(1 | 2 | 3) & 'b'",
    ] {
        assert_error(expression);
    }
}
