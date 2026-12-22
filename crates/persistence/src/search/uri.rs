//! Path-segment helpers for the uri search type's `:above` / `:below` modifiers.

use crate::error::{SearchError, StorageError, StorageResult};
use crate::types::{SearchModifier, SearchParamType, SearchQuery};

/// Most parents a uri or reference `:above` value may have. MongoDB and
/// Elasticsearch look up every parent by name, and each is a copy of most of
/// the value, so without a limit the list grows with the square of the value's
/// length (#4000).
pub const MAX_PARENT_URIS: usize = 32;

/// Longest uri or reference `:above` value accepted, in bytes. Together with
/// [`MAX_PARENT_URIS`] it bounds what one value can expand to.
pub const MAX_ABOVE_VALUE_BYTES: usize = 2048;

/// The parents of `uri`, longest first, down to its scheme and authority. The
/// query and fragment are not part of any parent.
fn parent_uris(uri: &str) -> impl Iterator<Item = &str> {
    // Strip query and fragment
    let base = uri.split(['?', '#']).next().unwrap_or(uri);

    // The first '/' after the authority: nothing shorter is a parent.
    let min_len = base
        .find("://")
        .and_then(|idx| base[idx + 3..].find('/').map(|i| idx + 3 + i))
        .unwrap_or(0);

    let mut current = base;
    std::iter::from_fn(move || {
        let last_slash = current.rfind('/').filter(|&at| at >= min_len)?;
        current = &current[..last_slash];
        Some(current)
    })
    .filter(|parent| !parent.is_empty())
}

/// Whether `uri` is past [`MAX_ABOVE_VALUE_BYTES`] or [`MAX_PARENT_URIS`].
/// Copies nothing.
fn exceeds_above_limits(uri: &str) -> bool {
    uri.len() > MAX_ABOVE_VALUE_BYTES || parent_uris(uri).nth(MAX_PARENT_URIS).is_some()
}

/// Computes all parent URIs for :above matching (shared with the reference
/// handler's URL/path-prefix `:above`).
///
/// For "http://example.org/fhir/ValueSet/123", returns:
/// - "http://example.org/fhir/ValueSet/123"
/// - "http://example.org/fhir/ValueSet"
/// - "http://example.org/fhir"
/// - "http://example.org"
///
/// `None` is a value past the limits [`validate_uri_above_values`] enforces.
/// The caller must refuse it: a shortened list would silently miss matches.
pub fn compute_parent_uris(uri: &str) -> Option<Vec<String>> {
    if exceeds_above_limits(uri) {
        return None;
    }
    Some(
        std::iter::once(uri)
            .chain(parent_uris(uri))
            .map(str::to_string)
            .collect(),
    )
}

/// The refusal for an `:above` value of the parameter `name` that is past the
/// limits.
pub(crate) fn above_value_too_large(name: &str) -> StorageError {
    StorageError::Search(SearchError::QueryParseError {
        message: format!(
            "a value of '{name}:above' is too large: at most {MAX_PARENT_URIS} parent paths and \
             {MAX_ABOVE_VALUE_BYTES} bytes are accepted"
        ),
    })
}

