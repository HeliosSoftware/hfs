//! The code spaces a code system reserves for users to define their own codes.
//!
//! A CodeSystem states them with the
//! [`codesystem-reservedCodeSpace`](http://hl7.org/fhir/StructureDefinition/codesystem-reservedCodeSpace)
//! extension: `reservedCodeSpace` is a regular expression that a code must
//! match in full, and `default-display` is the display of a code in the space
//! that nothing defines. A code in a reserved code space is a valid code of
//! the code system whether or not anything defines it.
//!
//! What a request can make the server do with them is bounded here: at most
//! [`MAX_RESERVED_CODE_SPACES`] spaces of one code system are used, a pattern
//! is at most [`MAX_PATTERN_LEN`] bytes and compiles to at most
//! [`PATTERN_SIZE_LIMIT`] bytes, and a code longer than
//! [`MAX_MATCHED_CODE_LEN`] bytes is in no space.

use regex::{Regex, RegexBuilder};
use serde_json::Value;

/// URL of the extension that reserves a code space.
pub const RESERVED_CODE_SPACE_EXTENSION_URL: &str =
    "http://hl7.org/fhir/StructureDefinition/codesystem-reservedCodeSpace";

/// The display of a code in a reserved code space that states no
/// `default-display`, when nothing defines the code.
pub const DEFAULT_RESERVED_CODE_DISPLAY: &str = "User-assigned";

/// Most reserved code spaces of one code system that are used. The rest are
/// ignored, and [`ReservedCodeSpaces::complete`] says so.
pub const MAX_RESERVED_CODE_SPACES: usize = 16;

/// Longest `reservedCodeSpace` pattern, in bytes.
pub const MAX_PATTERN_LEN: usize = 512;

/// Largest compiled program of one pattern, in bytes. Enough for a pattern
/// over a few Unicode classes such as `\w`; the matcher is kept in memory for
/// as long as the code system is cached.
pub const PATTERN_SIZE_LIMIT: usize = 1 << 18;

/// Longest code, in bytes, that is matched against the patterns. A longer
/// code is in no space.
///
/// This is what bounds the cost of one match. The engine is linear in the
/// code, but a pattern can be written so that every byte of the code costs a
/// step for every position the pattern may be in (`[ab]*a[ab]{0,2000}`),
/// and how many positions can be alive is limited by the length of the code.
/// Measured with the costliest patterns that compile within
/// [`PATTERN_SIZE_LIMIT`]: 0.04 ms for a code of this length that matches
/// nothing (26 to 32 ms for one of 4096 bytes), so 0.7 ms for a code against
/// [`MAX_RESERVED_CODE_SPACES`] such spaces.
pub const MAX_MATCHED_CODE_LEN: usize = 128;

/// How many codes [`ReservedCodeSpaces::hold_each`] matches between two
/// calls of its check: a list of codes that is no longer wanted is given up
/// after at most this many matches.
pub const MATCHES_PER_CHECK: usize = 16;

/// One reserved code space of a code system.
#[derive(Debug, Clone)]
pub struct ReservedCodeSpace {
    pattern: Regex,
    /// The `default-display` the code space states, if any.
    pub default_display: Option<String>,
}

impl ReservedCodeSpace {
    /// The display of a code in this space that nothing defines.
    pub fn display(&self) -> &str {
        self.default_display
            .as_deref()
            .filter(|display| !display.is_empty())
            .unwrap_or(DEFAULT_RESERVED_CODE_DISPLAY)
    }

    /// Whether the whole of `code` matches the pattern of the space.
    pub fn holds(&self, code: &str) -> bool {
        code.len() <= MAX_MATCHED_CODE_LEN && self.pattern.is_match(code)
    }
}

