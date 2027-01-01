//! Date/Time Arithmetic: adding a time-valued quantity to a Date, DateTime or
//! Time (FHIRPath §6.6.2, "Date/Time Arithmetic").
//!
//! The rules this module follows, each one tested by the `testDateTimeArithmetic`
//! group of fhir-test-cases:
//!
//! - The result has the precision of the value: `@2014 + 24 months` is `@2016`
//!   and `@T10:00 + 30 minutes` is `@T10:30`.
//! - A quantity more precise than the value is converted to the value's
//!   precision and the remainder dropped: `@2014 + 23 months` is `@2015`,
//!   `@2014-06 + 30 days` is `@2014-07`. For that conversion a year is 12 months
//!   or 365 days, a month is 30 days, and a week is 7 days.
//! - The decimal part of the quantity is ignored, except for seconds and
//!   milliseconds: `+ 1.9 hours` adds one hour, `+ 1.5 seconds` adds 1500 ms.
//!   Seconds and milliseconds are one precision, so a value at seconds shows
//!   the milliseconds the result has.
//! - Years and months are calendar units: the year and month move, and a day
//!   the month does not have becomes its last day.
//! - A Date takes years, months, weeks and days; a Time takes hours, minutes,
//!   seconds and milliseconds; a DateTime takes them all. Any other unit is an
//!   error, as are the UCUM definite durations `'a'` and `'mo'` with a Date or
//!   DateTime.
//! - A result outside the years 0001 to 9999 is empty.
//! - The time zone offset of a DateTime is kept.

use chrono::{Duration, Months, NaiveDate, NaiveDateTime, NaiveTime, Timelike};
use helios_fhirpath_support::{EvaluationError, EvaluationResult};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;

/// A precision, coarsest first. Seconds and milliseconds are one precision.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Precision {
    Year,
    Month,
    Day,
    Hour,
    Minute,
    Second,
}

/// A unit of time, coarsest first.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Unit {
    Year,
    Month,
    Week,
    Day,
    Hour,
    Minute,
    Second,
    Millisecond,
}

impl Unit {
    /// The unit a quantity's unit names, word or UCUM code.
    fn parse(unit: &str) -> Option<Unit> {
        Some(match crate::ucum::calendar_to_ucum_unit(unit).as_str() {
            "a" => Unit::Year,
            "mo" => Unit::Month,
            "wk" => Unit::Week,
            "d" => Unit::Day,
            "h" => Unit::Hour,
            "min" => Unit::Minute,
            "s" => Unit::Second,
            "ms" => Unit::Millisecond,
            _ => return None,
        })
    }

    /// The precision this unit is counted in.
    fn precision(self) -> Precision {
        match self {
            Unit::Year => Precision::Year,
            Unit::Month => Precision::Month,
            Unit::Week | Unit::Day => Precision::Day,
            Unit::Hour => Precision::Hour,
            Unit::Minute => Precision::Minute,
            Unit::Second | Unit::Millisecond => Precision::Second,
        }
    }

    /// The length of one of this unit in seconds, for a unit of days or less.
    fn seconds(self) -> Option<Decimal> {
        Some(Decimal::from(match self {
            Unit::Week => 7 * 86_400,
            Unit::Day => 86_400,
            Unit::Hour => 3_600,
            Unit::Minute => 60,
            Unit::Second => 1,
            Unit::Millisecond => return Some(Decimal::new(1, 3)),
            Unit::Year | Unit::Month => return None,
        }))
    }
}

/// The amount to move by, in one unit.
#[derive(Debug)]
enum Shift {
    Months(i64),
    /// Nanoseconds: weeks, days, hours, minutes, seconds and milliseconds.
    Nanos(i128),
}

