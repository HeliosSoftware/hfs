//! UCUM integration module for FHIRPath
//!
//! This module provides integration with the octofhir-ucum crate for handling
//! UCUM (Unified Code for Units of Measure) operations in FHIRPath expressions.

use octofhir_ucum::fhir::{FhirError, FhirQuantity, convert_quantity};
use octofhir_ucum::{analyse, is_comparable, unit_divide, unit_multiply, validate};
use rust_decimal::Decimal;
use std::str::FromStr;

/// Validates whether a string is a valid UCUM unit expression
pub fn validate_unit(unit: &str) -> bool {
    // First check if it's a calendar unit (which is always valid)
    if is_time_unit(unit) {
        return true;
    }
    // Otherwise validate as UCUM
    validate(unit).is_ok()
}

/// Canonicalizes a quantity to its UCUM canonical unit.
///
/// Returns `(canonical_value, canonical_unit)`, or `None` if the unit is
/// unknown or cannot be converted. Used by the search index to store a
/// unit-normalized quantity so that, e.g., `1 g` and `1000 mg` compare equal.
pub fn canonicalize_quantity(value: f64, unit: &str) -> Option<(f64, String)> {
    if unit.is_empty() {
        return None;
    }
    // `get_canonical_units` reduces the unit to its dimension-based base form and
    // gives the conversion factor/offset, so commensurable units (g, mg, kg)
    // share the same canonical `unit` string and comparable canonical values.
    let canonical = octofhir_ucum::get_canonical_units(unit).ok()?;
    if canonical.unit.is_empty() {
        return None;
    }
    let canonical_value = value * canonical.factor.to_f64() + canonical.offset.to_f64();
    Some((canonical_value, canonical.unit))
}

/// Converts a value from one UCUM unit to another
pub fn convert_units(value: Decimal, from_unit: &str, to_unit: &str) -> Result<Decimal, String> {
    // Normalize calendar units to UCUM format
    let ucum_from = calendar_to_ucum_unit(from_unit);
    let ucum_to = calendar_to_ucum_unit(to_unit);

    // Convert Decimal to f64 more safely
    let value_f64 = value
        .to_string()
        .parse::<f64>()
        .map_err(|e| format!("Failed to convert value to f64: {}", e))?;

    // Create a FhirQuantity with the source value and unit
    let source_quantity = FhirQuantity::with_ucum_code(value_f64, &ucum_from);

    // Convert to the target unit
    match convert_quantity(&source_quantity, &ucum_to) {
        Ok(converted) => {
            // Round to avoid floating point precision issues
            // Use 10 decimal places which should be sufficient for UCUM conversions
            let rounded_value = (converted.value * 1e10).round() / 1e10;

            // Convert to Decimal
            Decimal::try_from(rounded_value)
                .or_else(|_| Decimal::from_str(&format!("{:.10}", rounded_value)))
                .map_err(|e| format!("Failed to convert result to Decimal: {}", e))
        }
        Err(FhirError::UcumError(e)) => Err(format!("UCUM conversion error: {}", e)),
        Err(e) => Err(format!("Conversion error: {}", e)),
    }
}

/// Checks if two UCUM units are comparable (have the same dimension)
pub fn units_are_comparable(unit1: &str, unit2: &str) -> bool {
    // Normalize calendar units to UCUM format before comparison
    let ucum_unit1 = calendar_to_ucum_unit(unit1);
    let ucum_unit2 = calendar_to_ucum_unit(unit2);
    is_comparable(&ucum_unit1, &ucum_unit2).unwrap_or(false)
}

/// Whether one unit is a calendar year/month keyword and the other is a
/// UCUM time unit. The FHIRPath spec makes such pairs not comparable for
/// equality (`1 year = 1 'a'` is empty), though they are equivalent
/// (`1 year ~ 1 'a'` is true). Calendar durations of a week or less are
/// comparable to their UCUM counterparts and are not matched here.
pub fn is_calendar_vs_ucum_year_or_month(unit1: &str, unit2: &str) -> bool {
    fn is_calendar_keyword(unit: &str) -> bool {
        calendar_to_ucum_unit(unit) != unit
    }
    let mixed = |cal: &str, other: &str| {
        is_calendar_year_or_month(cal)
            && !is_calendar_keyword(other)
            && units_are_comparable(cal, other)
    };
    mixed(unit1, unit2) || mixed(unit2, unit1)
}