/// The reserved code spaces of one stored code system version, with what an
/// answer about a code in one of them says about the code system.
#[derive(Debug, Clone, Default)]
pub struct ReservedCodeSpaces {
    /// `CodeSystem.version` of the code system that was read.
    pub version: Option<String>,
    /// `CodeSystem.name` (its URL when it has no name).
    pub name: Option<String>,
    /// `CodeSystem.language`.
    pub language: Option<String>,
    /// True when the code system says that it is not case sensitive
    /// (`caseSensitive = false`): its patterns then match a code in any case.
    pub any_case: bool,
    spaces: Vec<ReservedCodeSpace>,
    /// False when the code system states a code space that is not used: one
    /// past [`MAX_RESERVED_CODE_SPACES`], or one whose pattern is empty, too
    /// long, not a regular expression or too large once compiled. A code
    /// that matches none of the spaces in use may then still be reserved.
    pub complete: bool,
}

impl ReservedCodeSpaces {
    /// Reads the reserved code spaces from the parts of a CodeSystem
    /// resource: its `extension` array and its `caseSensitive`.
    ///
    /// Only `caseSensitive = false` makes the patterns match in any case, as
    /// a code system that says nothing is matched as written here: a pattern
    /// is written by the author of the code system, in the case that author
    /// means.
    pub fn from_parts(
        version: Option<String>,
        name: Option<String>,
        language: Option<String>,
        case_sensitive: Option<bool>,
        extensions: Option<&Value>,
    ) -> Self {
        let mut spaces = Vec::new();
        let mut complete = true;
        let declared = extensions
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|extension| {
                extension.get("url").and_then(Value::as_str)
                    == Some(RESERVED_CODE_SPACE_EXTENSION_URL)
            });
        for extension in declared {
            if spaces.len() == MAX_RESERVED_CODE_SPACES {
                complete = false;
                break;
            }
            let part = |name: &str| {
                extension
                    .get("extension")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .find(|part| part.get("url").and_then(Value::as_str) == Some(name))
                    .and_then(|part| part.get("valueString"))
                    .and_then(Value::as_str)
            };
            match part("reservedCodeSpace")
                .and_then(|pattern| compile(pattern, case_sensitive == Some(false)))
            {
                Some(pattern) => spaces.push(ReservedCodeSpace {
                    pattern,
                    default_display: part("default-display").map(str::to_string),
                }),
                None => complete = false,
            }
        }
        Self {
            version,
            name,
            language,
            any_case: case_sensitive == Some(false),
            spaces,
            complete,
        }
    }

    /// Reads the reserved code spaces of a CodeSystem resource.
    pub fn from_code_system(code_system: &Value) -> Self {
        let text = |name: &str| {
            code_system
                .get(name)
                .and_then(Value::as_str)
                .map(str::to_string)
        };
        Self::from_parts(
            text("version"),
            text("name").or_else(|| text("url")),
            text("language"),
            code_system.get("caseSensitive").and_then(Value::as_bool),
            code_system.get("extension"),
        )
    }

    /// True when the code system reserves no code space that is in use.
    pub fn is_empty(&self) -> bool {
        self.spaces.is_empty()
    }

    /// How many code spaces are in use.
    pub fn len(&self) -> usize {
        self.spaces.len()
    }

    /// The first reserved code space that holds `code`.
    pub fn space_of(&self, code: &str) -> Option<&ReservedCodeSpace> {
        self.spaces.iter().find(|space| space.holds(code))
    }

    /// For each of `codes`, whether it is in one of the spaces.
    ///
    /// `check` is called before the first code and again after every
    /// [`MATCHES_PER_CHECK`] codes; its error ends the work and is returned.
    /// A caller with many codes passes a check that fails once the request
    /// is no longer waited for, and runs this off the async threads.
    pub fn hold_each<E>(
        &self,
        codes: &[String],
        mut check: impl FnMut() -> Result<(), E>,
    ) -> Result<Vec<bool>, E> {
        let mut held = Vec::with_capacity(codes.len());
        for batch in codes.chunks(MATCHES_PER_CHECK) {
            check()?;
            held.extend(batch.iter().map(|code| self.space_of(code).is_some()));
        }
        Ok(held)
    }
}