/// `value unit`, as a shift at `precision`.
///
/// The decimal part counts only for seconds and milliseconds. A unit finer than
/// the precision is converted to it (a year is 12 months or 365 days, a month
/// 30 days) and the remainder, toward zero, dropped.
fn shift(value: Decimal, unit: Unit, precision: Precision) -> Result<Shift, EvaluationError> {
    let value = match unit {
        Unit::Second | Unit::Millisecond => value,
        _ => value.trunc(),
    };
    let overflow = || EvaluationError::ArithmeticOverflow;
    let whole = |d: Decimal| d.trunc().to_i64().ok_or_else(overflow);

    if unit.precision() <= precision {
        return Ok(match unit {
            Unit::Year => Shift::Months(whole(value)?.checked_mul(12).ok_or_else(overflow)?),
            Unit::Month => Shift::Months(whole(value)?),
            _ => {
                let seconds = value
                    .checked_mul(unit.seconds().ok_or_else(overflow)?)
                    .ok_or_else(overflow)?;
                let nanos = seconds
                    .checked_mul(Decimal::from(1_000_000_000))
                    .ok_or_else(overflow)?;
                Shift::Nanos(nanos.trunc().to_i128().ok_or_else(overflow)?)
            }
        });
    }

    // The unit is finer than the value: convert it to the value's precision.
    let days = |value: Decimal| -> Result<Decimal, EvaluationError> {
        match unit {
            Unit::Month => value.checked_mul(Decimal::from(30)).ok_or_else(overflow),
            _ => {
                let seconds = value
                    .checked_mul(unit.seconds().ok_or_else(overflow)?)
                    .ok_or_else(overflow)?;
                Ok(seconds / Decimal::from(86_400))
            }
        }
    };
    Ok(match precision {
        Precision::Year => Shift::Months(
            whole(match unit {
                Unit::Month => value / Decimal::from(12),
                _ => days(value)? / Decimal::from(365),
            })?
            .checked_mul(12)
            .ok_or_else(overflow)?,
        ),
        Precision::Month => Shift::Months(whole(days(value)? / Decimal::from(30))?),
        Precision::Day | Precision::Hour | Precision::Minute | Precision::Second => {
            let per = match precision {
                Precision::Day => 86_400,
                Precision::Hour => 3_600,
                Precision::Minute => 60,
                _ => 1,
            };
            let seconds = value
                .checked_mul(unit.seconds().ok_or_else(overflow)?)
                .ok_or_else(overflow)?;
            let units = whole(seconds / Decimal::from(per))?;
            Shift::Nanos(
                i128::from(units)
                    .checked_mul(i128::from(per) * 1_000_000_000)
                    .ok_or_else(overflow)?,
            )
        }
    })
}

/// `dt` moved by `shift`, or `None` when the result is outside chrono's range.
fn apply(dt: NaiveDateTime, shift: &Shift) -> Option<NaiveDateTime> {
    match *shift {
        Shift::Months(months) => {
            let count = Months::new(u32::try_from(months.unsigned_abs()).ok()?);
            if months < 0 {
                dt.checked_sub_months(count)
            } else {
                dt.checked_add_months(count)
            }
        }
        Shift::Nanos(nanos) => {
            let nanos = i64::try_from(nanos).ok()?;
            dt.checked_add_signed(Duration::nanoseconds(nanos))
        }
    }
}

/// A date as written: its components and precision.
struct DateParts {
    date: NaiveDate,
    precision: Precision,
}

fn parse_date(text: &str) -> Option<DateParts> {
    let mut parts = text.split('-');
    let year: i32 = parts.next()?.parse().ok()?;
    let month = parts.next().map(str::parse::<u32>).transpose().ok()?;
    let day = parts.next().map(str::parse::<u32>).transpose().ok()?;
    if parts.next().is_some() {
        return None;
    }
    let precision = match (month, day) {
        (None, _) => Precision::Year,
        (Some(_), None) => Precision::Month,
        (Some(_), Some(_)) => Precision::Day,
    };
    let date = NaiveDate::from_ymd_opt(year, month.unwrap_or(1), day.unwrap_or(1))?;
    Some(DateParts { date, precision })
}

fn format_date(date: NaiveDate, precision: Precision) -> String {
    match precision {
        Precision::Year => format!("{:04}", date.format("%Y")),
        Precision::Month => date.format("%Y-%m").to_string(),
        _ => date.format("%Y-%m-%d").to_string(),
    }
}

/// A time of day as written: the time, its precision, and whether it has a
/// fraction of a second.
struct TimeParts {
    time: NaiveTime,
    precision: Precision,
    fraction: bool,
}

fn parse_time(text: &str) -> Option<TimeParts> {
    let fields: Vec<&str> = text.split(':').collect();
    let (precision, normalized) = match fields.len() {
        1 => (Precision::Hour, format!("{text}:00:00")),
        2 => (Precision::Minute, format!("{text}:00")),
        3 => (Precision::Second, text.to_string()),
        _ => return None,
    };
    let time = NaiveTime::parse_from_str(&normalized, "%H:%M:%S%.f").ok()?;
    Some(TimeParts {
        time,
        precision,
        fraction: text.contains('.'),
    })
}

/// `time` written at `precision`. At seconds, the milliseconds are written when
/// the value had a fraction or the result has one.
fn format_time(time: NaiveTime, precision: Precision, fraction: bool) -> String {
    match precision {
        Precision::Hour => time.format("%H").to_string(),
        Precision::Minute => time.format("%H:%M").to_string(),
        _ => {
            let millis = time.nanosecond() / 1_000_000;
            if fraction || millis != 0 {
                format!("{}.{millis:03}", time.format("%H:%M:%S"))
            } else {
                time.format("%H:%M:%S").to_string()
            }
        }
    }
}

