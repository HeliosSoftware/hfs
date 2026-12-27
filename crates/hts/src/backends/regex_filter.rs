//! Compiling and matching a `regex` compose filter, for both backends.
//!
//! The `regex` crate matches in time proportional to the size of the compiled
//! program times the length of the value. Both factors are bounded here, so
//! one match stays well under a second and a loop that calls
//! [`request_scope::check`](super::request_scope::check) on every row ends
//! soon after its request is dropped (#3779).

use regex::{Regex, RegexBuilder};

use crate::error::HtsError;

/// Largest compiled program of a `regex` filter, in bytes.
///
/// A tenth of the default of the `regex` crate. One Unicode class such as
/// `\w` compiles to tens of kilobytes and a pattern over ASCII to a few
/// hundred bytes per atom, so filters on codes and displays fit; a long
/// counted repetition of Unicode classes such as `\w{100}` does not.
pub(crate) const REGEX_SIZE_LIMIT: usize = 1 << 20;

/// Cache of the lazy DFA of a `regex` filter, in bytes. Half the default of
/// the `regex` crate. A pattern whose DFA needs more is matched by a slower
/// engine, not refused.
pub(crate) const REGEX_DFA_SIZE_LIMIT: usize = 1 << 20;

/// Longest value, in bytes, a `regex` filter is matched against.
pub(crate) const MAX_REGEX_MATCH_LEN: usize = 4096;

/// Compiles a `regex` filter value into a matcher that must match the whole
/// candidate string.
///
/// The pattern is wrapped in `\A(?:…)\z`: FHIR matches the entire value, the
/// anchors ignore multiline flags and the group keeps a top-level alternation
/// whole. The `regex` crate has no backreferences or lookaround.
///
/// An empty value, a value the `regex` crate does not accept and a pattern
/// whose compiled program exceeds [`REGEX_SIZE_LIMIT`] are refused with
/// [`HtsError::VsInvalid`].
pub(crate) fn compile(pattern: &str) -> Result<Regex, HtsError> {
    if pattern.is_empty() {
        return Err(HtsError::VsInvalid(
            "ValueSet compose filter with op='regex' has an empty value".to_string(),
        ));
    }
    RegexBuilder::new(&format!("\\A(?:{pattern})\\z"))
        .size_limit(REGEX_SIZE_LIMIT)
        .dfa_size_limit(REGEX_DFA_SIZE_LIMIT)
        .build()
        .map_err(|e| match e {
            regex::Error::CompiledTooBig(_) => HtsError::VsInvalid(format!(
                "ValueSet compose filter has a regular expression '{pattern}' that compiles \
                 to more than {REGEX_SIZE_LIMIT} bytes; use a simpler pattern, for example \
                 ASCII classes such as [A-Za-z0-9] in place of \\w or \\d"
            )),
            other => HtsError::VsInvalid(format!(
                "ValueSet compose filter has an invalid regular expression '{pattern}': {other}"
            )),
        })
}

/// Whether `value` fully matches `regex`.
///
/// A value longer than [`MAX_REGEX_MATCH_LEN`] is not matched: the request
/// fails with [`HtsError::ExpansionTooCostly`], because leaving the concept out would
/// give an expansion that looks complete and is not.
pub(crate) fn is_match(regex: &Regex, value: &str) -> Result<bool, HtsError> {
    if value.len() > MAX_REGEX_MATCH_LEN {
        return Err(HtsError::ExpansionTooCostly(format!(
            "a regex filter met a value of {} bytes; values longer than \
             {MAX_REGEX_MATCH_LEN} bytes are not matched",
            value.len()
        )));
    }
    Ok(regex.is_match(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_patterns_compile_within_the_size_limit() {
        for pattern in [
            "A[0-9]+",
            r"[A-Z]\d{2}(\.\d{1,4})?",
            r"\d{1,5}-\d",
            r"\w+",
            "(?i)(acute|chronic) .*itis",
            &"a".repeat(1024),
        ] {
            assert!(compile(pattern).is_ok(), "pattern {pattern:?}");
        }
    }

    #[test]
    fn a_pattern_over_the_size_limit_is_refused_as_vs_invalid() {
        for pattern in [r"\w{100}", r"(?:\w{1,10}){1,10}"] {
            match compile(pattern) {
                Err(HtsError::VsInvalid(message)) => {
                    assert!(message.contains("compiles to more than"), "{message}");
                }
                other => panic!("pattern {pattern:?}: {other:?}"),
            }
        }
    }

    #[test]
    fn a_value_at_the_length_limit_is_matched_and_a_longer_one_is_refused() {
        let regex = compile("a+").unwrap();
        assert!(is_match(&regex, &"a".repeat(MAX_REGEX_MATCH_LEN)).unwrap());
        assert!(!is_match(&regex, "ab").unwrap());
        assert!(matches!(
            is_match(&regex, &"a".repeat(MAX_REGEX_MATCH_LEN + 1)),
            Err(HtsError::ExpansionTooCostly(_))
        ));
    }
}
