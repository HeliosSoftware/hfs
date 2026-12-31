//! # FHIRPath Boundary Functions
//!
//! Implements functions for accessing collection boundaries: `first()`, `last()`, `tail()`, `skip()`, `take()`.

use chrono::{Datelike, NaiveDate};
use helios_fhirpath_support::{EvaluationError, EvaluationResult};
use rust_decimal::Decimal;
use std::str::FromStr;

/// Implements the FHIRPath lowBoundary() function
///
/// Returns the lowest possible value that could be represented by the input value,
/// given its precision. For example:
/// - Decimal 1.0 with precision 1 -> 0.95 (precision boundary)
/// - Date 1970-06 -> 1970-06-01 (start of month)
/// - DateTime 1970-06-01T12:34 -> 1970-06-01T12:34:00.000Z (start of minute)
/// - Time 12:34 -> 12:34:00.000 (start of minute)
///
/// # Arguments
///
/// * `invocation_base` - The input value to find the low boundary for
/// * `args` - Optional precision parameter
///
/// # Returns
///
/// * `Ok(value)` - The low boundary value with appropriate type
/// * `Ok(Empty)` - If the input is Empty or boundary cannot be determined
/// * `Err` - If an error occurs, such as when the input is a multi-item collection
pub fn low_boundary_function(
    invocation_base: &EvaluationResult,
    args: &[EvaluationResult],
) -> Result<EvaluationResult, EvaluationError> {
    // Check for singleton
    if invocation_base.count() > 1 {
        return Err(EvaluationError::SingletonEvaluationError(
            "lowBoundary requires a singleton input".to_string(),
        ));
    }

    // Get precision parameter if provided
    let precision_param = if args.is_empty() {
        None
    } else if args.len() == 1 {
        match &args[0] {
            EvaluationResult::Integer(p, _, _) => {
                // A precision outside the representable range yields empty, not an error
                // (tests-fhir-r5.xml LowBoundaryDecimal3/LowBoundaryNegDecimal3 declare no
                // expected output). Erroring on `< 0` while returning empty for `> 28` made
                // the same out-of-range condition behave two different ways (#287).
                if *p < 0 {
                    return Ok(EvaluationResult::Empty);
                }
                // rust_decimal supports up to 28 decimal places
                if *p > 28 {
                    return Ok(EvaluationResult::Empty);
                }
                Some(*p as u32)
            }
            EvaluationResult::Empty => return Ok(EvaluationResult::Empty),
            _ => {
                return Err(EvaluationError::TypeError(
                    "lowBoundary precision must be an Integer".to_string(),
                ));
            }
        }
    } else {
        return Err(EvaluationError::InvalidArity(
            "Function 'lowBoundary' expects 0 or 1 argument".to_string(),
        ));
    };

    // Handle each type according to FHIRPath boundary rules
    Ok(match invocation_base {
        EvaluationResult::Empty => EvaluationResult::Empty,
        EvaluationResult::Decimal(d, _, meta) => {
            // For decimals, the low boundary depends on the precision
            let precision = precision_param.unwrap_or(8); // Default precision is 8
            let exponent = meta.as_deref().and_then(|m| m.decimal_exponent);
            let low_bound = exponent
                .and_then(|e| positive_exponent_boundary(*d, e, precision, false))
                .unwrap_or_else(|| calculate_decimal_low_boundary(*d, precision));
            EvaluationResult::decimal(low_bound)
        }
        EvaluationResult::Integer(i, _, _) => {
            // For integers, treat as decimal
            let decimal_val = Decimal::from(*i);
            let precision = precision_param.unwrap_or(8); // Default precision is 8
            let low_bound = calculate_decimal_low_boundary(decimal_val, precision);
            EvaluationResult::decimal(low_bound)
        }
        EvaluationResult::Quantity(value, unit, _, _) => {
            // For quantities, apply boundary to the value part
            let precision = precision_param.unwrap_or(8); // Default precision is 8
            let low_bound = calculate_decimal_low_boundary(*value, precision);
            EvaluationResult::quantity(low_bound, unit.clone())
        }
        EvaluationResult::Date(date_str, _, _) => {
            // For dates, return the earliest possible date given the precision
            calculate_date_boundary(date_str, precision_param, false)?
        }
        EvaluationResult::DateTime(datetime_str, _, _) => {
            // For datetimes, return the earliest possible datetime given the precision
            calculate_datetime_boundary(datetime_str, precision_param, false)?
        }
        EvaluationResult::Time(time_str, _, _) => {
            // For times, return the earliest possible time given the precision
            calculate_time_boundary(time_str, precision_param, false)
        }
        EvaluationResult::String(s, type_info, _) => {
            // Handle FHIR primitive values that are represented as strings
            if let Some(ti) = type_info {
                match ti.name.to_lowercase().as_str() {
                    "date" => calculate_date_boundary(s, precision_param, false)?,
                    "datetime" => calculate_datetime_boundary(s, precision_param, false)?,
                    "time" => calculate_time_boundary(s, precision_param, false),
                    _ => {
                        // Fallback to pattern matching if type info doesn't match
                        if looks_like_date(s) {
                            calculate_date_boundary(s, precision_param, false)?
                        } else if looks_like_datetime(s) {
                            calculate_datetime_boundary(s, precision_param, false)?
                        } else if looks_like_time(s) {
                            calculate_time_boundary(s, precision_param, false)
                        } else {
                            EvaluationResult::Empty
                        }
                    }
                }
            } else {
                // Try to infer type from string format
                if looks_like_date(s) {
                    calculate_date_boundary(s, precision_param, false)?
                } else if looks_like_datetime(s) {
                    calculate_datetime_boundary(s, precision_param, false)?
                } else if looks_like_time(s) {
                    calculate_time_boundary(s, precision_param, false)
                } else {
                    EvaluationResult::Empty
                }
            }
        }
        // Other types don't have boundaries
        _ => EvaluationResult::Empty,
    })
}

