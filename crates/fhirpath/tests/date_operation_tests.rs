use helios_fhirpath::date_operation::{apply_date_type_operation, parse_date_literal};
use helios_fhirpath_support::EvaluationResult;

#[test]
fn test_date_literals_with_is() {
    // For now, skip this test as the direct evaluation via evaluate function
    // is not yet fully supported for date literal 'is' operations.
    // We'll focus on the direct function tests instead.
}

#[test]
fn test_explicit_date_operations() {
    // Test direct date operation handling
    let date_literal = EvaluationResult::string("@2015".to_string());
    let result = apply_date_type_operation(&date_literal, "is", "Date", None).unwrap();
    assert_eq!(result, EvaluationResult::boolean(true));

    let datetime_literal = EvaluationResult::string("@2015T".to_string());
    let result = apply_date_type_operation(&datetime_literal, "is", "DateTime", None).unwrap();
    assert_eq!(result, EvaluationResult::boolean(true));

    let time_literal = EvaluationResult::string("@T14".to_string());
    let result = apply_date_type_operation(&time_literal, "is", "Time", None).unwrap();
    assert_eq!(result, EvaluationResult::boolean(true));
}

#[test]
fn test_date_parsing() {
    // Test parsing date literals
    let result = parse_date_literal("@2015").unwrap();
    assert_eq!(result, EvaluationResult::date("2015-01-01".to_string()));

    let result = parse_date_literal("@2015-02").unwrap();
    assert_eq!(result, EvaluationResult::date("2015-02-01".to_string()));

    let result = parse_date_literal("@2015-02-04").unwrap();
    assert_eq!(result, EvaluationResult::date("2015-02-04".to_string()));

    let result = parse_date_literal("@2015T").unwrap();
    assert!(matches!(result, EvaluationResult::DateTime(_, Some(_), _)));

    let result = parse_date_literal("@T14").unwrap();
    assert_eq!(result, EvaluationResult::time("14:00:00".to_string()));
}

// Calendar year and month arithmetic (#4111). FHIRPath, Date/Time Arithmetic:
// for `year` "if the month and day of the date or time value is not a valid
// date in the resulting year, the last day of the calendar month is used", and
// for `month` "if the resulting date is not a valid date in the resulting
// year, the last day of the resulting calendar month is used". Both rows apply
// to Date and DateTime, and the UCUM units 'a' and 'mo' signal an error.

mod calendar_arithmetic {
    use helios_fhirpath::evaluate_expression;
    use helios_fhirpath::evaluator::EvaluationContext;
    use helios_fhirpath_support::EvaluationResult;

    fn assert_equals(expression: &str, expected: &str) {
        let context = EvaluationContext::new_empty_with_default_version();
        let check = format!("({expression}) = {expected}");
        let result = evaluate_expression(&check, &context)
            .unwrap_or_else(|e| panic!("{check} failed: {e:?}"));
        if result != EvaluationResult::boolean(true) {
            let actual = evaluate_expression(expression, &context);
            panic!("{expression}: expected {expected}, got {actual:?}");
        }
    }

    fn assert_error(expression: &str) {
        let context = EvaluationContext::new_empty_with_default_version();
        let result = evaluate_expression(expression, &context);
        assert!(
            result.is_err(),
            "{expression}: expected an error, got {result:?}"
        );
    }

    #[test]
    fn adding_years_to_feb_29_on_a_date_uses_feb_28() {
        assert_equals("@2024-02-29 + 18 years", "@2042-02-28");
        assert_equals("@2020-02-29 + 1 year", "@2021-02-28");
        assert_equals("@2020-02-29 - 1 year", "@2019-02-28");
        assert_equals("@2020-02-29 + 4 years", "@2024-02-29");
        assert_equals("@2020-02-29 + 12 months", "@2021-02-28");
        assert_equals("@2020-02-29 - 12 months", "@2019-02-28");
    }

    #[test]
    fn date_month_arithmetic_clamps_to_the_last_day_of_the_month() {
        assert_equals("@2021-01-31 + 1 month", "@2021-02-28");
        assert_equals("@2020-01-31 + 1 month", "@2020-02-29");
        assert_equals("@2020-03-31 - 1 month", "@2020-02-29");
        assert_equals("@2020-05-31 + 1 month", "@2020-06-30");
        assert_equals("@2020-01-15 + 25 months", "@2022-02-15");
        assert_equals("@2020-01-15 - 25 months", "@2017-12-15");
        // The decimal portion is ignored above seconds.
        assert_equals("@2020-01-15 + 1.9 months", "@2020-02-15");
        assert_equals("@2020-01-15 + 1.9 years", "@2021-01-15");
    }

    #[test]
    fn datetime_years_are_calendar_years_not_365_days() {
        assert_equals("@2024-01-01T00:00:00Z + 1 year", "@2025-01-01T00:00:00Z");
        assert_equals("@2020-01-01T00:00:00Z + 10 years", "@2030-01-01T00:00:00Z");
        assert_equals("@2020-02-29T08:30:00Z + 1 year", "@2021-02-28T08:30:00Z");
        assert_equals("@2020-02-29T08:30:00Z - 1 year", "@2019-02-28T08:30:00Z");
        assert_equals(
            "@2024-01-01T00:00:00Z + 1 year = @2025-01-01T00:00:00Z",
            "true",
        );
    }

    #[test]
    fn datetime_months_are_calendar_months_not_30_days() {
        assert_equals("@2024-01-15T09:00:00Z + 6 months", "@2024-07-15T09:00:00Z");
        assert_equals("@2020-01-31T10:00:00Z + 1 month", "@2020-02-29T10:00:00Z");
        assert_equals("@2021-01-31T10:00:00Z + 1 month", "@2021-02-28T10:00:00Z");
        assert_equals("@2020-03-31T10:00:00Z - 1 month", "@2020-02-29T10:00:00Z");
        assert_equals(
            "@2020-12-15T23:59:59.250Z + 1 month",
            "@2021-01-15T23:59:59.250Z",
        );
    }

    #[test]
    fn datetime_calendar_arithmetic_keeps_the_offset_and_precision() {
        assert_equals(
            "@2020-01-31T10:00:00+05:00 + 1 month",
            "@2020-02-29T10:00:00+05:00",
        );
        assert_equals(
            "@2020-01-31T10:00:00-07:00 - 2 years",
            "@2018-01-31T10:00:00-07:00",
        );
        assert_equals("@2020-01-31T10:00 + 1 month", "@2020-02-29T10:00");
        assert_equals("@2020-01-31T10 + 1 month", "@2020-02-29T10");
    }

    #[test]
    fn ucum_definite_years_and_months_are_errors_on_date_and_datetime() {
        assert_error("@2020-01-15 + 1 'a'");
        assert_error("@2020-01-15 + 1 'mo'");
        assert_error("@2020-01-15T10:00:00Z + 1 'a'");
        assert_error("@2020-01-15T10:00:00Z + 1 'mo'");
        assert_error("@2020-01-15T10:00:00Z - 1 'a'");
        assert_error("@2020-01-15T10:00:00Z - 1 'mo'");
    }

    #[test]
    fn day_and_smaller_units_are_unchanged() {
        assert_equals("@2020-02-28 + 1 day", "@2020-02-29");
        assert_equals("@2020-02-28T12:00:00Z + 1 day", "@2020-02-29T12:00:00Z");
        assert_equals("@2020-02-28T12:00:00Z + 2 weeks", "@2020-03-13T12:00:00Z");
        assert_equals("@2020-02-28T23:00:00Z + 2 hours", "@2020-02-29T01:00:00Z");
    }
}
