//! URI parameter handler for Elasticsearch.

use serde_json::{Value, json};

use crate::types::{SearchModifier, SearchParameter};

pub(crate) use crate::search::compute_parent_uris;

/// Builds an ES query clause for a URI search parameter.
pub fn build_clause(param: &SearchParameter, value: &str) -> Option<Value> {
    let name = &param.name;

    let condition = match param.modifier {
        Some(SearchModifier::Contains) => {
            // :contains - case-insensitive substring match on the URI.
            json!({
                "wildcard": {
                    "search_params.uri.value": {
                        "value": format!("*{}*", value),
                        "case_insensitive": true
                    }
                }
            })
        }
        Some(SearchModifier::Below) => {
            // :below - Match URIs that start with the given value
            json!({
                "bool": {
                    "should": [
                        { "term": { "search_params.uri.value": value } },
                        { "prefix": { "search_params.uri.value": format!("{}/", value.trim_end_matches('/')) } }
                    ],
                    "minimum_should_match": 1
                }
            })
        }
        Some(SearchModifier::Above) => {
            // :above - Match URIs that are prefixes of the given value
            // This requires checking if the stored URI is a prefix of the search value
            // Use script query or build a set of possible prefixes
            // `None` is a value past the limits of `validate_uri_above_values`:
            // no clause, which the builder refuses (#2510).
            let prefixes = compute_parent_uris(value)?;
            json!({ "terms": { "search_params.uri.value": prefixes } })
        }
        _ => {
            // Default: exact match
            json!({ "term": { "search_params.uri.value": value } })
        }
    };

    Some(json!({
        "nested": {
            "path": "search_params.uri",
            "query": {
                "bool": {
                    "must": [
                        { "term": { "search_params.uri.name": name } },
                        condition
                    ]
                }
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{SearchParamType, SearchValue};

    fn make_param(modifier: Option<SearchModifier>) -> SearchParameter {
        SearchParameter {
            name: "url".to_string(),
            param_type: SearchParamType::Uri,
            modifier,
            values: vec![SearchValue::eq("http://example.org")],
            chain: vec![],
            components: vec![],
        }
    }

    #[test]
    fn test_exact_match() {
        let param = make_param(None);
        let clause = build_clause(&param, "http://example.org/fhir").unwrap();
        let s = serde_json::to_string(&clause).unwrap();
        assert!(s.contains("\"term\""));
        assert!(s.contains("http://example.org/fhir"));
    }

    #[test]
    fn test_below() {
        let param = make_param(Some(SearchModifier::Below));
        let clause = build_clause(&param, "http://example.org/fhir").unwrap();
        let s = serde_json::to_string(&clause).unwrap();
        assert!(s.contains("prefix"));
    }

    #[test]
    fn test_above_looks_up_the_value_and_its_parents() {
        let param = make_param(Some(SearchModifier::Above));
        let clause = build_clause(&param, "http://example.org/fhir/a").unwrap();
        assert_eq!(
            clause["nested"]["query"]["bool"]["must"][1],
            json!({ "terms": { "search_params.uri.value": [
                "http://example.org/fhir/a",
                "http://example.org/fhir",
                "http://example.org",
            ] } })
        );
    }

    /// #4000: refused, never answered from a shortened list of parents.
    #[test]
    fn test_above_has_no_clause_past_the_parent_limit() {
        let param = make_param(Some(SearchModifier::Above));
        let value = |count| format!("http://example.org{}", "/a".repeat(count));
        let limit = crate::search::MAX_PARENT_URIS;
        assert!(build_clause(&param, &value(limit)).is_some());
        assert!(build_clause(&param, &value(limit + 1)).is_none());
    }
}