/// Implements the FHIRPath highBoundary() function
///
/// Returns the highest possible value that could be represented by the input value,
/// given its precision. For example:
/// - Decimal 1.0 with precision 1 -> 1.05 (precision boundary)
/// - Date 1970-06 -> 1970-06-30 (end of month)
/// - DateTime 1970-06-01T12:34 -> 1970-06-01T12:34:59.999Z (end of minute)
/// - Time 12:34 -> 12:34:59.999 (end of minute)
///
/// # Arguments
///
/// * `invocation_base` - The input value to find the high boundary for
/// * `args` - Optional precision parameter
///
/// # Returns
///
/// * `Ok(value)` - The high boundary value with appropriate type
/// * `Ok(Empty)` - If the input is Empty or boundary cannot be determined
/// * `Err` - If an error occurs, such as when the input is a multi-item collection
pub fn high_boundary_function(
    invocation_base: &EvaluationResult,
    args: &[EvaluationResult],
) -> Result<EvaluationResult, EvaluationError> {
    // Check for singleton
    if invocation_base.count() > 1 {
        return Err(EvaluationError::SingletonEvaluationError(
            "highBoundary requires a singleton input".to_string(),
        ));
    }

    // Get precision parameter if provided
    let precision_param = if args.is_empty() {
        None
    } else if args.len() == 1 {
        match &args[0] {
            EvaluationResult::Integer(p, _, _) => {
                // See lowBoundary: out-of-range precision yields empty, not an error.
                // tests-fhir-r5.xml HighBoundaryDecimal3 declares no expected output (#287).
                if *p < 0 {
                    return Ok(EvaluationResult::Empty);
                }
                // rust_decimal supports up to 28 decimal places
                if *p > 28 {
                    return Ok(EvaluationResult::Empty);
                }
                Some(*p as u32)
            }
            EvaluationResult::Empty => return Ok(EvaluationResult::Empty),
            _ => {
                return Err(EvaluationError::TypeError(
                    "highBoundary precision must be an Integer".to_string(),
                ));
            }
        }
    } else {
        return Err(EvaluationError::InvalidArity(
            "Function 'highBoundary' expects 0 or 1 argument".to_string(),
        ));
    };

    // Handle each type according to FHIRPath boundary rules
    Ok(match invocation_base {
        EvaluationResult::Empty => EvaluationResult::Empty,
        EvaluationResult::Decimal(d, _, meta) => {
            // For decimals, the high boundary depends on the precision
            // Default precision is 8 for decimals
            let precision = precision_param.unwrap_or(8);
            let exponent = meta.as_deref().and_then(|m| m.decimal_exponent);
            let high_bound = exponent
                .and_then(|e| positive_exponent_boundary(*d, e, precision, true))
                .unwrap_or_else(|| calculate_decimal_high_boundary(*d, precision));
            EvaluationResult::decimal(high_bound)
        }
        EvaluationResult::Integer(i, _, _) => {
            // For integers, treat as decimal
            let decimal_val = Decimal::from(*i);
            let precision = precision_param.unwrap_or(8); // Default precision is 8
            let high_bound = calculate_decimal_high_boundary(decimal_val, precision);
            EvaluationResult::decimal(high_bound)
        }
        EvaluationResult::Quantity(value, unit, _, _) => {
            // For quantities, apply boundary to the value part
            let precision = precision_param.unwrap_or(8); // Default precision is 8
            let high_bound = calculate_decimal_high_boundary(*value, precision);
            EvaluationResult::quantity(high_bound, unit.clone())
        }
        EvaluationResult::Date(date_str, _, _) => {
            // For dates, return the latest possible date given the precision
            calculate_date_boundary(date_str, precision_param, true)?
        }
        EvaluationResult::DateTime(datetime_str, _, _) => {
            // For datetimes, return the latest possible datetime given the precision
            calculate_datetime_boundary(datetime_str, precision_param, true)?
        }
        EvaluationResult::Time(time_str, _, _) => {
            // For times, return the latest possible time given the precision
            calculate_time_boundary(time_str, precision_param, true)
        }
        EvaluationResult::String(s, type_info, _) => {
            // Handle FHIR primitive values that are represented as strings
            if let Some(ti) = type_info {
                match ti.name.to_lowercase().as_str() {
                    "date" => calculate_date_boundary(s, precision_param, true)?,
                    "datetime" => calculate_datetime_boundary(s, precision_param, true)?,
                    "time" => calculate_time_boundary(s, precision_param, true),
                    _ => {
                        // Fallback to pattern matching if type info doesn't match
                        if looks_like_date(s) {
                            calculate_date_boundary(s, precision_param, true)?
                        } else if looks_like_datetime(s) {
                            calculate_datetime_boundary(s, precision_param, true)?
                        } else if looks_like_time(s) {
                            calculate_time_boundary(s, precision_param, true)
                        } else {
                            EvaluationResult::Empty
                        }
                    }
                }
            } else {
                // Try to infer type from string format
                if looks_like_date(s) {
                    calculate_date_boundary(s, precision_param, true)?
                } else if looks_like_datetime(s) {
                    calculate_datetime_boundary(s, precision_param, true)?
                } else if looks_like_time(s) {
                    calculate_time_boundary(s, precision_param, true)
                } else {
                    EvaluationResult::Empty
                }
            }
        }
        // Other types don't have boundaries
        _ => EvaluationResult::Empty,
    })
}

/// Boundary of a decimal whose least significant digit is at `10^exponent`,
/// `exponent >= 1` (a FHIR decimal written as `9.5e2`, see
/// `PrimitiveElement::decimal_exponent`).
///
/// The value stands for anything within half a unit of that digit, so the
/// boundary is `value ± 5 * 10^(exponent - 1)`: `945`/`955` for `9.5e2`. That is a
/// whole number, so it is exact at every requested precision and only needs
/// padding to the requested scale (`955.00000000` at the default precision 8).
///
/// Returns `None` if the half unit does not fit in a `Decimal`, so the caller
/// falls back to the units-precision calculation.
fn positive_exponent_boundary(
    value: Decimal,
    exponent: u32,
    precision: u32,
    high: bool,
) -> Option<Decimal> {
    let half_unit = 10_i64
        .checked_pow(exponent.checked_sub(1)?)?
        .checked_mul(5)?;
    let half_unit = Decimal::from(half_unit);
    let mut bound = if high {
        value.checked_add(half_unit)?
    } else {
        value.checked_sub(half_unit)?
    };
    bound.rescale(precision);
    Some(bound)
}