/// Whether `unit` is the calendar keyword `year` or `month` (singular or plural).
pub(crate) fn is_calendar_year_or_month(unit: &str) -> bool {
    matches!(
        unit.to_lowercase().as_str(),
        "year" | "years" | "month" | "months"
    )
}

/// Whether two time units cannot be ordered (`<`, `<=`, `>`, `>=`) because
/// one is a calendar year/month keyword and the other is a different unit.
/// Calendar years and months have no fixed length, so `1 year < 2 months`,
/// `1 year <= 2 days` and `1 year > 1 'a'` are all empty. The singular and
/// plural keyword are the same unit (`1 year < 2 years` is true), and
/// calendar durations of a week or less still order against other units.
pub fn is_calendar_year_or_month_unorderable(unit1: &str, unit2: &str) -> bool {
    match (
        is_calendar_year_or_month(unit1),
        is_calendar_year_or_month(unit2),
    ) {
        (true, true) => calendar_to_ucum_unit(unit1) != calendar_to_ucum_unit(unit2),
        (true, false) | (false, true) => true,
        (false, false) => false,
    }
}

/// Whether `unit` is a calendar duration keyword (`year`, `days`, ...), as
/// opposed to a UCUM unit.
fn is_calendar_keyword(unit: &str) -> bool {
    calendar_to_ucum_unit(unit) != unit
}

/// The unit as UCUM sees it for `+` and `-`: a calendar keyword as its UCUM
/// unit, and a unit that is only an annotation (`{tablets}`) as `1`, which is
/// what UCUM defines an annotation to be.
fn additive_ucum_unit(unit: &str) -> String {
    let is_annotation = unit.len() > 2
        && unit.starts_with('{')
        && unit.ends_with('}')
        && !unit[1..unit.len() - 1].contains(['{', '}']);
    if is_annotation {
        "1".to_string()
    } else {
        calendar_to_ucum_unit(unit)
    }
}

/// Brings the two operands of a Quantity `+` or `-` to one unit.
///
/// Returns the left value, the right value and the unit they are both in, or
/// `None` when the two cannot be added (the result of the operator is empty):
///
/// - The same unit, or the singular and plural of one calendar keyword: the
///   values as they are, in the left unit.
/// - A calendar keyword and the UCUM unit it stands for (`4 days + 1 'd'`):
///   the values as they are, in the UCUM unit.
/// - A unit of `'1'` (which is also what a plain number converts to) against
///   a unit that has a dimension: the number counts in the other side's unit,
///   so `1 'mg' + 1` is `2 'mg'` and `1 day + 1` is `2 days`.
/// - A calendar `year` or `month` against anything but a calendar year or
///   month: `None`. They have no fixed length, so `1 year + 1 day` and
///   `1 year + 1 'a'` are empty; `1 year + 6 months` is `18 months`.
/// - Units of the same dimension: both in the more granular unit, so
///   `3 'm' + 3 'cm'` is `303 'cm'` and `5 '%' + 1` is `105 '%'`. Of two units
///   of the same size the one that is not `'1'` is kept
///   (`1 + 2 '{tablets}'` is `3 '{tablets}'`), otherwise the left one.
/// - Different dimensions, or a unit that is not valid: `None`.
///
/// A calendar keyword as the unit of the result is the plural, whichever way
/// the operands were written: `1 year + 1 year` is `2 years`.
pub fn additive_operands(
    val_l: Decimal,
    unit_l: &str,
    val_r: Decimal,
    unit_r: &str,
) -> Option<(Decimal, Decimal, String)> {
    let (val_l, val_r, unit) = additive_operands_in_one_unit(val_l, unit_l, val_r, unit_r)?;
    let unit = if is_calendar_keyword(&unit) && !unit.ends_with('s') {
        format!("{unit}s")
    } else {
        unit
    };
    Some((val_l, val_r, unit))
}

