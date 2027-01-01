//! `maxLength` and `minValue[x]` / `maxValue[x]` checks.
//!
//! A bound is compared only when the order of the two values is certain. Two
//! values the engine cannot order report nothing:
//!
//! - dates and times of different precision that agree as far as both go
//!   (`2020` against `2020-06-01`): FHIR leaves their order undefined;
//! - two `dateTime`s or `instant`s with different time zones, or one with a
//!   zone and one without (absolute Duration bounds excepted: a zoned
//!   `dateTime` / `instant` is compared to now±duration as instants);
//! - a `Quantity` with a `comparator`, or with a different unit from the
//!   bound;
//! - values of different kinds;
//! - a Duration bound whose unit is not a definite UCUM duration (`a`, `mo`,
//!   unknown), or a `dateTime` without a time zone.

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
        && compare(data, min, ctx.now_unix_ms, BoundEnd::Min) == Some(Ordering::Less)
    {
        ctx.error(ErrorKind::MinValue, errors::msg_min_value(min, data));
    }
    if let Some(max) = &schema.max_value
        && compare(data, max, ctx.now_unix_ms, BoundEnd::Max) == Some(Ordering::Greater)
    {
        ctx.error(ErrorKind::MaxValue, errors::msg_max_value(max, data));
    }
}

/// Whether a Duration bound is subtracted from now (min) or added (max).
enum BoundEnd {
    Min,
    Max,
}

/// The order of `actual` against `bound`, when it is certain.
fn compare(
    actual: &Value,
    bound: &Value,
    now_unix_ms: i64,
    duration_end: BoundEnd,
) -> Option<Ordering> {
    match (actual, bound) {
        (Value::Number(a), Value::Number(b)) => compare_numbers(a, b),
        // `integer64` is a JSON string; so are dates and times.
        (Value::String(a), Value::String(b)) => {
            compare_integer_text(a, b).or_else(|| compare_temporal(a, b))
        }
        (Value::Object(_), Value::Object(_)) => compare_quantities(actual, bound),
        (Value::String(actual), Value::Object(_)) => {
            compare_temporal_to_duration(actual, bound, now_unix_ms, duration_end)
        }
        _ => None,
    }
}

/// A Duration on a `date` / `dateTime` / `instant`: min = now − duration,
/// max = now + duration (R4 ElementDefinition comment).
fn compare_temporal_to_duration(
    actual: &str,
    bound: &Value,
    now_unix_ms: i64,
    duration_end: BoundEnd,
) -> Option<Ordering> {
    let millis = crate::duration::duration_to_millis(bound)?;
    let target = match duration_end {
        BoundEnd::Min => now_unix_ms.saturating_sub(millis),
        BoundEnd::Max => now_unix_ms.saturating_add(millis),
    };
    if let Some(actual_ms) = parse_zoned_datetime_millis(actual) {
        return Some(actual_ms.cmp(&target));
    }
    let (local, zone) = split_zone(actual);
    if zone.is_some() || local.contains('T') {
        // Timed value without a zone, or a form we cannot turn into an instant.
        return None;
    }
    let bound_date = format_utc_date(target, local.len())?;
    compare_temporal(actual, &bound_date)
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

/// A `dateTime` / `instant` with a zone, as milliseconds since the Unix epoch.
fn parse_zoned_datetime_millis(value: &str) -> Option<i64> {
    let (local, zone) = split_zone(value);
    let offset_ms = parse_zone_offset_ms(zone?)?;
    let (ymd, time) = local.split_once('T')?;
    let (year, month, day) = parse_ymd(ymd)?;
    let (hour, minute, second, frac_ms) = parse_hms(time)?;
    let days = days_from_civil(year, month, day);
    let local_ms = days
        .checked_mul(86_400_000)?
        .checked_add(i64::from(hour) * 3_600_000)?
        .checked_add(i64::from(minute) * 60_000)?
        .checked_add(i64::from(second) * 1_000)?
        .checked_add(i64::from(frac_ms))?;
    local_ms.checked_sub(offset_ms)
}

fn parse_zone_offset_ms(zone: &str) -> Option<i64> {
    if zone == "Z" {
        return Some(0);
    }
    if zone.len() != 6 {
        return None;
    }
    let sign = match zone.as_bytes()[0] {
        b'+' => 1i64,
        b'-' => -1,
        _ => return None,
    };
    let hours: i64 = zone[1..3].parse().ok()?;
    let minutes: i64 = zone[4..6].parse().ok()?;
    Some(sign * (hours * 3_600_000 + minutes * 60_000))
}

fn parse_ymd(value: &str) -> Option<(i32, u32, u32)> {
    if value.len() != 10 {
        return None;
    }
    let year: i32 = value.get(..4)?.parse().ok()?;
    let month: u32 = value.get(5..7)?.parse().ok()?;
    let day: u32 = value.get(8..10)?.parse().ok()?;
    (value.as_bytes().get(4) == Some(&b'-') && value.as_bytes().get(7) == Some(&b'-'))
        .then_some((year, month, day))
}

fn parse_hms(time: &str) -> Option<(u32, u32, u32, u32)> {
    let (hms, frac) = match time.split_once('.') {
        Some((hms, frac)) => (hms, Some(frac)),
        None => (time, None),
    };
    if hms.len() != 8 && !(hms.len() == 5 && frac.is_none()) {
        return None;
    }
    let hour: u32 = hms.get(..2)?.parse().ok()?;
    let minute: u32 = hms.get(3..5)?.parse().ok()?;
    if hms.as_bytes().get(2) != Some(&b':') {
        return None;
    }
    let (second, frac_ms) = if hms.len() == 8 {
        if hms.as_bytes().get(5) != Some(&b':') {
            return None;
        }
        let second: u32 = hms.get(6..8)?.parse().ok()?;
        (second, frac_to_millis(frac)?)
    } else {
        (0, 0)
    };
    (hour <= 23 && minute <= 59 && second <= 60).then_some((hour, minute, second, frac_ms))
}

fn frac_to_millis(frac: Option<&str>) -> Option<u32> {
    let Some(frac) = frac else {
        return Some(0);
    };
    if frac.is_empty() || !frac.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let mut ms = 0u32;
    for (i, c) in frac.bytes().take(3).enumerate() {
        ms += u32::from(c - b'0') * 10u32.pow(2 - i as u32);
    }
    Some(ms)
}

fn format_utc_date(unix_ms: i64, precision: usize) -> Option<String> {
    let days = unix_ms.div_euclid(86_400_000);
    let (year, month, day) = civil_from_days(days);
    match precision {
        4 => Some(format!("{year:04}")),
        7 => Some(format!("{year:04}-{month:02}")),
        10 => Some(format!("{year:04}-{month:02}-{day:02}")),
        _ => None,
    }
}

/// Days from the Unix epoch to the civil date. Howard Hinnant, public domain.
fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let mut y = i64::from(year);
    if month <= 2 {
        y -= 1;
    }
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u32;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + i64::from(doe) - 719_468
}

fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut y = i64::from(yoe) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    if m <= 2 {
        y += 1;
    }
    (y as i32, m, d)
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
        compare(&a, &b, 0, BoundEnd::Min)
    }

    /// 2020-01-15T00:00:00Z
    const NOW: i64 = 1_579_046_400_000;

    fn dur(code: &str, value: f64) -> Value {
        json!({
            "value": value,
            "system": "http://unitsofmeasure.org",
            "code": code
        })
    }

    fn cmp_at(actual: Value, bound: Value, end: BoundEnd) -> Option<Ordering> {
        compare(&actual, &bound, NOW, end)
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

    #[test]
    fn duration_on_a_date_uses_the_utc_date_of_now() {
        // now 2020-01-15, min = now − 1 day → 2020-01-14
        assert_eq!(
            cmp_at(json!("2020-01-14"), dur("d", 1.0), BoundEnd::Min),
            Some(Ordering::Equal)
        );
        assert_eq!(
            cmp_at(json!("2020-01-13"), dur("d", 1.0), BoundEnd::Min),
            Some(Ordering::Less)
        );
        assert_eq!(
            cmp_at(json!("2020-01-15"), dur("d", 1.0), BoundEnd::Min),
            Some(Ordering::Greater)
        );
        // max = now + 1 day → 2020-01-16
        assert_eq!(
            cmp_at(json!("2020-01-16"), dur("d", 1.0), BoundEnd::Max),
            Some(Ordering::Equal)
        );
        assert_eq!(
            cmp_at(json!("2020-01-17"), dur("d", 1.0), BoundEnd::Max),
            Some(Ordering::Greater)
        );
    }

    #[test]
    fn duration_on_a_zoned_datetime_compares_instants() {
        // now 2020-01-15T00:00:00Z, max = now + 2 h → 02:00Z
        assert_eq!(
            cmp_at(json!("2020-01-15T01:00:00Z"), dur("h", 2.0), BoundEnd::Max),
            Some(Ordering::Less)
        );
        assert_eq!(
            cmp_at(json!("2020-01-15T02:00:00Z"), dur("h", 2.0), BoundEnd::Max),
            Some(Ordering::Equal)
        );
        assert_eq!(
            cmp_at(json!("2020-01-15T03:00:00Z"), dur("h", 2.0), BoundEnd::Max),
            Some(Ordering::Greater)
        );
        // +05:30 at 07:30 is 02:00Z
        assert_eq!(
            cmp_at(
                json!("2020-01-15T07:30:00+05:30"),
                dur("h", 2.0),
                BoundEnd::Max
            ),
            Some(Ordering::Equal)
        );
        // unzoned: not compared
        assert_eq!(
            cmp_at(json!("2020-01-15T01:00:00"), dur("h", 2.0), BoundEnd::Max),
            None
        );
    }

    #[test]
    fn calendar_duration_units_are_not_compared() {
        assert_eq!(
            cmp_at(json!("1800-01-01"), dur("a", 1.0), BoundEnd::Min),
            None
        );
        assert_eq!(
            cmp_at(json!("1800-01-01"), dur("mo", 1.0), BoundEnd::Min),
            None
        );
    }

    #[test]
    fn civil_date_round_trips_unix_epoch() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
        assert_eq!(days_from_civil(2020, 1, 15), 18_276);
        assert_eq!(civil_from_days(18_276), (2020, 1, 15));
        assert_eq!(
            parse_zoned_datetime_millis("2020-01-15T00:00:00Z"),
            Some(NOW)
        );
        assert_eq!(
            parse_zoned_datetime_millis("2020-01-15T05:30:00+05:30"),
            Some(NOW)
        );
    }
}