/// Calculates the low boundary for a decimal value based on its precision
fn calculate_decimal_low_boundary(value: Decimal, precision: u32) -> Decimal {
    if precision == 0 {
        // For integer precision, return the truncated value for positive
        // or the next lower integer for negative
        let truncated = value.trunc();
        if value > Decimal::ZERO && value != truncated {
            // Positive non-integer: return the truncated value
            return truncated;
        } else if value > Decimal::ZERO {
            // Positive integer: return value - 1
            return truncated.checked_sub(Decimal::ONE).unwrap_or(truncated);
        } else if value < Decimal::ZERO && value != truncated {
            // Negative non-integer: return the next lower integer
            return truncated.checked_sub(Decimal::ONE).unwrap_or(truncated);
        } else {
            // Negative integer: return value - 1
            return truncated.checked_sub(Decimal::ONE).unwrap_or(truncated);
        }
    }

    // Convert to string to examine the actual digits
    let value_str = value.to_string();
    let is_negative = value < Decimal::ZERO;

    // Remove negative sign for processing
    let value_str = value_str.trim_start_matches('-');
    let (_integer_part, decimal_part) = if let Some(dot_pos) = value_str.find('.') {
        (&value_str[..dot_pos], &value_str[dot_pos + 1..])
    } else {
        (value_str, "")
    };

    // Determine how many decimal places we actually have
    let actual_decimals = decimal_part.len() as u32;

    if actual_decimals < precision {
        // We have fewer decimal places than the precision
        if is_negative {
            // For negative numbers, low boundary is further from zero
            // We need to add 5 at the next position (which moves away from zero)
            let mut result = value;
            result.rescale(precision);

            // Subtract 5 * 10^(-(actual_decimals + 1))
            if let Some(unit) = 10_i64.checked_pow(actual_decimals + 1) {
                let decimal_unit = Decimal::from(unit);
                let five_at_position = Decimal::from(5) / decimal_unit;
                // Subtract because we're negative, this moves away from zero.
                // At the bottom of the decimal range there is nothing lower
                // to move to, and the value itself is kept.
                result = result.checked_sub(five_at_position).unwrap_or(result);
            }
            result
        } else {
            // For positive numbers, subtract 5 at the next position
            let mut result = value;
            result.rescale(precision);

            // Subtract 5 * 10^(-(actual_decimals + 1))
            if let Some(unit) = 10_i64.checked_pow(actual_decimals + 1) {
                let decimal_unit = Decimal::from(unit);
                let five_at_position = Decimal::from(5) / decimal_unit;
                result = result.checked_sub(five_at_position).unwrap_or(result);
            }
            result
        }
    } else {
        // We have more or equal decimal places than the precision
        // First check if the value rounds to 0
        let rounded = value.round_dp(precision);
        if rounded == Decimal::ZERO {
            // Rounds to zero at this precision. The boundary is still reported at
            // the requested scale, and keeps the sign of the input: the low
            // boundary of a negative value lies below zero, so `-0.0034` at
            // precision 1 yields `-0.0` rather than `0.0`.
            let mut zero = Decimal::ZERO;
            if is_negative {
                zero.set_sign_negative(true);
            }
            zero.rescale(precision);
            return zero;
        }

        // For both positive and negative, use floor for low boundary
        // Floor always moves towards negative infinity
        if let Some(scale) = 10_i64.checked_pow(precision) {
            let scale_dec = Decimal::from(scale);
            (value * scale_dec).floor() / scale_dec
        } else {
            value.round_dp(precision)
        }
    }
}

/// Calculates the high boundary for a decimal value based on its precision
fn calculate_decimal_high_boundary(value: Decimal, precision: u32) -> Decimal {
    // Special case: check if value rounds to 0 at given precision.
    // The high boundary of such a value approaches zero from below (for a
    // negative input) or from above (for a positive one), so it is reported as
    // positive zero — but at the requested scale, not as a bare `0`.
    let rounded = value.round_dp(precision);
    if rounded == Decimal::ZERO {
        let mut zero = Decimal::ZERO;
        zero.rescale(precision);
        return zero;
    }

    if precision == 0 {
        // For integer precision
        if value >= Decimal::ZERO {
            // Positive: next integer
            return value
                .trunc()
                .checked_add(Decimal::ONE)
                .unwrap_or(value.trunc());
        } else {
            // Negative: truncate towards zero (ceiling)
            return value.trunc();
        }
    }

    // Get the string representation to check actual decimals
    let value_str = value.to_string();
    let is_negative = value < Decimal::ZERO;

    // Remove negative sign for processing
    let value_str_no_sign = value_str.trim_start_matches('-');
    let (_integer_part, decimal_part) = if let Some(dot_pos) = value_str_no_sign.find('.') {
        (
            &value_str_no_sign[..dot_pos],
            &value_str_no_sign[dot_pos + 1..],
        )
    } else {
        (value_str_no_sign, "")
    };

    let actual_decimals = decimal_part.len() as u32;

    if actual_decimals < precision {
        // Need to pad with 5 then 0s
        if is_negative {
            // For negative numbers: -1.587 with precision 8 should become -1.58650000
            // This moves the value towards zero (less negative)
            // We need to subtract 0.00050000 from the absolute value
            // Adding to negative makes it less negative (towards zero). A half
            // unit too small for the integer power (19 decimals or more) is
            // left out, as on the low side.
            let mut result = match 10_i64.checked_pow(actual_decimals + 1) {
                Some(unit) => value
                    .checked_add(Decimal::from(5) / Decimal::from(unit))
                    .unwrap_or(value),
                None => value,
            };
            // Pad out to the requested precision: the trailing zeros are the
            // precision information these functions exist to convey, so
            // -1.587 at precision 8 must be -1.58650000, not -1.5865.
            result.rescale(precision);
            result
        } else {
            // For positive numbers, pad normally
            let mut result = value_str.clone();
            if actual_decimals == 0 {
                result.push('.');
            }
            result.push('5');
            // Add zeros to reach the precision
            for _ in (actual_decimals + 1)..precision {
                result.push('0');
            }
            Decimal::from_str(&result).unwrap_or(value)
        }
    } else if actual_decimals > precision {
        // Need to round up at the precision
        // For positive: ceiling, for negative: floor (towards zero)
        if let Some(scale) = 10_i64.checked_pow(precision) {
            let scale_dec = Decimal::from(scale);
            if is_negative {
                // For negative, truncate towards zero
                (value * scale_dec).trunc() / scale_dec
            } else {
                // For positive, ceiling
                (value * scale_dec).ceil() / scale_dec
            }
        } else {
            value.round_dp(precision)
        }
    } else {
        // Exact match - return as is
        value
    }
}