fn additive_operands_in_one_unit(
    val_l: Decimal,
    unit_l: &str,
    val_r: Decimal,
    unit_r: &str,
) -> Option<(Decimal, Decimal, String)> {
    let ucum_l = additive_ucum_unit(unit_l);
    let ucum_r = additive_ucum_unit(unit_r);

    if unit_l == unit_r
        || (is_calendar_keyword(unit_l) && is_calendar_keyword(unit_r) && ucum_l == ucum_r)
    {
        return Some((val_l, val_r, unit_l.to_string()));
    }

    // A unit that is valid and is not a pure number.
    let has_dimension = |ucum: &str| {
        ucum != "1" && validate(ucum).is_ok() && !is_comparable(ucum, "1").unwrap_or(false)
    };
    if unit_l == "1" && has_dimension(&ucum_r) {
        return Some((val_l, val_r, unit_r.to_string()));
    }
    if unit_r == "1" && has_dimension(&ucum_l) {
        return Some((val_l, val_r, unit_l.to_string()));
    }

    if is_calendar_year_or_month(unit_l) != is_calendar_year_or_month(unit_r) {
        return None;
    }
    // Two spellings of one UCUM unit (`day` and `'d'`, `{tablets}` and `1`).
    if ucum_l == ucum_r && (ucum_l == "1" || validate(&ucum_l).is_ok()) {
        let unit = if unit_l == "1" || (is_calendar_keyword(unit_l) && !is_calendar_keyword(unit_r))
        {
            unit_r
        } else {
            unit_l
        };
        return Some((val_l, val_r, unit.to_string()));
    }
    if !is_comparable(&ucum_l, &ucum_r).unwrap_or(false) {
        return None;
    }

    // The more granular unit is the one more of which make up the other.
    let one_l_in_r = convert_units(Decimal::ONE, &ucum_l, &ucum_r).ok()?;
    let one_r_in_l = convert_units(Decimal::ONE, &ucum_r, &ucum_l).ok()?;
    let right_is_finer = if one_l_in_r == one_r_in_l {
        unit_l == "1"
    } else {
        one_l_in_r > one_r_in_l
    };
    if right_is_finer {
        let converted = convert_units(val_l, &ucum_l, &ucum_r).ok()?;
        Some((converted, val_r, unit_r.to_string()))
    } else {
        let converted = convert_units(val_r, &ucum_r, &ucum_l).ok()?;
        Some((val_l, converted, unit_l.to_string()))
    }
}

/// Checks if two quantities are equivalent (same value when converted to common units)
pub fn quantities_are_equivalent(
    value1: Decimal,
    unit1: &str,
    value2: Decimal,
    unit2: &str,
) -> Result<bool, String> {
    // Normalize calendar units to UCUM format
    let ucum_unit1 = calendar_to_ucum_unit(unit1);
    let ucum_unit2 = calendar_to_ucum_unit(unit2);

    // Convert Decimals to f64
    let value1_f64 = value1
        .to_string()
        .parse::<f64>()
        .map_err(|e| format!("Failed to convert value1 to f64: {}", e))?;
    let value2_f64 = value2
        .to_string()
        .parse::<f64>()
        .map_err(|e| format!("Failed to convert value2 to f64: {}", e))?;

    let _q1 = FhirQuantity::with_ucum_code(value1_f64, &ucum_unit1);
    let q2 = FhirQuantity::with_ucum_code(value2_f64, &ucum_unit2);

    // If units are the same, no conversion needed. Checked before UCUM
    // comparability: identical units must compare even when they are not UCUM
    // (e.g. unit text 'tablets'), as the spec requires same-unit support.
    if ucum_unit1 == ucum_unit2 {
        // For equivalence, use 1% relative tolerance
        let tolerance = value1_f64.abs() * 0.01;
        let diff = (value1_f64 - value2_f64).abs();
        return Ok(diff <= tolerance);
    }

    // Otherwise the units must be comparable to convert to a common unit
    if !is_comparable(&ucum_unit1, &ucum_unit2).unwrap_or(false) {
        return Ok(false);
    }

    // Convert q2 to q1's unit for comparison
    match convert_quantity(&q2, &ucum_unit1) {
        Ok(converted) => {
            // For equivalence, use 1% relative tolerance based on the larger value
            // This ensures symmetry in the comparison
            let max_value = value1_f64.abs().max(converted.value.abs());
            let tolerance = max_value * 0.01;
            let diff = (value1_f64 - converted.value).abs();
            Ok(diff <= tolerance)
        }
        Err(_) => Ok(false),
    }
}

/// Multiplies two UCUM units and returns the resulting unit expression
pub fn multiply_units(unit1: &str, unit2: &str) -> Result<String, String> {
    // Normalize calendar units to UCUM format
    let ucum_unit1 = calendar_to_ucum_unit(unit1);
    let ucum_unit2 = calendar_to_ucum_unit(unit2);

    match unit_multiply(&ucum_unit1, &ucum_unit2) {
        Ok(result) => Ok(result.expression),
        Err(e) => Err(format!("Unit multiplication error: {}", e)),
    }
}

