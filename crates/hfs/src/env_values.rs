//! Startup check of the `HFS_*` values `hfs` reads outside `ServerConfig`:
//! the S3 on/off settings, the MongoDB pool and timeout numbers,
//! `HFS_COMPOSITE_SYNC_MODE`, and the on/off and numeric `HFS_SUBSCRIPTION*`
//! settings read by `helios-rest`.
//!
//! Each reader falls back to its default on a value it cannot read, which for
//! an on/off setting used to mean "on" for `no` and `off`. `hfs` refuses to
//! start on the messages collected here instead.

use helios_rest::env_value::{self, EXPECTED_U32, EXPECTED_U64};

/// Selects how an Elasticsearch-backed composite store syncs its search index.
pub const COMPOSITE_SYNC_MODE_VAR: &str = "HFS_COMPOSITE_SYNC_MODE";

const SWITCHES: &[&str] = &[
    "HFS_S3_FORCE_PATH_STYLE",
    "HFS_S3_ALLOW_HTTP",
    "HFS_S3_VALIDATE_BUCKETS",
    "HFS_BULK_EXPORT_S3_FORCE_PATH_STYLE",
    "HFS_BULK_SUBMIT_S3_FORCE_PATH_STYLE",
];

const U32_SETTINGS: &[&str] = &["HFS_MONGODB_MAX_CONNECTIONS"];

const U64_SETTINGS: &[&str] = &[
    "HFS_MONGODB_CONNECT_TIMEOUT_MS",
    "HFS_MONGODB_SERVER_SELECTION_TIMEOUT_MS",
];

/// A value of `HFS_COMPOSITE_SYNC_MODE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompositeSyncMode {
    Synchronous,
    Asynchronous,
    Hybrid,
}

/// Reads `HFS_COMPOSITE_SYNC_MODE`: `synchronous` (or `sync`), `asynchronous`
/// (or `async`), `hybrid`, in any case, surrounding whitespace ignored.
/// `Ok(None)` when `raw` is blank; anything else is an error naming the
/// variable and the value.
pub fn parse_composite_sync_mode(raw: &str) -> Result<Option<CompositeSyncMode>, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" => Ok(None),
        "synchronous" | "sync" => Ok(Some(CompositeSyncMode::Synchronous)),
        "asynchronous" | "async" => Ok(Some(CompositeSyncMode::Asynchronous)),
        "hybrid" => Ok(Some(CompositeSyncMode::Hybrid)),
        _ => Err(format!(
            "{COMPOSITE_SYNC_MODE_VAR}={raw:?} is not a sync mode (asynchronous, synchronous or hybrid)"
        )),
    }
}

/// One message per setting `lookup` returns a value for when that value is
/// not of the setting's type. Empty when every one is unset, blank or valid.
pub fn startup_env_value_errors(lookup: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let mut errors = Vec::new();
    for &name in SWITCHES {
        if let Err(error) = env_value::switch(name, lookup(name).as_deref(), false) {
            errors.push(error);
        }
    }
    for &name in U32_SETTINGS {
        if let Err(error) = env_value::parsed::<u32>(name, lookup(name).as_deref(), EXPECTED_U32) {
            errors.push(error);
        }
    }
    for &name in U64_SETTINGS {
        if let Err(error) = env_value::parsed::<u64>(name, lookup(name).as_deref(), EXPECTED_U64) {
            errors.push(error);
        }
    }
    if let Some(Err(error)) =
        lookup(COMPOSITE_SYNC_MODE_VAR).map(|raw| parse_composite_sync_mode(&raw))
    {
        errors.push(error);
    }
    errors.extend(env_value::subscription_env_value_errors(lookup));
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
    fn unset_environment_reports_nothing() {
        assert!(startup_env_value_errors(lookup_in(&[])).is_empty());
    }

    #[test]
    fn valid_and_blank_values_report_nothing() {
        let errors = startup_env_value_errors(lookup_in(&[
            ("HFS_S3_ALLOW_HTTP", "no"),
            ("HFS_S3_FORCE_PATH_STYLE", "ON"),
            ("HFS_S3_VALIDATE_BUCKETS", ""),
            ("HFS_BULK_EXPORT_S3_FORCE_PATH_STYLE", "1"),
            ("HFS_BULK_SUBMIT_S3_FORCE_PATH_STYLE", " false "),
            ("HFS_MONGODB_MAX_CONNECTIONS", " 20 "),
            ("HFS_MONGODB_CONNECT_TIMEOUT_MS", "5000"),
            ("HFS_MONGODB_SERVER_SELECTION_TIMEOUT_MS", ""),
            ("HFS_COMPOSITE_SYNC_MODE", "Sync"),
            ("HFS_SUBSCRIPTIONS_ENABLED", "off"),
        ]));
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn each_unparsable_value_is_reported_by_name() {
        let vars = [
            ("HFS_S3_FORCE_PATH_STYLE", "path"),
            ("HFS_S3_ALLOW_HTTP", "never"),
            ("HFS_S3_VALIDATE_BUCKETS", "skip"),
            ("HFS_BULK_EXPORT_S3_FORCE_PATH_STYLE", "2"),
            ("HFS_BULK_SUBMIT_S3_FORCE_PATH_STYLE", "y"),
            ("HFS_MONGODB_MAX_CONNECTIONS", "ten"),
            ("HFS_MONGODB_CONNECT_TIMEOUT_MS", "5s"),
            ("HFS_MONGODB_SERVER_SELECTION_TIMEOUT_MS", "-1"),
            ("HFS_COMPOSITE_SYNC_MODE", "eventual"),
            ("HFS_SUBSCRIPTIONS_ENABLED", "enabled"),
            ("HFS_SUBSCRIPTION_SMTP_PORT", "smtp"),
        ];
        let errors = startup_env_value_errors(lookup_in(&vars));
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

    #[test]
    fn sync_mode_spellings() {
        for (raw, mode) in [
            ("synchronous", CompositeSyncMode::Synchronous),
            ("SYNC", CompositeSyncMode::Synchronous),
            (" asynchronous ", CompositeSyncMode::Asynchronous),
            ("async", CompositeSyncMode::Asynchronous),
            ("Hybrid", CompositeSyncMode::Hybrid),
        ] {
            assert_eq!(parse_composite_sync_mode(raw), Ok(Some(mode)), "{raw:?}");
        }
        assert_eq!(parse_composite_sync_mode(" "), Ok(None));
        assert!(parse_composite_sync_mode("synch").is_err());
    }
}
