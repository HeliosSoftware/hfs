//! `maxLength` and `minValue[x]` / `maxValue[x]` checks.
//!
//! A bound is compared only when the order of the two values is certain. Two
//! values the engine cannot order report nothing:
//!
//! - dates and times of different precision that agree as far as both go
//!   (`2020` against `2020-06-01`): FHIR leaves their order undefined;
//! - two `dateTime`s or `instant`s with different time zones, or one with a
//!   zone and one without;
//! - a `Quantity` with a `comparator`, or with a different unit from the
//!   bound;
//! - values of different kinds.

use super::errors::{self, ErrorKind};
use super::walk::WalkCtx;
use crate::schema::FhirSchema;
use serde_json::{Number, Value};
use std::cmp::Ordering;

pub(super) fn validate_bounds(ctx: &mut WalkCtx<'_>, schema: &FhirSchema, data: &Value) {
    if let Some(max_length) = schema.max_length
        && let Some(text) = data.as_str()
    {
        let length = text.chars().count();
        if length as u64 > max_length {
            ctx.error(
                ErrorKind::MaxLength,
                errors::msg_max_length(max_length, length),
            );
        }
    }
    if let Some(min) = &schema.min_value
        && compare(data, min) == Some(Ordering::Less)
    {
        ctx.error(ErrorKind::MinValue, errors::msg_min_value(min, data));
    }
    if let Some(max) = &schema.max_value
        && compare(data, max) == Some(Ordering::Greater)
    {
        ctx.error(ErrorKind::MaxValue, errors::msg_max_value(max, data));
    }
}

/// The order of `actual` against `bound`, when it is certain.
fn compare(actual: &Value, bound: &Value) -> Option<Ordering> {
    match (actual, bound) {
        (Value::Number(a), Value::Number(b)) => compare_numbers(a, b),
        // `integer64` is a JSON string; so are dates and times.
        (Value::String(a), Value::String(b)) => {
            compare_integer_text(a, b).or_else(|| compare_temporal(a, b))
        }
        (Value::Object(_), Value::Object(_)) => compare_quantities(actual, bound),
        _ => None,
    }
}

fn compare_numbers(a: &Number, b: &Number) -> Option<Ordering> {
    let exact = |n: &Number| n.as_i64().map(i128::from).or(n.as_u64().map(i128::from));
    if let (Some(a), Some(b)) = (exact(a), exact(b)) {
        return Some(a.cmp(&b));
    }
    a.as_f64()?.partial_cmp(&b.as_f64()?)
}

fn compare_integer_text(a: &str, b: &str) -> Option<Ordering> {
    let parse = |s: &str| {
        let digits = s.strip_prefix('-').unwrap_or(s);
        if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        s.parse::<i128>().ok()
    };
    Some(parse(a)?.cmp(&parse(b)?))
}

#[derive(PartialEq)]
enum Temporal {
    /// `date`, `dateTime` or `instant`: `YYYY[-MM[-DD[Thh:mm[:ss[.f]]]]]`.
    Date,
    /// `time`: `hh:mm[:ss[.f]]`.
    Time,
}

/// Every field of these forms has a fixed width, so two values of one form
/// order as text up to the shorter one.
const DATE_FORM: &[u8] = b"0000-00-00T00:00:00";
const DATE_CUTS: &[usize] = &[4, 7, 10, 16, 19];
const TIME_FORM: &[u8] = b"00:00:00";
const TIME_CUTS: &[usize] = &[5, 8];

fn compare_temporal(a: &str, b: &str) -> Option<Ordering> {
    let (a_local, a_zone) = split_zone(a);
    let (b_local, b_zone) = split_zone(b);
    let kind = temporal_kind(a_local)?;
    if temporal_kind(b_local)? != kind {
        return None;
    }
    let timed = a_local.contains('T') || b_local.contains('T');
    if timed && normalized_zone(a_zone) != normalized_zone(b_zone) {
        return None;
    }
    for (x, y) in a_local.bytes().zip(b_local.bytes()) {
        if x != y {
            return (x.is_ascii_digit() && y.is_ascii_digit()).then(|| x.cmp(&y));
        }
    }
    (a_local.len() == b_local.len()).then_some(Ordering::Equal)
}

/// Split a trailing `Z` or `±hh:mm` off a value with a time part.
fn split_zone(value: &str) -> (&str, Option<&str>) {
    if !value.contains('T') {
        return (value, None);
    }
    if let Some(local) = value.strip_suffix('Z') {
        return (local, Some("Z"));
    }
    if value.len() > 6 && value.is_char_boundary(value.len() - 6) {
        let (local, zone) = value.split_at(value.len() - 6);
        if zone.starts_with(['+', '-']) && zone.as_bytes()[3] == b':' {
            return (local, Some(zone));
        }
    }
    (value, None)
}

/// `Z`, `+00:00` and `-00:00` are one zone.
fn normalized_zone(zone: Option<&str>) -> Option<&str> {
    match zone {
        Some("Z" | "+00:00" | "-00:00") => Some("Z"),
        other => other,
    }
}

fn temporal_kind(local: &str) -> Option<Temporal> {
    if matches_form(local, DATE_FORM, DATE_CUTS) {
        Some(Temporal::Date)
    } else if matches_form(local, TIME_FORM, TIME_CUTS) {
        Some(Temporal::Time)
    } else {
        None
    }
}

