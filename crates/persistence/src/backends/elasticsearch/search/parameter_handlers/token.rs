//! Token parameter handler for Elasticsearch.

use serde_json::{Value, json};

use crate::search::{IMPLICIT_TOKEN_SYSTEM, implicit_system_candidates};
use crate::types::{SearchModifier, SearchParameter};

/// Builds an ES query clause for a token search parameter.
pub fn build_clause(param: &SearchParameter, value: &str) -> Option<Value> {
    let name = &param.name;

    // Handle modifiers first
    match param.modifier {
        // `:not` builds the POSITIVE clause here; the query builder negates once,
        // around the OR of all values (#473). Negating per value made
        // `:not=a,b` mean "NOT a OR NOT b", so any resource carrying both values
        // satisfied one half of the OR and leaked back into the result set.
        Some(SearchModifier::Text) => {
            return build_text_clause(name, value);
        }
        Some(SearchModifier::TextAdvanced) => {
            return build_text_advanced_clause(name, value);
        }
        Some(SearchModifier::CodeText) => {
            return build_code_text_clause(name, value);
        }
        Some(SearchModifier::OfType) => {
            return build_of_type_clause(name, value);
        }
        _ => {}
    }

    build_token_condition(name, value, param.modifier.as_ref())
}

/// Builds the core token matching condition.
fn build_token_condition(
    name: &str,
    value: &str,
    _modifier: Option<&SearchModifier>,
) -> Option<Value> {
    let mut must_conditions = vec![json!({ "term": { "search_params.token.name": name } })];

    if let Some((system, code)) = value.split_once('|') {
        if system.is_empty() && !code.is_empty() {
            // |code - code with no system. A `code` element has no system
            // property either; its entry carries the marker (#1379).
            must_conditions.push(json!({ "term": { "search_params.token.code": code } }));
            must_conditions.push(json!({
                "bool": {
                    "should": [
                        { "bool": { "must_not": [
                            { "exists": { "field": "search_params.token.system" } }
                        ] } },
                        { "term": { "search_params.token.system": IMPLICIT_TOKEN_SYSTEM } }
                    ],
                    "minimum_should_match": 1
                }
            }));
        } else if !system.is_empty() && code.is_empty() {
            // system| - any code in system
            must_conditions.push(json!({ "term": { "search_params.token.system": system } }));
        } else {
            // system|code - both must match; or a `code` element, whose
            // system is implicit and not verifiable here (#1379).
            must_conditions.push(json!({
                "terms": { "search_params.token.system": implicit_system_candidates(system) }
            }));
            must_conditions.push(json!({ "term": { "search_params.token.code": code } }));
        }
    } else {
        // code only - match code in any system
        must_conditions.push(json!({ "term": { "search_params.token.code": value } }));
    }

    Some(json!({
        "nested": {
            "path": "search_params.token",
            "query": {
                "bool": {
                    "must": must_conditions
                }
            }
        }
    }))
}

/// Builds a :text modifier clause (search on display).
fn build_text_clause(name: &str, value: &str) -> Option<Value> {
    Some(json!({
        "nested": {
            "path": "search_params.token",
            "query": {
                "bool": {
                    "must": [
                        { "term": { "search_params.token.name": name } },
                        {
                            "match": {
                                "search_params.token.display": {
                                    "query": value,
                                    "operator": "and"
                                }
                            }
                        }
                    ]
                }
            }
        }
    }))
}

/// Builds a :text-advanced modifier clause (ES query string on display).
fn build_text_advanced_clause(name: &str, value: &str) -> Option<Value> {
    Some(json!({
        "nested": {
            "path": "search_params.token",
            "query": {
                "bool": {
                    "must": [
                        { "term": { "search_params.token.name": name } },
                        {
                            "query_string": {
                                "default_field": "search_params.token.display",
                                "query": value
                            }
                        }
                    ]
                }
            }
        }
    }))
}

/// Builds a :code-text modifier clause (case-insensitive starts-with on display).
fn build_code_text_clause(name: &str, value: &str) -> Option<Value> {
    Some(json!({
        "nested": {
            "path": "search_params.token",
            "query": {
                "bool": {
                    "must": [
                        { "term": { "search_params.token.name": name } },
                        { "match_phrase_prefix": { "search_params.token.display": value } }
                    ]
                }
            }
        }
    }))
}

