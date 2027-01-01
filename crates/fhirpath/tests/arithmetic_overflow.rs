//! Arithmetic whose result is outside the representable range ends as an
//! ordinary evaluation result (empty or an overflow error), never a panic.
//! Decimal `+ - * div mod`, `power()`, Integer `div`/`mod` of the minimum
//! value by -1, date and time durations, `highBoundary` and `sum()` used
//! operations that panic on overflow, and a stored SearchParameter using one
//! failed every later write of its base type in the tenant.

use helios_fhirpath::EvaluationResult;
use helios_fhirpath::evaluate_expression;
use helios_fhirpath::evaluator::EvaluationContext;

const DECIMAL_MAX: &str = "79228162514264337593543950335.0";

fn evaluates_without_panicking(expression: &str) {
    let outcome = std::panic::catch_unwind(|| {
        let context = EvaluationContext::new_empty_with_default_version();
        let _ = evaluate_expression(expression, &context);
    });
    assert!(outcome.is_ok(), "{expression} panicked");
}

#[test]
fn decimal_arithmetic_past_the_range_does_not_panic() {
    for expression in [
        format!("{DECIMAL_MAX} * 2"),
        format!("{DECIMAL_MAX} * 2.5"),
        format!("{DECIMAL_MAX} + 1.0"),
        format!("{DECIMAL_MAX} + 1"),
        format!("(-{DECIMAL_MAX}) - 1.0"),
        format!("(-{DECIMAL_MAX}) - 1"),
        format!("{DECIMAL_MAX} div 0.5"),
        format!("{DECIMAL_MAX} 'mg' * 2"),
        format!("{DECIMAL_MAX} 'mg' + {DECIMAL_MAX} 'mg'"),
        format!("({DECIMAL_MAX} | 1.5).sum()"),
        format!("{DECIMAL_MAX}.highBoundary(0)"),
        format!("(-{DECIMAL_MAX}).lowBoundary(0)"),
        format!("(-{DECIMAL_MAX}).lowBoundary()"),
        format!("{DECIMAL_MAX}.highBoundary()"),
        "(-0.0000000000000000001).highBoundary(25)".to_string(),
        format!("{DECIMAL_MAX}.sqrt()"),
        format!("{DECIMAL_MAX} 'mg'.sqrt()"),
    ] {
        evaluates_without_panicking(&expression);
    }
}

#[test]
fn power_past_the_range_does_not_panic() {
    for expression in ["10.power(30)", "2.power(99)", "10.5.power(40)"] {
        evaluates_without_panicking(expression);
    }
}

#[test]
fn power_within_the_range_is_unchanged() {
    let context = EvaluationContext::new_empty_with_default_version();
    let result = evaluate_expression("2.power(10)", &context).expect("evaluates");
    assert!(format!("{result:?}").contains("1024"), "{result:?}");
    // An Integer result past the 32-bit Integer range is empty
    // (fhir-test-cases testIntegerPowerAndTimeKeys8); a Decimal base keeps it.
    let result = evaluate_expression("10.power(28)", &context).expect("evaluates");
    assert!(matches!(result, EvaluationResult::Empty), "{result:?}");
    let result = evaluate_expression("10.0.power(28)", &context).expect("evaluates");
    assert!(
        format!("{result:?}").contains("10000000000000000000000000000"),
        "{result:?}"
    );
}

#[test]
fn integer_division_of_the_minimum_by_minus_one_does_not_panic() {
    for expression in [
        "(-9223372036854775807 - 1) div -1",
        "(-9223372036854775807 - 1) mod -1",
    ] {
        evaluates_without_panicking(expression);
    }
}

#[test]
fn durations_past_the_calendar_range_do_not_panic() {
    for expression in [
        "@2020-01-01 + 1000000000000000 days",
        "@2020-01-01 + 1000000000000000 weeks",
        "@2020-01-01T00:00:00 + 1000000000000000 days",
        "@2020-01-01T00:00:00 + 100000000000000000 years",
        "@2020-01-01T00:00:00 + 1000000000000 'ms'",
        "@T10:00 + 100000000000000000000 hours",
    ] {
        evaluates_without_panicking(expression);
    }
}

/// The square root of the largest decimal fits, although the first Newton
/// step's sum does not: 2^96 - 1 has the root 2^48 to eight places.
#[test]
fn sqrt_at_the_top_of_the_range_keeps_its_value() {
    let context = EvaluationContext::new_empty_with_default_version();
    let result =
        evaluate_expression(&format!("{DECIMAL_MAX}.sqrt()"), &context).expect("evaluates");
    assert!(
        format!("{result:?}").contains("281474976710656.00000000"),
        "{result:?}"
    );
    let result = evaluate_expression("2.sqrt()", &context).expect("evaluates");
    assert!(format!("{result:?}").contains("1.41421356"), "{result:?}");
}

/// The Debug form of what `expression` evaluates to.
fn evaluated(expression: &str) -> String {
    let context = EvaluationContext::new_empty_with_default_version();
    format!(
        "{:?}",
        evaluate_expression(expression, &context).expect(expression)
    )
}

fn assert_empty(expression: &str) {
    assert_eq!(evaluated(expression), "Empty", "{expression}");
}

fn assert_true(expression: &str) {
    assert!(
        evaluated(expression).starts_with("Boolean(true"),
        "{expression}"
    );
}

// An Integer is a 32-bit signed value (#3458).
#[test]
fn integer_arithmetic_past_the_integer_range_is_empty() {
    for expression in [
        "(-2147483647 - 1) div -1",
        "2147483647 + 1",
        "-2147483647 - 2",
        "65536 * 32768",
        "-(-2147483647 - 1)",
        "4294967296.0 div 1.0",
    ] {
        assert_empty(expression);
    }
}

#[test]
fn integer_arithmetic_at_the_bounds_of_the_range_is_kept() {
    for expression in [
        "2147483646 + 1 = 2147483647",
        "-2147483647 - 1 = -2147483648",
        "(-2147483647 - 1) div 1 = -2147483647 - 1",
        "(-2147483647 - 1) mod -1 = 0",
        "65536 * 32767 = 2147418112",
        "-(2147483647) = -2147483647",
        "2147483647.0 div 1.0 = 2147483647",
    ] {
        assert_true(expression);
    }
}

#[test]
fn a_string_outside_the_integer_range_is_not_an_integer() {
    for expression in [
        "'2147483647'.convertsToInteger()",
        "'-2147483648'.convertsToInteger()",
        "'2147483648'.convertsToInteger().not()",
        "'-2147483649'.convertsToInteger().not()",
        "'-9999999999'.convertsToInteger().not()",
        "'2147483647'.toInteger() = 2147483647",
        "'-2147483648'.toInteger() = -2147483648",
        "2147483648.0.convertsToInteger().not()",
    ] {
        assert_true(expression);
    }
    assert_empty("'2147483648'.toInteger()");
    assert_empty("'-2147483649'.toInteger()");
}

#[test]
fn a_long_keeps_its_64_bit_range() {
    for expression in [
        "'9999999999'.convertsToLong()",
        "'9999999999'.toLong() + 1 = 10000000000",
        "'9999999999'.toLong() div 1 = 9999999999",
        "'9999999999'.toLong().convertsToInteger().not()",
    ] {
        assert_true(expression);
    }
    assert_empty("'9999999999'.toLong().toInteger()");
}
