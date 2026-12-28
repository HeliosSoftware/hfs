//! The expansion parameters a ValueSet declares on its own compose, with the
//! `valueset-expansion-parameter` extension.
//!
//! Each extension has a `name` (`valueCode`) and a `value` (`value[x]`). They
//! stand in for request parameters the caller did not give: a request
//! parameter of the same name wins.

use serde_json::Value;

/// The canonical URL of the extension.
pub(crate) const EXPANSION_PARAMETER: &str =
    "http://hl7.org/fhir/StructureDefinition/valueset-expansion-parameter";

/// Most parameters of one compose that are read; the rest are ignored.
pub(crate) const MAX_COMPOSE_PARAMETERS: usize = 64;

/// The parameters `compose` declares, in order: `(name, value[x] key, value)`.
pub(crate) fn declared(compose: &Value) -> impl Iterator<Item = (&str, &str, &Value)> {
    compose
        .get("extension")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|extension| {
            extension.get("url").and_then(Value::as_str) == Some(EXPANSION_PARAMETER)
        })
        .take(MAX_COMPOSE_PARAMETERS)
        .filter_map(|extension| {
            let parts = extension.get("extension")?.as_array()?;
            let part = |url: &str| {
                parts
                    .iter()
                    .find(|part| part.get("url").and_then(Value::as_str) == Some(url))
            };
            let name = part("name")?.get("valueCode")?.as_str()?;
            let (key, value) = part("value")?
                .as_object()?
                .iter()
                .find(|(key, _)| key.starts_with("value"))?;
            Some((name, key.as_str(), value))
        })
}

/// The text values of the parameters called `name`. A boolean reads as
/// `true` / `false`.
pub(crate) fn texts<'a>(compose: &'a Value, name: &'a str) -> impl Iterator<Item = String> + 'a {
    declared(compose)
        .filter(move |(declared_name, _, _)| *declared_name == name)
        .filter_map(|(_, _, value)| match value {
            Value::String(text) => Some(text.clone()),
            Value::Bool(flag) => Some(flag.to_string()),
            _ => None,
        })
}

/// What the compose says with `versionsMatch`, if anything.
///
/// `true`: an exclude removes a code whatever version of the code system it
/// came from, also when the exclude names a version. `false`: an exclude that
/// names a version removes the code from that version only.
pub(crate) fn versions_match(compose: &Value) -> Option<bool> {
    texts(compose, "versionsMatch").find_map(|text| match text.as_str() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    })
}

/// The `system-version` defaults the compose declares: code system URL to
/// version, for includes that name no version. The first one for a code
/// system counts.
pub(crate) fn system_version_defaults(compose: &Value) -> Vec<(String, String)> {
    let mut defaults: Vec<(String, String)> = Vec::new();
    for text in texts(compose, "system-version") {
        let Some((system, version)) = text.split_once('|') else {
            continue;
        };
        if system.is_empty() || version.is_empty() {
            continue;
        }
        if !defaults.iter().any(|(known, _)| known == system) {
            defaults.push((system.to_string(), version.to_string()));
        }
    }
    defaults
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parameter(name: &str, key: &str, value: Value) -> Value {
        json!({"url": EXPANSION_PARAMETER, "extension": [
            {"url": "name", "valueCode": name},
            {"url": "value", key: value}
        ]})
    }

    #[test]
    fn reads_the_declared_parameters() {
        let compose = json!({"extension": [
            parameter("versionsMatch", "valueString", json!("true")),
            parameter("system-version", "valueCanonical", json!("http://cs|1")),
            parameter("system-version", "valueUri", json!("http://cs|2")),
            parameter("system-version", "valueUri", json!("http://other|3")),
            parameter("system-version", "valueUri", json!("no-version")),
            {"url": "http://example.org/other", "valueString": "x"},
            {"url": EXPANSION_PARAMETER, "extension": [{"url": "name", "valueCode": "count"}]}
        ]});
        assert_eq!(versions_match(&compose), Some(true));
        assert_eq!(
            system_version_defaults(&compose),
            vec![
                ("http://cs".to_string(), "1".to_string()),
                ("http://other".to_string(), "3".to_string())
            ]
        );
        assert_eq!(declared(&compose).count(), 5);
    }

    #[test]
    fn versions_match_reads_both_forms_and_nothing_else() {
        let with = |key: &str, value: Value| json!({"extension": [parameter("versionsMatch", key, value)]});
        assert_eq!(
            versions_match(&with("valueBoolean", json!(false))),
            Some(false)
        );
        assert_eq!(
            versions_match(&with("valueString", json!("false"))),
            Some(false)
        );
        assert_eq!(versions_match(&with("valueString", json!("maybe"))), None);
        assert_eq!(versions_match(&json!({})), None);
    }
}