/// Refuses a uri or reference `:above` value with more than
/// [`MAX_PARENT_URIS`] parents or longer than [`MAX_ABOVE_VALUE_BYTES`]
/// (#4000).
///
/// Call it beside the other search gates from every entry point that builds a
/// backend query. SQLite and PostgreSQL do not expand the parents, but refuse
/// the same values so that every backend answers alike.
///
/// It skips token parameters, whose `:above` is code subsumption, and chained
/// parameters, whose type here is the reference hop's: the terminal search the
/// chain resolver issues passes this gate with its own type.
pub fn validate_uri_above_values(query: &SearchQuery) -> StorageResult<()> {
    for param in &query.parameters {
        if param.modifier != Some(SearchModifier::Above)
            || !param.chain.is_empty()
            || !matches!(
                param.param_type,
                SearchParamType::Uri | SearchParamType::Reference
            )
        {
            continue;
        }
        if param.values.iter().any(|v| exceeds_above_limits(&v.value)) {
            return Err(above_value_too_large(&param.name));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ChainedParameter, SearchParameter, SearchValue};

    /// A URL with `count` path segments, and so `count` parents.
    fn segments(count: usize) -> String {
        format!("http://example.org{}", "/a".repeat(count))
    }

    fn above(param_type: SearchParamType, values: &[&str]) -> SearchParameter {
        SearchParameter {
            name: "url".to_string(),
            param_type,
            modifier: Some(SearchModifier::Above),
            values: values.iter().map(|v| SearchValue::eq(*v)).collect(),
            ..Default::default()
        }
    }

    fn validate(param: SearchParameter) -> StorageResult<()> {
        validate_uri_above_values(&SearchQuery::new("ValueSet").with_parameter(param))
    }

    #[test]
    fn parent_uris_walk_segments_down_to_the_authority() {
        let parents = compute_parent_uris("http://example.org/fhir/ValueSet/123").unwrap();
        assert!(parents.contains(&"http://example.org/fhir/ValueSet/123".to_string()));
        assert!(parents.contains(&"http://example.org/fhir/ValueSet".to_string()));
        assert!(parents.contains(&"http://example.org/fhir".to_string()));
        assert!(parents.contains(&"http://example.org".to_string()));
        assert!(!parents.contains(&"http:/".to_string()));
        assert!(!parents.contains(&"".to_string()));

        // The original value (query string included) is kept verbatim as
        // the first element; the walk itself operates on the stripped base,
        // so the query is not reflected in any of the other entries.
        let with_query = "http://example.org/a/b?x=1";
        let parents = compute_parent_uris(with_query).unwrap();
        assert_eq!(parents.first(), Some(&with_query.to_string()));
        assert!(parents.contains(&"http://example.org/a".to_string()));
    }

    #[test]
    fn a_relative_reference_has_its_leading_segments_as_parents() {
        assert_eq!(
            compute_parent_uris("Patient/1/_history/2").unwrap(),
            [
                "Patient/1/_history/2",
                "Patient/1/_history",
                "Patient/1",
                "Patient"
            ]
        );
        assert_eq!(compute_parent_uris("/a").unwrap(), ["/a"]);
        assert_eq!(compute_parent_uris("urn:oid:1.2").unwrap(), ["urn:oid:1.2"]);
    }

    #[test]
    fn parents_are_computed_up_to_the_limit_and_never_shortened() {
        let at_limit = compute_parent_uris(&segments(MAX_PARENT_URIS)).unwrap();
        assert_eq!(at_limit.len(), MAX_PARENT_URIS + 1);
        assert_eq!(
            at_limit.last().map(String::as_str),
            Some("http://example.org")
        );
        assert_eq!(compute_parent_uris(&segments(MAX_PARENT_URIS + 1)), None);
    }

    #[test]
    fn a_value_longer_than_the_limit_has_no_parents_computed() {
        let prefix = "http://example.org/";
        let at_limit = format!(
            "{prefix}{}",
            "a".repeat(MAX_ABOVE_VALUE_BYTES - prefix.len())
        );
        assert!(compute_parent_uris(&at_limit).is_some());
        assert_eq!(compute_parent_uris(&format!("{at_limit}a")), None);
    }

    #[test]
    fn the_gate_refuses_a_uri_or_reference_value_past_the_limit() {
        let (at_limit, over) = (segments(MAX_PARENT_URIS), segments(MAX_PARENT_URIS + 1));
        for param_type in [SearchParamType::Uri, SearchParamType::Reference] {
            assert!(validate(above(param_type, &[&at_limit, &at_limit])).is_ok());
            // Any alternative past the limit refuses the search.
            match validate(above(param_type, &[&at_limit, &over])) {
                Err(StorageError::Search(SearchError::QueryParseError { message })) => {
                    assert!(message.contains("'url:above'"), "{message}");
                    assert!(message.contains("at most 32 parent paths"), "{message}");
                }
                other => panic!("expected QueryParseError, got {other:?}"),
            }
        }
    }

    #[test]
    fn the_gate_leaves_other_searches_alone() {
        let over = segments(MAX_PARENT_URIS + 1);
        // Token `:above` is code subsumption, not a path hierarchy.
        assert!(validate(above(SearchParamType::Token, &[&over])).is_ok());
        for modifier in [None, Some(SearchModifier::Below)] {
            let mut param = above(SearchParamType::Uri, &[&over]);
            param.modifier = modifier;
            assert!(validate(param).is_ok());
        }
        // The terminal search of a chain passes the gate with its own type.
        let mut chained = above(SearchParamType::Reference, &[&over]);
        chained.chain = vec![ChainedParameter {
            reference_param: "subject".to_string(),
            target_type: None,
            target_param: "code".to_string(),
            has: None,
        }];
        assert!(validate(chained).is_ok());
    }
}
