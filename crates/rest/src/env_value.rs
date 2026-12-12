//! Strict readers for `HFS_*` settings that are not command-line arguments.
//!
//! A variable that is set to something its type cannot hold is an error naming
//! the variable and its raw value, rather than a silent fall back to the
//! default or, for an on/off setting, to "on". An unset or blank variable keeps
//! its default. Surrounding whitespace is ignored.
//!
//! [`subscription_env_value_errors`] reports every such `HFS_SUBSCRIPTION*`
//! value at once, so a binary can refuse to start on them.

use std::str::FromStr;

/// Reads an on/off value: `true`/`false`, `1`/`0`, `yes`/`no`, `on`/`off` in
/// any case, surrounding whitespace ignored. `Ok(None)` when `raw` is blank;
/// anything else is an error naming `name` and the value.
pub fn parse_switch(name: &str, raw: &str) -> Result<Option<bool>, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" => Ok(None),
        "true" | "1" | "yes" | "on" => Ok(Some(true)),
        "false" | "0" | "no" | "off" => Ok(Some(false)),
        _ => Err(format!(
            "{name}={raw:?} is not an on/off value (true, false, 1, 0, yes, no, on or off)"
        )),
    }
}

/// The on/off setting `name` whose value is `raw` (`None`: unset), or
/// `default` when it is unset or blank.
pub fn switch(name: &str, raw: Option<&str>, default: bool) -> Result<bool, String> {
    match raw {
        Some(raw) => Ok(parse_switch(name, raw)?.unwrap_or(default)),
        None => Ok(default),
    }
}

/// The setting `name` parsed from `raw` (`None`: unset) with surrounding
/// whitespace ignored. `Ok(None)` when it is unset or blank; a value that does
/// not parse is an error naming `name`, the value and what was `expected`.
pub fn parsed<T: FromStr>(
    name: &str,
    raw: Option<&str>,
    expected: &str,
) -> Result<Option<T>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    trimmed
        .parse()
        .map(Some)
        .map_err(|_| format!("{name}={raw:?} is not {expected}"))
}

/// What [`parsed`] expects of a `u64` setting.
pub const EXPECTED_U64: &str = "a non-negative integer";
/// What [`parsed`] expects of a `u32` setting.
pub const EXPECTED_U32: &str = "an integer from 0 to 4294967295";
/// What [`parsed`] expects of a TCP port.
pub const EXPECTED_PORT: &str = "a port number from 0 to 65535";

/// The on/off `HFS_SUBSCRIPTION*` settings.
const SUBSCRIPTION_SWITCHES: &[&str] = &[
    "HFS_SUBSCRIPTIONS_ENABLED",
    "HFS_SUBSCRIPTION_ALLOW_PRIVATE_ENDPOINTS",
    "HFS_SUBSCRIPTION_MESSAGING_ENABLED",
    "HFS_SUBSCRIPTION_PERSIST_STATUS",
    "HFS_SUBSCRIPTION_REHYDRATE",
    "HFS_SUBSCRIPTION_REHYDRATE_HANDSHAKE",
    "HFS_SUBSCRIPTION_SMTP_ALLOW_FROM_OVERRIDE",
];

/// The `u32` `HFS_SUBSCRIPTION*` settings.
const SUBSCRIPTION_U32: &[&str] = &[
    "HFS_SUBSCRIPTION_HANDSHAKE_MAX_ATTEMPTS",
    "HFS_SUBSCRIPTION_REHYDRATE_BATCH_SIZE",
    "HFS_SUBSCRIPTION_REHYDRATE_HANDSHAKE_CONCURRENCY",
];

/// The `u64` `HFS_SUBSCRIPTION*` settings.
const SUBSCRIPTION_U64: &[&str] = &[
    "HFS_SUBSCRIPTION_HANDSHAKE_INITIAL_DELAY_MS",
    "HFS_SUBSCRIPTION_HANDSHAKE_RETRY_BASE_MS",
    "HFS_SUBSCRIPTION_HANDSHAKE_RETRY_MAX_MS",
    "HFS_SUBSCRIPTION_STATUS_WRITE_TIMEOUT_MS",
    "HFS_SUBSCRIPTION_SMTP_TIMEOUT_SECS",
    "HFS_SUBSCRIPTION_WS_BIND_TIMEOUT_MS",
    "HFS_SUBSCRIPTION_WS_DELIVERY_TIMEOUT_MS",
    "HFS_SUBSCRIPTION_WS_SEND_TIMEOUT_MS",
];