/// Does `value` follow `form` (`0` a digit, anything else literal) up to one
/// of `cuts`, with optional fractional seconds after the full form?
fn matches_form(value: &str, form: &[u8], cuts: &[usize]) -> bool {
    let bytes = value.as_bytes();
    let (head, fraction) = match bytes.iter().position(|&c| c == b'.') {
        Some(dot) => (&bytes[..dot], Some(&bytes[dot + 1..])),
        None => (bytes, None),
    };
    if !cuts.contains(&head.len()) {
        return false;
    }
    if let Some(fraction) = fraction
        && (head.len() != form.len()
            || fraction.is_empty()
            || !fraction.iter().all(u8::is_ascii_digit))
    {
        return false;
    }
    head.iter().zip(form).all(|(&c, &f)| {
        if f == b'0' {
            c.is_ascii_digit()
        } else {
            c == f
        }
    })
}

/// Two Quantities order by `value` when they share a unit: the same `system`
/// and `code`, or, with no code on the bound, the same `unit`.
fn compare_quantities(actual: &Value, bound: &Value) -> Option<Ordering> {
    if actual.get("comparator").is_some() || bound.get("comparator").is_some() {
        return None;
    }
    let same_unit = if bound.get("code").is_some() {
        actual.get("system") == bound.get("system") && actual.get("code") == bound.get("code")
    } else {
        bound.get("unit").is_some() && actual.get("unit") == bound.get("unit")
    };
    if !same_unit {
        return None;
    }
    match (actual.get("value")?, bound.get("value")?) {
        (Value::Number(a), Value::Number(b)) => compare_numbers(a, b),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cmp(a: Value, b: Value) -> Option<Ordering> {
        compare(&a, &b)
    }

    #[test]
    fn numbers_compare_exactly_and_as_decimals() {
        assert_eq!(cmp(json!(0), json!(1)), Some(Ordering::Less));
        assert_eq!(cmp(json!(u64::MAX), json!(-1)), Some(Ordering::Greater));
        assert_eq!(cmp(json!(2.5), json!(2)), Some(Ordering::Greater));
        assert_eq!(cmp(json!(10), json!(10.0)), Some(Ordering::Equal));
    }

    #[test]
    fn integer64_text_compares_as_a_number() {
        assert_eq!(cmp(json!("99"), json!("123")), Some(Ordering::Less));
        assert_eq!(cmp(json!("-5"), json!("-12")), Some(Ordering::Greater));
    }

    #[test]
    fn dates_compare_where_their_order_is_certain() {
        assert_eq!(
            cmp(json!("2019-12-31"), json!("2020-01-01")),
            Some(Ordering::Less)
        );
        assert_eq!(
            cmp(json!("2019"), json!("2020-06-01")),
            Some(Ordering::Less)
        );
        assert_eq!(
            cmp(json!("2020-07"), json!("2020-06-30")),
            Some(Ordering::Greater)
        );
        assert_eq!(cmp(json!("2020-06"), json!("2020-06-01")), None);
        assert_eq!(
            cmp(json!("2020-06-01"), json!("2020-06-01")),
            Some(Ordering::Equal)
        );
    }

    #[test]
    fn date_times_need_the_same_zone() {
        assert_eq!(
            cmp(
                json!("2020-01-01T10:00:00Z"),
                json!("2020-01-01T09:00:00+00:00")
            ),
            Some(Ordering::Greater)
        );
        assert_eq!(
            cmp(
                json!("2020-01-01T10:00:00+05:30"),
                json!("2020-01-01T09:00:00Z")
            ),
            None
        );
        assert_eq!(
            cmp(json!("2020-01-01T10:00:00Z"), json!("2020-01-02")),
            None
        );
        assert_eq!(
            cmp(
                json!("2020-01-01T10:00:00.25Z"),
                json!("2020-01-01T10:00:00.5Z")
            ),
            Some(Ordering::Less)
        );
    }

    #[test]
    fn times_compare_with_times_only() {
        assert_eq!(
            cmp(json!("08:30:00"), json!("09:00:00")),
            Some(Ordering::Less)
        );
        assert_eq!(cmp(json!("08:30:00"), json!("2020-01-01")), None);
    }

    #[test]
    fn other_strings_and_mixed_kinds_are_not_ordered() {
        assert_eq!(cmp(json!("abc"), json!("abd")), None);
        assert_eq!(cmp(json!("5"), json!(6)), None);
    }

    #[test]
    fn quantities_compare_in_the_same_unit() {
        let mg =
            |v: f64| json!({ "value": v, "system": "http://unitsofmeasure.org", "code": "mg" });
        assert_eq!(cmp(mg(5.0), mg(10.0)), Some(Ordering::Less));
        let grams = json!({ "value": 1, "system": "http://unitsofmeasure.org", "code": "g" });
        assert_eq!(cmp(grams, mg(10.0)), None);
        let bounded = json!({ "value": 5, "comparator": "<", "system": "http://unitsofmeasure.org", "code": "mg" });
        assert_eq!(cmp(bounded, mg(10.0)), None);
    }
}