/// True when `year` is one a FHIRPath date can have.
fn in_range(dt: NaiveDateTime) -> bool {
    (1..=9999).contains(&chrono::Datelike::year(&dt))
}

fn unsupported(unit: &str, type_name: &str) -> EvaluationError {
    EvaluationError::TypeError(format!(
        "Cannot add a quantity in '{unit}' to a {type_name}"
    ))
}

/// The UCUM definite durations `'a'` and `'mo'` are not calendar years and
/// months; date/time arithmetic with them is an error.
fn refuse_definite_duration(unit: &str, type_name: &str) -> Result<(), EvaluationError> {
    if unit == "a" || unit == "mo" {
        return Err(EvaluationError::TypeError(format!(
            "Cannot add UCUM unit '{unit}' to a {type_name}. Use word units 'month' or 'year' instead"
        )));
    }
    Ok(())
}

/// `date + value unit`.
pub(crate) fn add_to_date(
    date: &str,
    value: Decimal,
    unit: &str,
) -> Result<EvaluationResult, EvaluationError> {
    let text = date.trim_start_matches('@');
    let parts = parse_date(text)
        .ok_or_else(|| EvaluationError::TypeError(format!("Invalid date format: {text}")))?;
    refuse_definite_duration(unit, "Date")?;
    let parsed = Unit::parse(unit).ok_or_else(|| unsupported(unit, "Date"))?;
    if parsed.precision() > Precision::Day {
        // A Date has no time of day to move.
        return Err(unsupported(unit, "Date"));
    }
    let shift = shift(value, parsed, parts.precision)?;
    let start = parts.date.and_hms_opt(0, 0, 0).expect("midnight exists");
    let Some(result) = apply(start, &shift) else {
        return Ok(EvaluationResult::Empty);
    };
    if !in_range(result) {
        return Ok(EvaluationResult::Empty);
    }
    Ok(EvaluationResult::date(format_date(
        result.date(),
        parts.precision,
    )))
}

/// `dateTime + value unit`. The time zone offset is kept.
pub(crate) fn add_to_datetime(
    datetime: &str,
    value: Decimal,
    unit: &str,
) -> Result<EvaluationResult, EvaluationError> {
    let text = datetime.trim_start_matches('@');
    let invalid = || EvaluationError::TypeError(format!("Invalid datetime format: {text}"));
    let (date_text, time_text) = text.split_once('T').unwrap_or((text, ""));
    // The offset belongs to the time part.
    let (time_text, zone) = if let Some(local) = time_text.strip_suffix('Z') {
        (local, "Z")
    } else if let Some(at) = time_text.rfind(['+', '-']) {
        (&time_text[..at], &time_text[at..])
    } else {
        (time_text, "")
    };
    let date = parse_date(date_text).ok_or_else(invalid)?;
    let time = if time_text.is_empty() {
        None
    } else {
        Some(parse_time(time_text).ok_or_else(invalid)?)
    };
    if time.is_some() && date.precision != Precision::Day {
        return Err(invalid());
    }
    refuse_definite_duration(unit, "DateTime")?;
    let parsed = Unit::parse(unit).ok_or_else(|| unsupported(unit, "DateTime"))?;
    let precision = time.as_ref().map_or(date.precision, |t| t.precision);
    let shift = shift(value, parsed, precision)?;
    let start = date
        .date
        .and_time(time.as_ref().map_or(NaiveTime::MIN, |t| t.time));
    let Some(result) = apply(start, &shift) else {
        return Ok(EvaluationResult::Empty);
    };
    if !in_range(result) {
        return Ok(EvaluationResult::Empty);
    }
    let written = match &time {
        None => format!("{}T", format_date(result.date(), date.precision)),
        Some(t) => format!(
            "{}T{}{zone}",
            result.date().format("%Y-%m-%d"),
            format_time(result.time(), t.precision, t.fraction)
        ),
    };
    Ok(EvaluationResult::datetime(written))
}