/// Compiles a `reservedCodeSpace` pattern into a matcher of the whole code.
/// `None` for a pattern that is not used.
fn compile(pattern: &str, any_case: bool) -> Option<Regex> {
    if pattern.is_empty() || pattern.len() > MAX_PATTERN_LEN {
        return None;
    }
    RegexBuilder::new(&format!("\\A(?:{pattern})\\z"))
        .case_insensitive(any_case)
        .size_limit(PATTERN_SIZE_LIMIT)
        .dfa_size_limit(PATTERN_SIZE_LIMIT)
        .build()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn space(pattern: &str, default_display: Option<&str>) -> Value {
        let mut parts = vec![json!({"url": "reservedCodeSpace", "valueString": pattern})];
        if let Some(display) = default_display {
            parts.push(json!({"url": "default-display", "valueString": display}));
        }
        json!({"url": RESERVED_CODE_SPACE_EXTENSION_URL, "extension": parts})
    }

    fn code_system(extensions: Vec<Value>) -> Value {
        json!({
            "resourceType": "CodeSystem", "url": "http://example.org/cs", "version": "1",
            "name": "Example", "language": "en", "extension": extensions
        })
    }

    #[test]
    fn a_code_must_match_a_pattern_in_full() {
        let spaces = ReservedCodeSpaces::from_code_system(&code_system(vec![
            space("X.+", None),
            space("Z[0-9]|Q", Some("Local Code")),
        ]));
        assert_eq!(spaces.len(), 2);
        assert!(spaces.complete);
        assert_eq!(spaces.version.as_deref(), Some("1"));
        assert_eq!(spaces.name.as_deref(), Some("Example"));
        assert_eq!(spaces.language.as_deref(), Some("en"));
        assert_eq!(spaces.space_of("X99").unwrap().display(), "User-assigned");
        assert_eq!(spaces.space_of("Z1").unwrap().display(), "Local Code");
        // The alternation is one pattern: `Q` is anchored too.
        assert_eq!(spaces.space_of("Q").unwrap().display(), "Local Code");
        for outside in ["X", "AX1", "Z12", "QQ", "x99", "", "Y1"] {
            assert!(spaces.space_of(outside).is_none(), "{outside}");
        }
    }

    #[test]
    fn a_code_system_that_is_not_case_sensitive_matches_in_any_case() {
        let mut resource = code_system(vec![space("X.+", None)]);
        resource["caseSensitive"] = json!(false);
        let spaces = ReservedCodeSpaces::from_code_system(&resource);
        assert!(spaces.any_case);
        assert!(spaces.space_of("x99").is_some());
        resource["caseSensitive"] = json!(true);
        assert!(
            ReservedCodeSpaces::from_code_system(&resource)
                .space_of("x99")
                .is_none()
        );
    }

    #[test]
    fn a_code_system_without_the_extension_reserves_nothing() {
        let spaces = ReservedCodeSpaces::from_code_system(&json!({
            "resourceType": "CodeSystem", "url": "http://example.org/cs",
            "extension": [{"url": "http://example.org/other", "valueString": "X.+"}]
        }));
        assert!(spaces.is_empty());
        assert!(spaces.complete);
        assert_eq!(spaces.name.as_deref(), Some("http://example.org/cs"));
        assert!(ReservedCodeSpaces::default().space_of("X1").is_none());
    }

    #[test]
    fn code_spaces_that_cannot_be_used_are_left_out_and_reported() {
        let long = "a".repeat(MAX_PATTERN_LEN + 1);
        for unusable in ["", "X(", long.as_str(), r"\w{2000}"] {
            let spaces = ReservedCodeSpaces::from_code_system(&code_system(vec![
                space(unusable, None),
                space("Z.+", None),
            ]));
            assert_eq!(spaces.len(), 1, "{unusable:?}");
            assert!(!spaces.complete, "{unusable:?}");
            assert!(spaces.space_of("Z1").is_some());
        }
        // An extension with no pattern at all is one that cannot be used.
        let spaces = ReservedCodeSpaces::from_code_system(&code_system(vec![
            json!({"url": RESERVED_CODE_SPACE_EXTENSION_URL}),
        ]));
        assert!(spaces.is_empty());
        assert!(!spaces.complete);
    }

    #[test]
    fn only_so_many_code_spaces_are_used() {
        let declared: Vec<Value> = (0..MAX_RESERVED_CODE_SPACES + 1)
            .map(|n| space(&format!("S{n}-.+"), None))
            .collect();
        let spaces = ReservedCodeSpaces::from_code_system(&code_system(declared));
        assert_eq!(spaces.len(), MAX_RESERVED_CODE_SPACES);
        assert!(!spaces.complete);
        assert!(spaces.space_of("S15-a").is_some());
        assert!(spaces.space_of("S16-a").is_none());
    }

    #[test]
    fn a_code_past_the_length_limit_is_in_no_space() {
        let spaces = ReservedCodeSpaces::from_code_system(&code_system(vec![space("X.+", None)]));
        assert!(
            spaces
                .space_of(&format!("X{}", "a".repeat(MAX_MATCHED_CODE_LEN - 1)))
                .is_some()
        );
        assert!(
            spaces
                .space_of(&format!("X{}", "a".repeat(MAX_MATCHED_CODE_LEN)))
                .is_none()
        );
    }

    #[test]
    fn an_empty_default_display_is_the_standard_one() {
        let spaces =
            ReservedCodeSpaces::from_code_system(&code_system(vec![space("X.+", Some(""))]));
        assert_eq!(spaces.space_of("X1").unwrap().display(), "User-assigned");
    }

    #[test]
    fn a_list_of_codes_is_given_up_at_the_next_check() {
        let spaces = ReservedCodeSpaces::from_code_system(&code_system(vec![space("X.+", None)]));
        let codes: Vec<String> = (0..100).map(|i| format!("X{i}")).collect();
        // Checked before the first code and after every batch.
        let mut checks = 0;
        let held = spaces
            .hold_each(&codes, || {
                checks += 1;
                Ok::<(), ()>(())
            })
            .unwrap();
        assert_eq!(held, vec![true; 100]);
        assert_eq!(checks, 100usize.div_ceil(MATCHES_PER_CHECK));
        // A check that fails ends the work: no code is matched after it.
        let mut checks = 0;
        let stopped = spaces.hold_each(&codes, || {
            checks += 1;
            if checks > 2 { Err("gone") } else { Ok(()) }
        });
        assert_eq!(stopped, Err("gone"));
        assert_eq!(checks, 3);
        // A check that fails at once matches nothing, even for one code.
        assert!(spaces.hold_each(&codes[..1], || Err::<(), ()>(())).is_err());
        assert_eq!(spaces.hold_each(&[], || Err::<(), ()>(())), Ok(vec![]));
    }

    /// The limits that bound what one match can cost. A change to either is
    /// a change to the worst case of every request that matches codes: see
    /// [`MAX_MATCHED_CODE_LEN`].
    #[test]
    fn the_cost_of_a_match_is_bounded_by_the_length_of_the_code() {
        const {
            assert!(MAX_MATCHED_CODE_LEN <= 128);
            assert!(PATTERN_SIZE_LIMIT <= 1 << 18);
            assert!(MAX_RESERVED_CODE_SPACES <= 16);
        }
        // The pattern that costs most per byte is used, and a code past the
        // limit is not matched against it at all.
        let costly = "[ab]*a[ab]{0,2000}";
        let spaces = ReservedCodeSpaces::from_code_system(&code_system(vec![space(costly, None)]));
        assert!(spaces.complete);
        assert!(spaces.space_of(&"a".repeat(MAX_MATCHED_CODE_LEN)).is_some());
        assert!(
            spaces
                .space_of(&"a".repeat(MAX_MATCHED_CODE_LEN + 1))
                .is_none()
        );
        // One that compiles to more than the limit is not used.
        let huge = "[ab]*a[ab]{0,4000}";
        let spaces = ReservedCodeSpaces::from_code_system(&code_system(vec![space(huge, None)]));
        assert!(!spaces.complete);
        assert!(spaces.is_empty());
    }
}