/// Calculates the low or high boundary for a date value.
///
/// `precision_param` counts digits, as for a datetime; the default is the day (8).
/// The specification has the boundary functions return the type of their input, so a
/// year or a day is a Date. A Date can't hold a time, so 10 digits and up give a
/// DateTime. So does the month, which is what tests-fhir-r5.xml expects
/// (Low/HighBoundaryDateMonth).
fn calculate_date_boundary(
    date_str: &str,
    precision_param: Option<u32>,
    high: bool,
) -> Result<EvaluationResult, EvaluationError> {
    let precision = precision_param.unwrap_or(8);
    let result = datetime_boundary(date_str, Some(precision), high)?;
    Ok(match result {
        Some(date) if matches!(precision, 4 | 8) => {
            EvaluationResult::date(date.trim_start_matches('@').to_string())
        }
        Some(datetime) => EvaluationResult::datetime(datetime),
        None => EvaluationResult::Empty,
    })
}

/// Fills a partial date (`YYYY`, `YYYY-MM` or `YYYY-MM-DD`) out to the first or last
/// day it covers. Returns `None` if there is no such day.
fn complete_date(date: &str, high: bool) -> Option<String> {
    match (date.len(), high) {
        (4, false) => Some(format!("{date}-01-01")),
        (4, true) => Some(format!("{date}-12-31")),
        (7, false) => Some(format!("{date}-01")),
        (7, true) => {
            let last_day = last_day_of_month(date[..4].parse().ok()?, date[5..].parse().ok()?)?;
            Some(format!("{date}-{last_day:02}"))
        }
        _ => Some(date.to_string()),
    }
}

/// Gets the last day of a given month and year
fn last_day_of_month(year: i32, month: u32) -> Option<u32> {
    // Create the first day of the next month, then subtract one day
    let next_month = if month == 12 { 1 } else { month + 1 };
    let next_year = if month == 12 { year + 1 } else { year };

    if let Some(first_of_next) = NaiveDate::from_ymd_opt(next_year, next_month, 1) {
        let last_of_current = first_of_next.pred_opt()?;
        Some(last_of_current.day())
    } else {
        None
    }
}

/// Fills a partial time (`HH`, `HH:MM`, `HH:MM:SS` or `HH:MM:SS.f…`) out to
/// milliseconds with the lowest or highest digits it leaves open. Fraction digits
/// beyond milliseconds are kept.
///
/// Returns `None` if `time` is not written in one of those forms.
fn complete_time(time: &str, high: bool) -> Option<String> {
    let valid = matches!(time.len(), 2 | 5 | 8 | 10..)
        && time.bytes().enumerate().all(|(i, b)| match i {
            2 | 5 => b == b':',
            8 => b == b'.',
            _ => b.is_ascii_digit(),
        });
    if !valid {
        return None;
    }
    let fill = if high { "23:59:59.999" } else { "00:00:00.000" };
    Some(format!("{}{}", time, fill.get(time.len()..).unwrap_or("")))
}

/// Cuts a completed time down to `precision` digits: 2 for hours, 4 for minutes,
/// 6 for seconds, 7 to 9 for fractions of a second. A precision between two
/// components gives the coarser one, and one above 9 is treated as 9.
///
/// Returns `None` below 2, where not even the hour fits.
fn truncate_time(time: &str, precision: u32) -> Option<&str> {
    let end = match precision {
        0 | 1 => return None,
        2 | 3 => 2,
        4 | 5 => 5,
        6 => 8,
        7 => 10,
        8 => 11,
        _ => 12,
    };
    time.get(..end)
}

/// Calculates the low or high boundary for a datetime value.
///
/// `precision_param` counts digits: 4 for the year, 6 month, 8 day, 10 hour,
/// 12 minute, 14 second, 17 millisecond (the default). The value is filled out to
/// milliseconds first and then cut to that precision, so asking for less than the
/// input has truncates it. The timezone is only part of a result that has a time.
/// The hour is written as `HH:00`, since a FHIR dateTime can't stop at the hour.
///
/// A number of digits that ends inside a component (5, 7, 9, 11 or 13) is an error.
fn calculate_datetime_boundary(
    datetime_str: &str,
    precision_param: Option<u32>,
    high: bool,
) -> Result<EvaluationResult, EvaluationError> {
    Ok(datetime_boundary(datetime_str, precision_param, high)?
        .map(EvaluationResult::datetime)
        .unwrap_or(EvaluationResult::Empty))
}

fn datetime_boundary(
    datetime_str: &str,
    precision_param: Option<u32>,
    high: bool,
) -> Result<Option<String>, EvaluationError> {
    let datetime_str = datetime_str.strip_prefix('@').unwrap_or(datetime_str);
    let Some((date, time, timezone)) = complete_datetime(datetime_str, high) else {
        return Ok(None);
    };

    // The completed date is ASCII and 10 bytes long, and the time at least 12
    let time = match precision_param {
        None => time,
        Some(0..=3) => return Ok(None),
        Some(4) => return Ok(Some(format!("@{}", &date[..4]))),
        Some(6) => return Ok(Some(format!("@{}", &date[..7]))),
        Some(8) => return Ok(Some(format!("@{date}"))),
        Some(precision @ (5 | 7 | 9 | 11 | 13)) => {
            return Err(EvaluationError::InvalidArgument(format!(
                "{precision} is not a precision a date or dateTime can have: it counts digits \
                 (4 year, 6 month, 8 day, 10 hour, 12 minute, 14 second, 17 millisecond)"
            )));
        }
        Some(10) => format!("{}:00", &time[..2]),
        Some(precision) => match truncate_time(&time, precision - 8) {
            Some(time) => time.to_string(),
            None => return Ok(None),
        },
    };
    Ok(Some(format!("@{date}T{time}{timezone}")))
}