/// Divides two UCUM units and returns the resulting unit expression
pub fn divide_units(numerator: &str, denominator: &str) -> Result<String, String> {
    // Normalize calendar units to UCUM format
    let ucum_numerator = calendar_to_ucum_unit(numerator);
    let ucum_denominator = calendar_to_ucum_unit(denominator);

    match unit_divide(&ucum_numerator, &ucum_denominator) {
        Ok(result) => Ok(result.expression),
        Err(e) => Err(format!("Unit division error: {}", e)),
    }
}

/// Gets the canonical form of a UCUM unit
#[allow(dead_code)]
pub fn get_canonical_unit(unit: &str) -> Result<String, String> {
    match analyse(unit) {
        Ok(analysis) => Ok(analysis.expression),
        Err(e) => Err(format!("Unit analysis error: {}", e)),
    }
}

/// Normalizes a unit string for display and comparison
/// This handles special cases like calendar units that may have different representations
#[allow(dead_code)]
pub fn normalize_unit_string(unit: &str) -> String {
    // Remove unnecessary braces that may be added during processing
    let cleaned = unit.trim_start_matches('{').trim_end_matches('}');

    // Map common calendar units to their canonical UCUM forms if needed
    match cleaned {
        "days" => "d".to_string(),
        "day" => "d".to_string(),
        "weeks" => "wk".to_string(),
        "week" => "wk".to_string(),
        "months" => "mo".to_string(),
        "month" => "mo".to_string(),
        "years" => "a".to_string(),
        "year" => "a".to_string(),
        "hours" => "h".to_string(),
        "hour" => "h".to_string(),
        "minutes" => "min".to_string(),
        "minute" => "min".to_string(),
        "seconds" => "s".to_string(),
        "second" => "s".to_string(),
        "milliseconds" => "ms".to_string(),
        "millisecond" => "ms".to_string(),
        _ => cleaned.to_string(),
    }
}

/// Maps calendar duration units to their UCUM equivalents
pub fn calendar_to_ucum_unit(unit: &str) -> String {
    match unit.to_lowercase().as_str() {
        "year" | "years" => "a".to_string(),
        "month" | "months" => "mo".to_string(),
        "week" | "weeks" => "wk".to_string(),
        "day" | "days" => "d".to_string(),
        "hour" | "hours" => "h".to_string(),
        "minute" | "minutes" => "min".to_string(),
        "second" | "seconds" => "s".to_string(),
        "millisecond" | "milliseconds" => "ms".to_string(),
        _ => unit.to_string(),
    }
}

/// Maps UCUM time units to calendar duration units for display
#[allow(dead_code)]
pub fn ucum_to_calendar_unit(unit: &str) -> String {
    match unit {
        "a" => "year".to_string(),
        "mo" => "month".to_string(),
        "wk" => "week".to_string(),
        "d" => "day".to_string(),
        "h" => "hour".to_string(),
        "min" => "minute".to_string(),
        "s" => "second".to_string(),
        "ms" => "millisecond".to_string(),
        _ => unit.to_string(),
    }
}