/// `time + value unit`. A Time wraps around the day.
pub(crate) fn add_to_time(
    time: &str,
    value: Decimal,
    unit: &str,
) -> Result<EvaluationResult, EvaluationError> {
    let text = time.trim_start_matches('@').trim_start_matches('T');
    let parts = parse_time(text)
        .ok_or_else(|| EvaluationError::TypeError(format!("Invalid time format: {text}")))?;
    let parsed = Unit::parse(unit)
        .filter(|u| u.precision() >= Precision::Hour)
        .ok_or_else(|| {
            EvaluationError::TypeError(format!(
                "Cannot add {unit} to Time. Only hour, minute, second, and millisecond units are supported"
            ))
        })?;
    let Shift::Nanos(nanos) = shift(value, parsed, parts.precision)? else {
        unreachable!("a unit of hours or less shifts by a duration");
    };
    const DAY: i128 = 86_400_000_000_000;
    let start = i128::from(parts.time.num_seconds_from_midnight()) * 1_000_000_000
        + i128::from(parts.time.nanosecond());
    let end = (start + nanos.rem_euclid(DAY)).rem_euclid(DAY);
    let seconds = u32::try_from(end / 1_000_000_000).expect("within a day");
    let nanos = u32::try_from(end % 1_000_000_000).expect("below a second");
    let result =
        NaiveTime::from_num_seconds_from_midnight_opt(seconds, nanos).expect("within a day");
    Ok(EvaluationResult::time(format_time(
        result,
        parts.precision,
        parts.fraction,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(result: EvaluationResult) -> String {
        match result {
            EvaluationResult::Date(s, ..)
            | EvaluationResult::DateTime(s, ..)
            | EvaluationResult::Time(s, ..) => s,
            EvaluationResult::Empty => "empty".to_string(),
            other => panic!("unexpected {other:?}"),
        }
    }

    fn date(d: &str, n: i64, unit: &str) -> String {
        text(add_to_date(d, Decimal::from(n), unit).unwrap())
    }

    #[test]
    fn a_date_keeps_its_precision() {
        assert_eq!(date("2014", 24, "months"), "2016");
        assert_eq!(date("2014", 23, "months"), "2015");
        assert_eq!(date("2014", -23, "months"), "2013");
        assert_eq!(date("2016", 365, "days"), "2017");
        assert_eq!(date("2014", 364, "days"), "2014");
        assert_eq!(date("2026-02", 5, "weeks"), "2026-03");
        assert_eq!(date("2026-02", 4, "weeks"), "2026-02");
        assert_eq!(date("2026-02", -1, "day"), "2026-02");
        assert_eq!(date("2026-01-31", 1, "month"), "2026-02-28");
        assert_eq!(date("1973-12-25", 7, "days"), "1974-01-01");
    }

    #[test]
    fn a_date_outside_the_years_one_to_9999_is_empty() {
        assert_eq!(date("9999-12-31", 1, "day"), "empty");
        assert_eq!(date("0001-01-01", -1, "day"), "empty");
    }

    #[test]
    fn a_date_refuses_units_below_a_day() {
        for unit in ["hours", "minute", "second", "ms", "'mo'", "mo", "a", "mg"] {
            assert!(
                add_to_date("2014-06-15", Decimal::ONE, unit).is_err(),
                "{unit}"
            );
        }
    }

    #[test]
    fn a_datetime_keeps_its_precision_and_offset() {
        let dt = |d: &str, v: Decimal, unit: &str| text(add_to_datetime(d, v, unit).unwrap());
        assert_eq!(
            dt("2014-06-15T10:30", Decimal::from(59), "seconds"),
            "2014-06-15T10:30"
        );
        assert_eq!(
            dt("2014-06-15T10:30", Decimal::from(60), "seconds"),
            "2014-06-15T10:31"
        );
        assert_eq!(
            dt("2014-06-15T10:30:00Z", Decimal::new(15, 1), "seconds"),
            "2014-06-15T10:30:01.500Z"
        );
        assert_eq!(
            dt("2014-06-15T10:30:00", Decimal::new(19, 1), "hours"),
            "2014-06-15T11:30:00"
        );
        assert_eq!(
            dt("2018-01-01T00:30:00-05:00", Decimal::from(-1), "hour"),
            "2017-12-31T23:30:00-05:00"
        );
        assert_eq!(
            dt("1973-12-25T00:00:00.000+10:00", Decimal::from(10), "ms"),
            "1973-12-25T00:00:00.010+10:00"
        );
    }

    #[test]
    fn a_time_keeps_its_precision_and_wraps() {
        let t = |s: &str, v: Decimal, unit: &str| text(add_to_time(s, v, unit).unwrap());
        assert_eq!(t("10:00", Decimal::from(30), "minutes"), "10:30");
        assert_eq!(t("10:30", Decimal::from(120), "seconds"), "10:32");
        assert_eq!(t("23:30:00", Decimal::ONE, "hour"), "00:30:00");
        assert_eq!(t("00:30:00", Decimal::from(-1), "hour"), "23:30:00");
        assert_eq!(
            t("10:30:00", Decimal::new(15, 1), "seconds"),
            "10:30:01.500"
        );
        assert!(add_to_time("10:30", Decimal::ONE, "day").is_err());
    }
}