/// Fills a partial datetime out to its first or last millisecond, as date, time and
/// timezone. Returns `None` if the text is not a date or datetime.
fn complete_datetime(datetime_str: &str, high: bool) -> Option<(String, String, &str)> {
    let (date_part, time_part) = datetime_str.split_once('T').unwrap_or((datetime_str, ""));
    if !looks_like_date(date_part) {
        return None;
    }

    let (time_only, timezone) = extract_timezone(time_part);
    let (date, time) = match time_only.len() {
        // Date only: the whole days from the first to the last one it covers
        0 => {
            let time = if high { "23:59:59.999" } else { "00:00:00.000" };
            (complete_date(date_part, high)?, time.to_string())
        }
        // A bare hour is not a legal FHIR dateTime, so it is read as HH:00
        // (tests-fhir-r5.xml HighBoundaryDateTimeMillisecond1)
        2 => (
            date_part.to_string(),
            complete_time(&format!("{time_only}:00"), high)?,
        ),
        _ => (date_part.to_string(), complete_time(time_only, high)?),
    };

    // Without a timezone, the value may be in any of them: the earliest instant is
    // at +14:00 and the latest at -12:00
    let timezone = match (timezone, high) {
        ("", false) => "+14:00",
        ("", true) => "-12:00",
        (timezone, _) => timezone,
    };
    Some((date, time, timezone))
}

/// Splits a time string into the time and its timezone (`Z`, `+HH:MM`, `-HH:MM`,
/// or empty if there is none)
fn extract_timezone(time_str: &str) -> (&str, &str) {
    match time_str.find(['Z', '+', '-']) {
        Some(pos) => time_str.split_at(pos),
        None => (time_str, ""),
    }
}

/// Calculates the low or high boundary for a time value.
///
/// `precision_param` counts digits: 2 for the hour, 4 minute, 6 second,
/// 9 millisecond (the default). As for datetimes, the value is filled out to
/// milliseconds and then cut to that precision.
fn calculate_time_boundary(
    time_str: &str,
    precision_param: Option<u32>,
    high: bool,
) -> EvaluationResult {
    let time_str = time_str.strip_prefix('@').unwrap_or(time_str);
    let time_str = time_str.strip_prefix('T').unwrap_or(time_str);

    let Some(time) = complete_time(time_str, high) else {
        return EvaluationResult::Empty;
    };
    let time = match precision_param {
        None => Some(time.as_str()),
        Some(precision) => truncate_time(&time, precision),
    };
    match time {
        Some(time) => EvaluationResult::time(format!("@T{time}")),
        None => EvaluationResult::Empty,
    }
}

/// Checks if a string looks like a date (YYYY, YYYY-MM, YYYY-MM-DD)
fn looks_like_date(s: &str) -> bool {
    // Basic date pattern matching
    if s.len() == 4 {
        // YYYY
        s.chars().all(|c| c.is_ascii_digit())
    } else if s.len() == 7 {
        // YYYY-MM
        s.chars()
            .enumerate()
            .all(|(i, c)| if i == 4 { c == '-' } else { c.is_ascii_digit() })
    } else if s.len() == 10 {
        // YYYY-MM-DD
        s.chars().enumerate().all(|(i, c)| {
            if i == 4 || i == 7 {
                c == '-'
            } else {
                c.is_ascii_digit()
            }
        })
    } else {
        false
    }
}

/// Checks if a string looks like a datetime (contains 'T')
fn looks_like_datetime(s: &str) -> bool {
    s.contains('T')
}