/// Builds a :of-type modifier clause for Identifier types.
/// Format: type-system|type-code|value
///
/// A value of fewer than three parts names nothing: the shared `:of-type`
/// expectation (`modifier_parity_suite`), and SQLite, PostgreSQL and MongoDB
/// alike, match nothing for one. It is [`match_none`](super::date::match_none) and never `None`, which
/// the query builder refuses a parameter over (#2510) — and which, before it
/// did, dropped the value and returned every resource.
fn build_of_type_clause(name: &str, value: &str) -> Option<Value> {
    let parts: Vec<&str> = value.splitn(3, '|').collect();
    if parts.len() < 3 {
        return Some(super::date::match_none());
    }

    let type_system = parts[0];
    let type_code = parts[1];
    let identifier_value = parts[2];

    // An empty part is not compared, the value included, as on SQLite,
    // PostgreSQL and MongoDB: `system|MR|` is every Identifier of that type.
    // A value naming no part at all matches nothing.
    if parts.iter().all(|part| part.is_empty()) {
        return Some(super::date::match_none());
    }

    let mut must_conditions = vec![json!({ "term": { "search_params.token.name": name } })];
    if !identifier_value.is_empty() {
        must_conditions.push(json!({ "term": { "search_params.token.code": identifier_value } }));
    }

    if !type_system.is_empty() {
        must_conditions
            .push(json!({ "term": { "search_params.token.identifier_type_system": type_system } }));
    }
    if !type_code.is_empty() {
        must_conditions
            .push(json!({ "term": { "search_params.token.identifier_type_code": type_code } }));
    }

    Some(json!({
        "nested": {
            "path": "search_params.token",
            "query": {
                "bool": {
                    "must": must_conditions
                }
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{SearchParamType, SearchValue};

    fn make_param(name: &str, modifier: Option<SearchModifier>) -> SearchParameter {
        SearchParameter {
            name: name.to_string(),
            param_type: SearchParamType::Token,
            modifier,
            values: vec![SearchValue::eq("test")],
            chain: vec![],
            components: vec![],
        }
    }

    #[test]
    fn test_code_only() {
        let param = make_param("code", None);
        let clause = build_clause(&param, "8867-4").unwrap();
        let s = serde_json::to_string(&clause).unwrap();
        assert!(s.contains("8867-4"));
        assert!(s.contains("search_params.token.code"));
    }

    #[test]
    fn test_system_code() {
        let param = make_param("code", None);
        let clause = build_clause(&param, "http://loinc.org|8867-4").unwrap();
        let s = serde_json::to_string(&clause).unwrap();
        assert!(s.contains("http://loinc.org"));
        assert!(s.contains("8867-4"));
    }

    /// #1379: `system|code` accepts the named system or the marker of a `code`
    /// element; `|code` counts the marker as "no system"; `system|` does not
    /// mention it.
    #[test]
    fn test_implicit_system_marker() {
        let param = make_param("gender", None);
        let must = |value: &str| {
            build_clause(&param, value).unwrap()["nested"]["query"]["bool"]["must"].clone()
        };

        assert_eq!(
            must("http://hl7.org/fhir/administrative-gender|female")[1],
            json!({ "terms": { "search_params.token.system": [
                "http://hl7.org/fhir/administrative-gender",
                IMPLICIT_TOKEN_SYSTEM
            ] } })
        );
        assert_eq!(
            must("|female")[2]["bool"]["should"][1],
            json!({ "term": { "search_params.token.system": IMPLICIT_TOKEN_SYSTEM } })
        );
        assert!(
            !must("http://hl7.org/fhir/administrative-gender|")
                .to_string()
                .contains(IMPLICIT_TOKEN_SYSTEM)
        );
    }

    #[test]
    fn test_not_modifier_builds_positive_clause() {
        // The query builder applies the negation once, around all values (#473);
        // the per-value clause must stay positive.
        let param = make_param("gender", Some(SearchModifier::Not));
        let clause = build_clause(&param, "male").unwrap();
        let s = serde_json::to_string(&clause).unwrap();
        assert!(!s.contains("must_not"));
        assert!(s.contains("search_params.token.code"));
        assert!(s.contains("male"));
    }

    /// #2510: a value with fewer than three parts names nothing; it is a
    /// clause that matches nothing, never `None`, which the query builder
    /// refuses a parameter over.
    #[test]
    fn test_of_type_with_fewer_than_three_parts_matches_nothing() {
        let param = make_param("identifier", Some(SearchModifier::OfType));
        for short in ["MR|12345", "12345", ""] {
            assert_eq!(
                build_clause(&param, short),
                Some(json!({ "match_none": {} })),
                "{short:?}"
            );
        }

        let full = build_clause(
            &param,
            "http://terminology.hl7.org/CodeSystem/v2-0203|MR|12345",
        )
        .unwrap();
        assert!(full["nested"]["query"]["bool"]["must"].is_array());
    }

    /// An empty part is not compared, the value part included: the other
    /// backends read `system|MR|` as every Identifier of that type.
    #[test]
    fn test_of_type_does_not_compare_an_empty_value_part() {
        let param = make_param("identifier", Some(SearchModifier::OfType));
        let clause =
            build_clause(&param, "http://terminology.hl7.org/CodeSystem/v2-0203|MR|").unwrap();
        let must = clause["nested"]["query"]["bool"]["must"]
            .as_array()
            .unwrap();
        assert_eq!(must.len(), 3, "name, type system and type code: {must:?}");
        assert!(
            must.iter()
                .all(|c| c["term"].get("search_params.token.code").is_none()),
            "the empty value must not be compared: {must:?}"
        );
        assert_eq!(
            build_clause(&param, "||"),
            Some(json!({ "match_none": {} }))
        );
    }

    #[test]
    fn test_text_modifier() {
        let param = make_param("code", Some(SearchModifier::Text));
        let clause = build_clause(&param, "headache").unwrap();
        let s = serde_json::to_string(&clause).unwrap();
        assert!(s.contains("display"));
        assert!(s.contains("headache"));
    }
}