const SUBSCRIPTION_SMTP_PORT: &str = "HFS_SUBSCRIPTION_SMTP_PORT";

/// One message per on/off or numeric `HFS_SUBSCRIPTION*` setting that
/// `lookup` returns a value for and that value is not of the setting's type.
/// Empty when every one is unset, blank or valid.
///
/// The subscription wiring falls back to the default on such a value; a
/// binary calls this first to refuse to start instead.
pub fn subscription_env_value_errors(lookup: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let mut errors = Vec::new();
    for &name in SUBSCRIPTION_SWITCHES {
        if let Err(error) = switch(name, lookup(name).as_deref(), false) {
            errors.push(error);
        }
    }
    for &name in SUBSCRIPTION_U32 {
        if let Err(error) = parsed::<u32>(name, lookup(name).as_deref(), EXPECTED_U32) {
            errors.push(error);
        }
    }
    for &name in SUBSCRIPTION_U64 {
        if let Err(error) = parsed::<u64>(name, lookup(name).as_deref(), EXPECTED_U64) {
            errors.push(error);
        }
    }
    if let Err(error) = parsed::<u16>(
        SUBSCRIPTION_SMTP_PORT,
        lookup(SUBSCRIPTION_SMTP_PORT).as_deref(),
        EXPECTED_PORT,
    ) {
        errors.push(error);
    }
    errors
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup_in(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let vars: Vec<(String, String)> = vars
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect();
        move |name| {
            vars.iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        }
    }

    #[test]
    fn switch_accepts_every_spelling_in_any_case() {
        for raw in ["true", "TRUE", "1", "yes", "Yes", "on", "ON", " on\t"] {
            assert_eq!(
                parse_switch("EXAMPLE_SWITCH", raw),
                Ok(Some(true)),
                "{raw:?}"
            );
        }
        for raw in ["false", "False", "0", "no", "NO", "off", "Off", " off "] {
            assert_eq!(
                parse_switch("EXAMPLE_SWITCH", raw),
                Ok(Some(false)),
                "{raw:?}"
            );
        }
    }

    #[test]
    fn blank_switch_keeps_the_default() {
        assert_eq!(parse_switch("EXAMPLE_SWITCH", ""), Ok(None));
        assert_eq!(switch("EXAMPLE_SWITCH", Some("  "), true), Ok(true));
        assert_eq!(switch("EXAMPLE_SWITCH", Some(""), false), Ok(false));
        assert_eq!(switch("EXAMPLE_SWITCH", None, true), Ok(true));
    }

    #[test]
    fn unknown_switch_value_is_an_error_naming_variable_and_value() {
        for raw in ["enabled", "2", "tru", "y", "-1"] {
            let error = switch("EXAMPLE_SWITCH", Some(raw), true).unwrap_err();
            assert!(error.contains("EXAMPLE_SWITCH"), "{error}");
            assert!(error.contains(raw), "{error}");
        }
    }

    #[test]
    fn parsed_trims_and_treats_blank_as_unset() {
        assert_eq!(
            parsed::<u32>("EXAMPLE_NUMBER", Some(" 42 "), EXPECTED_U32),
            Ok(Some(42))
        );
        assert_eq!(
            parsed::<u32>("EXAMPLE_NUMBER", Some(" "), EXPECTED_U32),
            Ok(None)
        );
        assert_eq!(
            parsed::<u32>("EXAMPLE_NUMBER", None, EXPECTED_U32),
            Ok(None)
        );
    }

    #[test]
    fn unparsable_number_is_an_error_naming_variable_and_value() {
        let error = parsed::<u64>("EXAMPLE_NUMBER", Some("5s"), EXPECTED_U64).unwrap_err();
        assert!(error.contains("EXAMPLE_NUMBER"), "{error}");
        assert!(error.contains("5s"), "{error}");
        assert!(parsed::<u16>("EXAMPLE_NUMBER", Some("70000"), EXPECTED_PORT).is_err());
        assert!(parsed::<u32>("EXAMPLE_NUMBER", Some("-1"), EXPECTED_U32).is_err());
    }

    #[test]
    fn valid_and_unset_subscription_settings_report_nothing() {
        assert!(subscription_env_value_errors(lookup_in(&[])).is_empty());
        let errors = subscription_env_value_errors(lookup_in(&[
            ("HFS_SUBSCRIPTIONS_ENABLED", "no"),
            ("HFS_SUBSCRIPTION_ALLOW_PRIVATE_ENDPOINTS", "OFF"),
            ("HFS_SUBSCRIPTION_MESSAGING_ENABLED", "yes"),
            ("HFS_SUBSCRIPTION_SMTP_ALLOW_FROM_OVERRIDE", "On"),
            ("HFS_SUBSCRIPTION_SMTP_PORT", " 587 "),
            ("HFS_SUBSCRIPTION_SMTP_TIMEOUT_SECS", ""),
            ("HFS_SUBSCRIPTION_STATUS_WRITE_TIMEOUT_MS", "2500"),
            ("HFS_SUBSCRIPTION_WS_BIND_TIMEOUT_MS", "2000"),
            ("HFS_SUBSCRIPTION_WS_SEND_TIMEOUT_MS", " 60000 "),
            ("HFS_SUBSCRIPTION_WS_DELIVERY_TIMEOUT_MS", "120000"),
        ]));
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn each_unparsable_subscription_setting_is_reported_by_name() {
        let vars = [
            ("HFS_SUBSCRIPTIONS_ENABLED", "enabled"),
            ("HFS_SUBSCRIPTION_ALLOW_PRIVATE_ENDPOINTS", "maybe"),
            ("HFS_SUBSCRIPTION_MESSAGING_ENABLED", "2"),
            ("HFS_SUBSCRIPTION_PERSIST_STATUS", "nope"),
            ("HFS_SUBSCRIPTION_REHYDRATE", "si"),
            ("HFS_SUBSCRIPTION_REHYDRATE_HANDSHAKE", "t"),
            ("HFS_SUBSCRIPTION_SMTP_ALLOW_FROM_OVERRIDE", "treu"),
            ("HFS_SUBSCRIPTION_HANDSHAKE_MAX_ATTEMPTS", "three"),
            ("HFS_SUBSCRIPTION_REHYDRATE_BATCH_SIZE", "-5"),
            ("HFS_SUBSCRIPTION_REHYDRATE_HANDSHAKE_CONCURRENCY", "1.5"),
            ("HFS_SUBSCRIPTION_HANDSHAKE_INITIAL_DELAY_MS", "1s"),
            ("HFS_SUBSCRIPTION_HANDSHAKE_RETRY_BASE_MS", "x"),
            ("HFS_SUBSCRIPTION_HANDSHAKE_RETRY_MAX_MS", "x"),
            ("HFS_SUBSCRIPTION_STATUS_WRITE_TIMEOUT_MS", "5000ms"),
            ("HFS_SUBSCRIPTION_SMTP_TIMEOUT_SECS", "thirty"),
            ("HFS_SUBSCRIPTION_WS_BIND_TIMEOUT_MS", "10s"),
            ("HFS_SUBSCRIPTION_WS_SEND_TIMEOUT_MS", "abc"),
            ("HFS_SUBSCRIPTION_WS_DELIVERY_TIMEOUT_MS", "2m"),
            ("HFS_SUBSCRIPTION_SMTP_PORT", "smtp"),
        ];
        let errors = subscription_env_value_errors(lookup_in(&vars));
        assert_eq!(errors.len(), vars.len(), "{errors:?}");
        for (name, value) in vars {
            assert!(
                errors
                    .iter()
                    .any(|error| error.starts_with(&format!("{name}=")) && error.contains(value)),
                "{name} missing from {errors:?}"
            );
        }
    }
}