/// Checks if a string looks like a time (HH, HH:MM, HH:MM:SS, HH:MM:SS.sss)
fn looks_like_time(s: &str) -> bool {
    // Basic time pattern matching
    if s.len() == 2 {
        // HH
        s.chars().all(|c| c.is_ascii_digit())
    } else if s.len() == 5 {
        // HH:MM
        s.chars()
            .enumerate()
            .all(|(i, c)| if i == 2 { c == ':' } else { c.is_ascii_digit() })
    } else if s.len() == 8 {
        // HH:MM:SS
        s.chars().enumerate().all(|(i, c)| {
            if i == 2 || i == 5 {
                c == ':'
            } else {
                c.is_ascii_digit()
            }
        })
    } else if s.len() > 8 && s.contains(':') && s.contains('.') {
        // HH:MM:SS.sss (rough check)
        true
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal::prelude::FromStr;

    #[test]
    fn test_low_boundary_decimal() {
        // Test decimal with precision 1
        let decimal_val = EvaluationResult::decimal(Decimal::from_str("1.0").unwrap());
        let result = low_boundary_function(&decimal_val, &[]).unwrap();
        assert_eq!(
            result,
            EvaluationResult::decimal(Decimal::from_str("0.95").unwrap())
        );
    }

    #[test]
    fn test_high_boundary_decimal() {
        // Test decimal with precision 1
        let decimal_val = EvaluationResult::decimal(Decimal::from_str("1.0").unwrap());
        let result = high_boundary_function(&decimal_val, &[]).unwrap();
        assert_eq!(
            result,
            EvaluationResult::decimal(Decimal::from_str("1.05").unwrap())
        );
    }

    #[test]
    fn test_low_boundary_date_month() {
        // Test date with month precision
        let date_val = EvaluationResult::date("1970-06".to_string());
        let result = low_boundary_function(&date_val, &[]).unwrap();
        assert_eq!(result, EvaluationResult::date("1970-06-01".to_string()));
    }

    #[test]
    fn test_high_boundary_date_month() {
        // Test date with month precision
        let date_val = EvaluationResult::date("1970-06".to_string());
        let result = high_boundary_function(&date_val, &[]).unwrap();
        assert_eq!(result, EvaluationResult::date("1970-06-30".to_string()));
    }

    #[test]
    fn test_low_boundary_time_minute() {
        // Test time with minute precision
        let time_val = EvaluationResult::time("12:34".to_string());
        let result = low_boundary_function(&time_val, &[]).unwrap();
        assert_eq!(result, EvaluationResult::time("@T12:34:00.000".to_string()));
    }

    #[test]
    fn test_high_boundary_time_minute() {
        // Test time with minute precision
        let time_val = EvaluationResult::time("12:34".to_string());
        let result = high_boundary_function(&time_val, &[]).unwrap();
        assert_eq!(result, EvaluationResult::time("@T12:34:59.999".to_string()));
    }

    /// Renders `value.lowBoundary(precision)` / `highBoundary(precision)`;
    /// `None` is an empty result.
    fn temporal(value: &EvaluationResult, precision: Option<i64>, high: bool) -> Option<String> {
        let args: Vec<EvaluationResult> = precision
            .map(EvaluationResult::integer)
            .into_iter()
            .collect();
        let result = if high {
            high_boundary_function(value, &args)
        } else {
            low_boundary_function(value, &args)
        };
        match result.unwrap() {
            EvaluationResult::Time(s, _, _) | EvaluationResult::DateTime(s, _, _) => Some(s),
            EvaluationResult::Empty => None,
            other => panic!("expected a time, a dateTime or empty, got {other:?}"),
        }
    }

    /// The result has exactly the requested precision, whether that is finer or
    /// coarser than the input (#3925). Upstream covers these in tests-fhir-r5.xml
    /// Low/HighBoundaryTimeHour, TimeMinute and TimeSecond.
    #[test]
    fn test_time_boundary_has_requested_precision() {
        for (value, precision, low, high) in [
            ("10:30", Some(2), Some("@T10"), Some("@T10")),
            ("10:30:15", Some(4), Some("@T10:30"), Some("@T10:30")),
            ("10", Some(4), Some("@T10:00"), Some("@T10:59")),
            ("10:30", Some(6), Some("@T10:30:00"), Some("@T10:30:59")),
            (
                "10:30",
                Some(9),
                Some("@T10:30:00.000"),
                Some("@T10:30:59.999"),
            ),
            (
                "10:30:15.1",
                Some(9),
                Some("@T10:30:15.100"),
                Some("@T10:30:15.199"),
            ),
            (
                "10:30:15.123456",
                None,
                Some("@T10:30:15.123456"),
                Some("@T10:30:15.123456"),
            ),
            ("10:30", Some(1), None, None),
        ] {
            let time = EvaluationResult::time(value.to_string());
            assert_eq!(temporal(&time, precision, false).as_deref(), low, "{value}");
            assert_eq!(temporal(&time, precision, true).as_deref(), high, "{value}");
        }
    }

    /// As above for dateTime (Low/HighBoundaryDateTimeSecond): the timezone follows
    /// the time, and is dropped with it.
    #[test]
    fn test_datetime_boundary_has_requested_precision() {
        for (value, precision, low, high) in [
            (
                "2014-01-01T08:05+08:00",
                14,
                Some("@2014-01-01T08:05:00+08:00"),
                Some("@2014-01-01T08:05:59+08:00"),
            ),
            (
                "2014-01-01T08:05:30.5Z",
                12,
                Some("@2014-01-01T08:05Z"),
                Some("@2014-01-01T08:05Z"),
            ),
            (
                "2014-01-01T08:05",
                10,
                Some("@2014-01-01T08:00+14:00"),
                Some("@2014-01-01T08:00-12:00"),
            ),
            // A negative offset right after the hour
            (
                "2014-01-01T08-05:00",
                14,
                Some("@2014-01-01T08:00:00-05:00"),
                Some("@2014-01-01T08:00:59-05:00"),
            ),
            (
                "2014-03-05T08:05Z",
                8,
                Some("@2014-03-05"),
                Some("@2014-03-05"),
            ),
            ("2014-03-05T08:05Z", 6, Some("@2014-03"), Some("@2014-03")),
            ("2014-03-05T08:05Z", 4, Some("@2014"), Some("@2014")),
            ("2014-03-05T08:05Z", 3, None, None),
            // No time part
            ("2014", 6, Some("@2014-01"), Some("@2014-12")),
            ("2014-02", 8, Some("@2014-02-01"), Some("@2014-02-28")),
            (
                "2014-02",
                14,
                Some("@2014-02-01T00:00:00+14:00"),
                Some("@2014-02-28T23:59:59-12:00"),
            ),
        ] {
            let datetime = EvaluationResult::datetime(value.to_string());
            let p = Some(precision);
            assert_eq!(temporal(&datetime, p, false).as_deref(), low, "{value}");
            assert_eq!(temporal(&datetime, p, true).as_deref(), high, "{value}");
        }
    }

    /// A date's precision counts digits too: `Low/HighBoundaryDate*` in
    /// tests-fhir-r5.xml. The year and the day stay a Date, as the specification says.
    #[test]
    fn test_date_boundary_has_requested_precision() {
        let date = |s: &str| EvaluationResult::date(s.to_string());
        let datetime = |s: &str| EvaluationResult::datetime(s.to_string());
        for (value, precision, low, high) in [
            ("2014-02", None, date("2014-02-01"), date("2014-02-28")),
            ("2014-03-15", Some(4), date("2014"), date("2014")),
            ("2016-02", Some(8), date("2016-02-01"), date("2016-02-29")),
            ("2014", Some(6), datetime("@2014-01"), datetime("@2014-12")),
            (
                "2014-03-15",
                Some(6),
                datetime("@2014-03"),
                datetime("@2014-03"),
            ),
            (
                "2016-02",
                Some(10),
                datetime("@2016-02-01T00:00+14:00"),
                datetime("@2016-02-29T23:00-12:00"),
            ),
            (
                "2014",
                Some(12),
                datetime("@2014-01-01T00:00+14:00"),
                datetime("@2014-12-31T23:59-12:00"),
            ),
            (
                "2014",
                Some(3),
                EvaluationResult::Empty,
                EvaluationResult::Empty,
            ),
        ] {
            let args: Vec<_> = precision
                .map(EvaluationResult::integer)
                .into_iter()
                .collect();
            let input = date(value);
            // `==` compares a Date and a DateTime by value, so look at the variant too
            for (got, want) in [
                (low_boundary_function(&input, &args).unwrap(), low),
                (high_boundary_function(&input, &args).unwrap(), high),
            ] {
                assert_eq!(
                    format!("{got:?}"),
                    format!("{want:?}"),
                    "{value} {precision:?}"
                );
            }
        }
    }

    /// A precision that ends inside a component is an error for a date and a dateTime
    /// (tests-fhir-r5.xml Low/HighBoundaryDateNotDigits5 and 7).
    #[test]
    fn test_boundary_precision_inside_a_component_is_an_error() {
        for value in [
            EvaluationResult::date("2014-03".to_string()),
            EvaluationResult::datetime("2014-03-15T10:30Z".to_string()),
        ] {
            for precision in [5, 7, 9, 11, 13] {
                let args = [EvaluationResult::integer(precision)];
                for result in [
                    low_boundary_function(&value, &args),
                    high_boundary_function(&value, &args),
                ] {
                    assert!(
                        matches!(result, Err(EvaluationError::InvalidArgument(_))),
                        "{value:?} {precision}: {result:?}"
                    );
                }
            }
        }
    }

    /// A string is tried as a dateTime when it has a `T` in it, so text that is not
    /// one must give empty rather than a slice of it (or a panic inside a character).
    #[test]
    fn test_boundary_of_text_is_empty() {
        for text in [
            "Test",
            "T\u{e9}",
            "2014-01-01T\u{e9}\u{e9}:",
            "1:2.\u{e9}\u{e9}\u{e9}",
        ] {
            let value = EvaluationResult::string(text.to_string());
            for precision in [None, Some(4), Some(10), Some(17)] {
                assert_eq!(temporal(&value, precision, false), None, "{text}");
                assert_eq!(temporal(&value, precision, true), None, "{text}");
            }
        }
    }

    #[test]
    fn test_boundary_empty() {
        let empty = EvaluationResult::Empty;
        assert_eq!(
            low_boundary_function(&empty, &[]).unwrap(),
            EvaluationResult::Empty
        );
        assert_eq!(
            high_boundary_function(&empty, &[]).unwrap(),
            EvaluationResult::Empty
        );
    }

    /// Regression test for #287: `1.587.lowBoundary(-1)` and `1.587.highBoundary(-1)`.
    ///
    /// A precision outside the representable range yields empty, not an error. The R5
    /// test cases (LowBoundaryDecimal3, LowBoundaryNegDecimal3, HighBoundaryDecimal3)
    /// declare no expected output, i.e. empty. These previously returned
    /// `Err(InvalidArgument)`. The conformance runner recorded all three as outright
    /// failures (`Result: false`, "Error (Processing) ... Invalid Argument"), yet its
    /// exit code ignored them and the job still concluded success -- verified against
    /// the fhirpath-test-results artifact of run 29625134263.
    #[test]
    fn test_boundary_negative_precision_is_empty_not_error() {
        let decimal_val = EvaluationResult::decimal(Decimal::from_str("1.587").unwrap());
        let neg_decimal = EvaluationResult::decimal(Decimal::from_str("-1.587").unwrap());
        let neg_precision = [EvaluationResult::integer(-1)];

        assert_eq!(
            low_boundary_function(&decimal_val, &neg_precision).unwrap(),
            EvaluationResult::Empty,
            "1.587.lowBoundary(-1) must be empty, not an error"
        );
        assert_eq!(
            low_boundary_function(&neg_decimal, &neg_precision).unwrap(),
            EvaluationResult::Empty,
            "(-1.587).lowBoundary(-1) must be empty, not an error"
        );
        assert_eq!(
            high_boundary_function(&decimal_val, &neg_precision).unwrap(),
            EvaluationResult::Empty,
            "1.587.highBoundary(-1) must be empty, not an error"
        );
    }

    /// The two out-of-range directions must agree: a precision above what `rust_decimal`
    /// can represent already returned empty, while a negative one returned an error.
    /// That inconsistency within one function is what #287 corrected.
    #[test]
    fn test_boundary_out_of_range_precision_is_consistent() {
        let decimal_val = EvaluationResult::decimal(Decimal::from_str("1.587").unwrap());

        for precision in [-1, 39] {
            assert_eq!(
                low_boundary_function(&decimal_val, &[EvaluationResult::integer(precision)])
                    .unwrap(),
                EvaluationResult::Empty,
                "lowBoundary({precision}) must be empty"
            );
            assert_eq!(
                high_boundary_function(&decimal_val, &[EvaluationResult::integer(precision)])
                    .unwrap(),
                EvaluationResult::Empty,
                "highBoundary({precision}) must be empty"
            );
        }
    }

    /// Renders a boundary result the way the scale-sensitive assertions below need it.
    ///
    /// `Decimal`'s `PartialEq` compares numerically, so `assert_eq!` against a parsed
    /// `Decimal` treats `-1.5865` and `-1.58650000` as equal and would let a scale
    /// regression through -- the same blind spot that hid these defects in the R5
    /// conformance runner. Comparing the rendered string is what makes the trailing
    /// zeros load-bearing.
    fn rendered(result: EvaluationResult) -> String {
        match result {
            EvaluationResult::Decimal(d, _, _) => d.to_string(),
            other => panic!("expected a decimal, got {other:?}"),
        }
    }

    fn low(value: &str, precision: i64) -> String {
        let val = EvaluationResult::decimal(Decimal::from_str(value).unwrap());
        rendered(low_boundary_function(&val, &[EvaluationResult::integer(precision)]).unwrap())
    }

    fn high(value: &str, precision: i64) -> String {
        let val = EvaluationResult::decimal(Decimal::from_str(value).unwrap());
        rendered(high_boundary_function(&val, &[EvaluationResult::integer(precision)]).unwrap())
    }

    /// `highBoundary` on a negative decimal returned the shortened `-1.5865` instead of
    /// padding out to the requested scale. The trailing zeros are the precision
    /// information these functions exist to convey, so dropping them loses the answer.
    #[test]
    fn test_high_boundary_negative_decimal_pads_to_precision() {
        assert_eq!(high("-1.587", 8), "-1.58650000");
        assert_eq!(high("-1.587", 6), "-1.586500");
        // Already at or beyond the requested scale: unchanged.
        assert_eq!(high("-1.587", 2), "-1.58");
    }

    /// A value that rounds to zero at the requested precision returned a bare `0`,
    /// dropping the scale, and gave the sign inconsistent treatment between the two
    /// functions. The low boundary of a negative value lies below zero (`-0.0`); the
    /// high boundary approaches zero from below and is reported as `0.0`.
    #[test]
    fn test_boundary_rounding_to_zero_keeps_scale_and_sign() {
        assert_eq!(low("0.0034", 1), "0.0");
        assert_eq!(low("-0.0034", 1), "-0.0");
        assert_eq!(high("0.0034", 1), "0.0");
        assert_eq!(high("-0.0034", 1), "0.0");
        // Scale follows the requested precision, not the input.
        assert_eq!(low("0.0034", 3), "0.003");
        assert_eq!(high("-0.00034", 2), "0.00");
    }

    /// The R5 conformance corpus, asserted on rendered scale rather than numeric value.
    #[test]
    fn test_boundary_r5_decimal_corpus_scale() {
        for (expr, want) in [
            ("1.587.lowBoundary(6)", "1.586500"),
            ("1.587.lowBoundary(2)", "1.58"),
            ("1.587.lowBoundary(0)", "1"),
            ("-1.587.lowBoundary(6)", "-1.587500"),
            ("-1.587.lowBoundary(0)", "-2"),
            ("1.lowBoundary(5)", "0.50000"),
            ("12.500.lowBoundary(4)", "12.4995"),
            ("120.lowBoundary(2)", "119.50"),
            ("-120.lowBoundary(2)", "-120.50"),
        ] {
            let (value, precision) = expr.split_once(".lowBoundary(").unwrap();
            let precision: i64 = precision.trim_end_matches(')').parse().unwrap();
            assert_eq!(low(value, precision), want, "{expr}");
        }

        for (expr, want) in [
            ("1.587.highBoundary(2)", "1.59"),
            ("1.587.highBoundary(6)", "1.587500"),
            ("1.587.highBoundary(8)", "1.58750000"),
            ("-1.587.highBoundary(2)", "-1.58"),
            ("-1.587.highBoundary(6)", "-1.586500"),
            ("1.highBoundary(0)", "2"),
            ("1.highBoundary(5)", "1.50000"),
            ("12.500.highBoundary(4)", "12.5005"),
            ("120.highBoundary(2)", "120.50"),
        ] {
            let (value, precision) = expr.split_once(".highBoundary(").unwrap();
            let precision: i64 = precision.trim_end_matches(')').parse().unwrap();
            assert_eq!(high(value, precision), want, "{expr}");
        }
    }

    #[test]
    fn test_last_day_of_month() {
        assert_eq!(last_day_of_month(2020, 2), Some(29)); // Leap year February
        assert_eq!(last_day_of_month(2021, 2), Some(28)); // Non-leap year February
        assert_eq!(last_day_of_month(2021, 4), Some(30)); // April
        assert_eq!(last_day_of_month(2021, 12), Some(31)); // December
    }

    /// A decimal written as `9.5e2` is precise to the tens, not the units (#2173).
    /// The precision travels as `PrimitiveElement::decimal_exponent`, because the
    /// parsed `Decimal` is just `950`.
    fn with_exponent(value: &str, exponent: u32) -> EvaluationResult {
        let element = helios_fhirpath_support::PrimitiveElement {
            decimal_exponent: Some(exponent),
            ..Default::default()
        };
        EvaluationResult::decimal(Decimal::from_str(value).unwrap()).with_primitive_element(element)
    }

    fn boundary_with_exponent(
        value: &str,
        exponent: u32,
        precision: Option<i64>,
        high: bool,
    ) -> String {
        let val = with_exponent(value, exponent);
        let args: Vec<EvaluationResult> = precision
            .map(EvaluationResult::integer)
            .into_iter()
            .collect();
        let result = if high {
            high_boundary_function(&val, &args)
        } else {
            low_boundary_function(&val, &args)
        };
        rendered(result.unwrap())
    }

    #[test]
    fn test_decimal_boundary_positive_exponent() {
        // tests-fhir-r5.xml LowBoundaryDecimalExponent1/3/4, HighBoundaryDecimalExponent1/2/4/5
        assert_eq!(boundary_with_exponent("950", 1, Some(0), false), "945");
        assert_eq!(boundary_with_exponent("-950", 1, Some(0), false), "-955");
        assert_eq!(boundary_with_exponent("150", 1, Some(1), false), "145.0");
        assert_eq!(boundary_with_exponent("950", 1, Some(0), true), "955");
        assert_eq!(boundary_with_exponent("950", 1, None, true), "955.00000000");
        assert_eq!(boundary_with_exponent("-950", 1, Some(0), true), "-945");
        assert_eq!(boundary_with_exponent("150", 1, Some(1), true), "155.0");
        // 1.5e3: precise to the hundreds
        assert_eq!(boundary_with_exponent("1500", 2, Some(0), false), "1450");
        assert_eq!(boundary_with_exponent("1500", 2, Some(0), true), "1550");
    }

    #[test]
    fn test_decimal_boundary_without_exponent_is_units_precision() {
        // A plain 950 is precise to the units, so the hint is what changes the result
        assert_eq!(low("950", 0), "949");
        assert_eq!(high("950", 0), "951");
    }
}