/// Checks if a unit is a time duration unit
pub fn is_time_unit(unit: &str) -> bool {
    matches!(
        unit,
        "a" | "mo"
            | "wk"
            | "d"
            | "h"
            | "min"
            | "s"
            | "ms"
            | "year"
            | "years"
            | "month"
            | "months"
            | "week"
            | "weeks"
            | "day"
            | "days"
            | "hour"
            | "hours"
            | "minute"
            | "minutes"
            | "second"
            | "seconds"
            | "millisecond"
            | "milliseconds"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_unit() {
        assert!(validate_unit("mg"));
        assert!(validate_unit("g"));
        assert!(validate_unit("kg"));
        assert!(validate_unit("m/s"));
        assert!(validate_unit("cm2"));
        assert!(!validate_unit("invalid_unit"));
    }

    #[test]
    fn test_units_are_comparable() {
        assert!(units_are_comparable("g", "mg"));
        assert!(units_are_comparable("m", "cm"));
        assert!(units_are_comparable("d", "wk"));
        assert!(!units_are_comparable("g", "m"));
        assert!(!units_are_comparable("s", "kg"));
    }

    /// Asserts `canonicalize_quantity(1, unit)` gives `factor` (relative
    /// tolerance 1e-12) in `canonical_unit`.
    fn assert_canonical(unit: &str, factor: f64, canonical_unit: &str) {
        let (value, cu) =
            canonicalize_quantity(1.0, unit).unwrap_or_else(|| panic!("{unit} must canonicalize"));
        assert_eq!(cu, canonical_unit, "canonical unit of {unit}");
        assert!(
            ((value - factor) / factor).abs() < 1e-12,
            "1 {unit} canonicalized to {value} {cu}, expected {factor} {canonical_unit}"
        );
    }

    /// octofhir-ucum 0.5.2 divided every `X/N` unit definition twice in its
    /// `build.rs`, so `mo` came out as 219,150 s instead of 2,629,800 s
    /// (a twelfth of a Julian year). Fixed upstream from 0.6.1.
    #[test]
    fn canonicalize_quantity_month_is_a_twelfth_of_a_year() {
        let (month, _) = canonicalize_quantity(1.0, "mo").unwrap();
        let (year, _) = canonicalize_quantity(1.0, "a").unwrap();
        assert_eq!(month, 2_629_800.0);
        assert_eq!(month * 12.0, year);
        assert_canonical("mo_j", 2_629_800.0, "s");
        assert_canonical("/mo", 1.0 / 2_629_800.0, "s-1");
    }

    /// Canonical factors that 0.5.2 got wrong, checked against the UCUM
    /// definitions. Mass canonicalizes to `g` (UCUM's base unit), so `g`,
    /// `mg` and `kg` still share one canonical unit and compare.
    #[test]
    fn canonicalize_quantity_matches_ucum_definitions() {
        assert_canonical("g", 1.0, "g");
        assert_canonical("mg", 1e-3, "g");
        assert_canonical("kg", 1e3, "g");
        assert_canonical("[oz_av]", 28.349_523_125, "g");
        assert_canonical("L", 1e-3, "m3");
        assert_canonical("mL", 1e-6, "m3");
        assert_canonical("dL", 1e-4, "m3");
        assert_canonical("mg/dL", 10.0, "g.m-3");
        assert_canonical("%", 0.01, "1");
        assert_canonical("10*3/uL", 1e12, "m-3");
        assert_canonical("mol", 6.022_140_76e23, "1");
        assert_canonical("mmol/L", 6.022_140_76e23, "m-3");
    }

    /// Commensurable units canonicalize to the same value, so a search for
    /// `1 L` matches a stored `1000 mL`, and `1 mo` matches `1/12 a`.
    #[test]
    fn canonicalize_quantity_equates_commensurable_units() {
        let canon = |v: f64, u: &str| canonicalize_quantity(v, u).unwrap();
        for (a, b) in [
            ((1.0, "L"), (1000.0, "mL")),
            ((1.0, "g"), (1000.0, "mg")),
            ((12.0, "mo"), (1.0, "a")),
            ((100.0, "%"), (1.0, "1")),
        ] {
            let (va, ua) = canon(a.0, a.1);
            let (vb, ub) = canon(b.0, b.1);
            assert_eq!(ua, ub, "{a:?} vs {b:?}");
            assert!(((va - vb) / va).abs() < 1e-12, "{a:?}={va} vs {b:?}={vb}");
        }
    }

    #[test]
    fn convert_units_month_to_days() {
        let days = convert_units(Decimal::ONE, "mo", "d").unwrap();
        assert_eq!(days, Decimal::from_str("30.4375").unwrap());
    }

    #[test]
    fn test_multiply_units() {
        // octofhir-ucum returns "m.m" for m*m, not "m2"
        assert_eq!(multiply_units("m", "m").unwrap(), "m.m");
        // Test other multiplication
        let result = multiply_units("kg", "m/s2").unwrap();
        assert!(result == "kg.m/s2" || result == "kg.m.s-2");
    }

    #[test]
    fn test_divide_units() {
        assert_eq!(divide_units("m", "s").unwrap(), "m/s");
        // octofhir-ucum returns "m/m" for m/m, not "1"
        assert_eq!(divide_units("m", "m").unwrap(), "m/m");
    }

    #[test]
    fn test_normalize_unit_string() {
        assert_eq!(normalize_unit_string("{week}"), "wk");
        assert_eq!(normalize_unit_string("days"), "d");
        assert_eq!(normalize_unit_string("mg"), "mg");
    }
}
