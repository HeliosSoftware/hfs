//! Duration-relative `minValue` / `maxValue` helpers.
//!
//! `ElementDefinition.minValue[x]` / `maxValue[x]` may be a Duration on a
//! `date` / `dateTime` / `instant`: the duration is positive, subtracted from
//! now for min and added for max. Only UCUM units with a definite length in
//! SI seconds convert (`ms`, `s`, `min`, `h`, `d`, `wk`). Calendar `a` and
//! `mo` do not.

use serde_json::Value;

const UCUM: &str = "http://unitsofmeasure.org";

/// Milliseconds in one definite UCUM duration unit.
fn unit_millis(code: &str) -> Option<i64> {
    Some(match code {
        "ms" => 1,
        "s" => 1_000,
        "min" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        "wk" => 604_800_000,
        _ => return None,
    })
}

/// A Quantity bound on a temporal that is, or looks like, a Duration.
/// Calendar units and a missing code are included so conversion can warn
/// that they are not checked.
pub(crate) fn looks_like_relative_duration(bound: &Value) -> bool {
    match bound.get("code").and_then(Value::as_str) {
        None => true,
        Some(code) => unit_millis(code).is_some() || matches!(code, "a" | "mo"),
    }
}

/// Length of a definite Duration Quantity in milliseconds.
pub(crate) fn duration_to_millis(bound: &Value) -> Option<i64> {
    if !bound.is_object() {
        return None;
    }
    if bound.get("comparator").is_some() {
        return None;
    }
    if let Some(system) = bound.get("system").and_then(Value::as_str)
        && system != UCUM
    {
        return None;
    }
    let factor = unit_millis(bound.get("code").and_then(Value::as_str)?)?;
    let value = bound.get("value")?.as_f64()?;
    if !value.is_finite() || value <= 0.0 {
        return None;
    }
    let millis = value * factor as f64;
    if !millis.is_finite() || millis > i64::MAX as f64 {
        return None;
    }
    Some(millis.round() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn definite_units_convert() {
        let q = |code, value: serde_json::Value| {
            json!({
                "value": value,
                "system": "http://unitsofmeasure.org",
                "code": code
            })
        };
        assert_eq!(duration_to_millis(&q("ms", json!(5))), Some(5));
        assert_eq!(duration_to_millis(&q("s", json!(2))), Some(2_000));
        assert_eq!(duration_to_millis(&q("min", json!(1))), Some(60_000));
        assert_eq!(duration_to_millis(&q("h", json!(1))), Some(3_600_000));
        assert_eq!(duration_to_millis(&q("d", json!(1))), Some(86_400_000));
        assert_eq!(duration_to_millis(&q("wk", json!(1))), Some(604_800_000));
        assert_eq!(duration_to_millis(&q("d", json!(1.5))), Some(129_600_000));
    }

    #[test]
    fn calendar_units_and_invalid_values_do_not_convert() {
        let q = |code, value: serde_json::Value| {
            json!({
                "value": value,
                "system": "http://unitsofmeasure.org",
                "code": code
            })
        };
        assert_eq!(duration_to_millis(&q("a", json!(1))), None);
        assert_eq!(duration_to_millis(&q("mo", json!(1))), None);
        assert_eq!(duration_to_millis(&q("d", json!(0))), None);
        assert_eq!(duration_to_millis(&q("d", json!(-1))), None);
        assert_eq!(
            duration_to_millis(&json!({
                "value": 1,
                "system": "http://unitsofmeasure.org",
                "code": "d",
                "comparator": ">"
            })),
            None
        );
        assert!(looks_like_relative_duration(&q("a", json!(1))));
        assert!(!looks_like_relative_duration(&json!({
            "value": 1,
            "system": "http://unitsofmeasure.org",
            "code": "mg"
        })));
    }
}
