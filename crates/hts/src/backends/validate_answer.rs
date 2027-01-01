//! The parts of the `ValueSet/$validate-code` answer that need no database.
//!
//! What a request says about code system versions is compared with the
//! versions there are and with what the value set pins, and the answer is
//! worded, in the same way whatever holds the code systems: SQLite,
//! PostgreSQL, or the request itself ([`super::supplied`]). The caller reads
//! the facts (which versions there are, whether a code is in one of them) and
//! hands them in.

use crate::error::HtsError;
use crate::types::{ExpansionContains, ValidateCodeResponse};

/// A version conflict found before the code itself is looked at: the issues
/// to report, the `url|version` for `x-caused-by-unknown-system`, and the
/// code system version to echo.
pub(crate) type VersionConflict = (
    Vec<crate::types::ValidationIssue>,
    Option<String>,
    Option<String>,
);

/// The versions of `candidates`, lowest first.
fn versions_in_order(candidates: &[(String, Option<String>)]) -> Vec<String> {
    let mut versions: Vec<String> = candidates.iter().filter_map(|(_, v)| v.clone()).collect();
    versions.sort_unstable();
    versions
}

/// Pick the highest-version row that matches `pattern`: each `x` segment is
/// a wildcard, and a shorter pattern matches any version that starts with it.
pub(crate) fn select_version_match(
    candidates: &[(String, Option<String>)],
    pattern: &str,
) -> Option<(String, Option<String>)> {
    let segments: Vec<&str> = pattern.split('.').collect();
    candidates
        .iter()
        .filter(|(_, version)| {
            version.as_deref().is_some_and(|actual| {
                let actual: Vec<&str> = actual.split('.').collect();
                segments.len() <= actual.len()
                    && segments
                        .iter()
                        .zip(&actual)
                        .all(|(p, a)| *p == "x" || p == a)
            })
        })
        .max_by(|a, b| a.1.cmp(&b.1))
        .cloned()
}

/// Format a list of versions as "X", "X or Y", or "X, Y or Z".
pub(crate) fn format_valid_versions_msg(versions: &[String]) -> String {
    match versions {
        [] => String::new(),
        [only] => only.clone(),
        [first, second] => format!("{first} or {second}"),
        _ => {
            let (last, rest) = versions.split_last().unwrap();
            format!("{} or {}", rest.join(", "), last)
        }
    }
}

/// Return `Some(pin)` where `pin` is the version string (or `None` for a
/// versionless include) when `system_url` appears in `compose.include[]`.
/// Returns `None` when the system is not found in any include.
pub(crate) fn vs_pinned_include_version(
    compose_json: &str,
    system_url: &str,
) -> Option<Option<String>> {
    let compose: serde_json::Value = serde_json::from_str(compose_json).ok()?;
    let includes = compose.get("include")?.as_array()?;
    for inc in includes {
        if inc.get("system").and_then(|v| v.as_str()) == Some(system_url) {
            let ver = inc
                .get("version")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            return Some(ver);
        }
    }
    None
}

/// `true` when a `compose.include[]` of `system_url` pins exactly `version`.
pub(crate) fn include_pins_version(
    compose_json: Option<&str>,
    system_url: &str,
    version: &str,
) -> bool {
    compose_json
        .and_then(|compose| vs_all_pinned_include_versions(compose, system_url))
        .is_some_and(|pins| pins.iter().any(|pin| pin.as_deref() == Some(version)))
}

/// Returns *all* `compose.include[].version` entries that target `system_url`.
/// Used to detect the "overload" pattern where one VS includes multiple
/// versions of the same CodeSystem — in that case a request whose version
/// matches *any* included pin is acceptable, not just the first one.
///
/// Returns `Some(vec)` with one entry per matching include (`Some(version)` for
/// pinned includes, `None` for versionless includes). Returns `None` when no
/// include targets the given system at all.
pub(crate) fn vs_all_pinned_include_versions(
    compose_json: &str,
    system_url: &str,
) -> Option<Vec<Option<String>>> {
    let compose: serde_json::Value = serde_json::from_str(compose_json).ok()?;
    let includes = compose.get("include")?.as_array()?;
    let mut hits: Vec<Option<String>> = Vec::new();
    for inc in includes {
        if inc.get("system").and_then(|v| v.as_str()) == Some(system_url) {
            let ver = inc
                .get("version")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            hits.push(ver);
        }
    }
    if hits.is_empty() { None } else { Some(hits) }
}

/// Resolve a version string against a set of `(id, version)` candidate pairs.
/// Returns the matched full version string, or `None` when no candidate matches.
///
/// Rules:
/// - Explicit `.x` wildcards or bare "x" → pattern matching.
/// - Dot-containing versions ("1.0", "1.0.0") → prefix/pattern matching so
///   "1.0" resolves to the best "1.0.x" stored version.
/// - Single-integer versions ("1", "2") with no dot → EXACT match only.
///   These are not resolved via prefix expansion because the IG test fixtures
///   treat bare "1" as a distinct unrecognised version (producing
///   UNKNOWN_CODESYSTEM_VERSION), not as an alias for "1.x.x".
pub(crate) fn resolve_ver_against_candidates(
    candidates: &[(String, Option<String>)],
    ver: &str,
) -> Option<String> {
    // SNOMED CT edition URIs, edition-only URIs and bare release dates.
    if let Some(chosen) = crate::snomed_edition::select(candidates, |(_, v)| v.as_deref(), ver) {
        return chosen.and_then(|(_, v)| v.clone());
    }
    if ver.contains(".x") || ver == "x" || ver.contains('.') {
        // Pattern/prefix matching: "1.0" → highest "1.0.x", "1.x" → highest "1.y.z"
        select_version_match(candidates, ver).and_then(|(_, v)| v)
    } else {
        // Single-segment or non-semver: EXACT match only
        candidates
            .iter()
            .find(|(_, v)| v.as_deref() == Some(ver))
            .and_then(|(_, v)| v.clone())
    }
}

/// Returns true if `version` satisfies the wildcard `pattern`.
/// "1.x" matches "1.0.0", "1.2.0", etc. "1.0.x" matches "1.0.0", "1.0.1".
/// "1.x.x" matches "1.0.0", "1.2.3", etc. (segment-wise: each "x" is any segment).
pub(crate) fn version_satisfies_wildcard(version: &str, pattern: &str) -> bool {
    if pattern == "x" {
        return true;
    }
    // Segment-wise comparison: each pattern segment of "x" matches any version segment.
    // A trailing "x" segment also matches "any number of remaining segments" (greedy).
    let pat_segs: Vec<&str> = pattern.split('.').collect();
    let ver_segs: Vec<&str> = version.split('.').collect();

    // If the pattern ends in "x", it can absorb extra version segments.
    // Otherwise segment counts must match exactly.
    let ends_with_x = pat_segs.last().is_some_and(|s| *s == "x");
    if !ends_with_x && pat_segs.len() != ver_segs.len() {
        return false;
    }
    if ends_with_x && ver_segs.len() < pat_segs.len() - 1 {
        return false;
    }

    for (i, ps) in pat_segs.iter().enumerate() {
        if *ps == "x" {
            // matches any version segment (or "absorbs" trailing if last)
            continue;
        }
        match ver_segs.get(i) {
            Some(vs) if vs == ps => {}
            _ => return false,
        }
    }
    true
}

// Keep all message-format inputs explicit so the IG-fixture text strings are
// composed in one place — splitting into a struct just to placate the lint
// would scatter the format logic across the file.
//
// `is_inactive_in_underlying_cs` is set when the code is NOT in the
// expansion (`found.is_none()`) but IS present in the underlying CodeSystem
// with an inactive status. The IG fixtures (e.g.
// `inactive/validate-inactive-2a`) expect three additional issues in that
// case: a business-rule "...is valid but is not active" error, the
// not-in-vs error, and a code-comment "...has a status of inactive..."
// warning.
//
// `code_unknown_in_cs` is the union signal: true when the code is unknown
// either anywhere in the underlying CS or only at the requested version.
// `code_unknown_at_version_only` is true when the code DOES exist in the CS
// (just not at the caller's pinned version) — in that case the IG fixtures
// (`overload/validate-bad-v1code4`, `validate-bad-v2code3`) still echo
// `system` and `version` (without `display`) so the consumer can see which
// version was actually checked.
#[allow(clippy::too_many_arguments)]
pub(crate) fn finish_validate_code_response(
    found: Option<ExpansionContains>,
    code: &str,
    url: &str,
    expected_display: Option<&str>,
    system_for_msg: Option<&str>,
    is_abstract: bool,
    is_inactive: bool,
    vs_version: Option<&str>,
    is_inactive_in_underlying_cs: bool,
    code_unknown_in_cs: bool,
    code_unknown_at_version_only: bool,
    cs_version_for_msg: Option<&str>,
    req_version_hint: Option<&str>,
    lenient_display: bool,
    // `CodeSystem.content` of the code system the code was looked for in;
    // `None` when that code system is not stored.
    cs_content: Option<&str>,
    cs_display_lookup: Option<&str>,
    normalized_code: Option<&str>,
) -> Result<ValidateCodeResponse, HtsError> {
    let cs_is_fragment = cs_content == Some("fragment");
    let cs_is_stored = cs_content.is_some();
    // When the caller pinned an exact version (req_version_hint) and the
    // code wasn't found, the IG fixtures qualify the code as
    // `system|version#code` so it's clear *which* version's view was checked.
    // Only include the version qualifier when found is None (we're in the
    // not-found branch); on success the version goes into a separate
    // parameter, not into the qualified string.
    let qualifier_version: Option<&str> = if found.is_none() {
        req_version_hint.filter(|v| !v.is_empty() && !v.contains(".x") && *v != "x")
    } else {
        None
    };
    let qualified = match (system_for_msg, qualifier_version) {
        (Some(s), Some(v)) => format!("{s}|{v}#{code}"),
        (Some(s), None) => format!("{s}#{code}"),
        (None, _) => code.to_string(),
    };
    // When the caller provided a display for the code (e.g. Coding.display),
    // the IG fixtures include it in the not-found text as `#code ('Display')`.
    let qualified_with_display = match (system_for_msg, expected_display, qualifier_version) {
        (Some(s), Some(d), Some(v)) => format!("{s}|{v}#{code} ('{d}')"),
        (Some(s), Some(d), None) => format!("{s}#{code} ('{d}')"),
        _ => qualified.clone(),
    };
    let url_with_version = match vs_version {
        Some(v) => format!("{url}|{v}"),
        None => url.to_string(),
    };
    let mut issues: Vec<crate::types::ValidationIssue> = Vec::new();
    match found {
        None => {
            // Fragment short-circuit: when the code is unknown in a CodeSystem
            // whose `content == "fragment"`, the IG `fragment/validation-*-bad-code`
            // fixtures expect ONE warning issue (not the not-in-vs/invalid-code
            // pair), result=true, and the `UNKNOWN_CODE_IN_FRAGMENT` message-id —
            // the missing code might still be valid in a different fragment of
            // the same system.
            if cs_is_fragment && code_unknown_in_cs {
                if let Some(sys) = system_for_msg {
                    let cs_text = match cs_version_for_msg {
                        Some(v) => format!(
                            "Unknown Code '{code}' in the CodeSystem '{sys}' version '{v}' - note that the code system is labeled as a fragment, so the code may be valid in some other fragment"
                        ),
                        None => format!(
                            "Unknown Code '{code}' in the CodeSystem '{sys}' - note that the code system is labeled as a fragment, so the code may be valid in some other fragment"
                        ),
                    };
                    return Ok(ValidateCodeResponse {
                        result: true,
                        message: None,
                        display: None,
                        system: Some(sys.to_string()),
                        cs_version: cs_version_for_msg.map(|s| s.to_string()),
                        inactive: None,
                        issues: vec![crate::types::ValidationIssue {
                            severity: "warning".into(),
                            fhir_code: "code-invalid".into(),
                            tx_code: "invalid-code".into(),
                            text: cs_text,
                            expression: Some("Coding.code".into()),
                            location: Some("Coding.code".into()),
                            message_id: Some("UNKNOWN_CODE_IN_FRAGMENT".into()),
                        }],
                        caused_by_unknown_system: None,
                        concept_status: None,
                        normalized_code: None,
                        unknown_system: None,
                    });
                }
            }
            // The IG validator compares this text with the format
            //   "The provided code 'system#code ('Display')' was not found in the value set 'url'"
            // when the caller provided a display, otherwise without the display.
            let not_in_vs_text = format!(
                "The provided code '{qualified_with_display}' was not found in the value set '{url_with_version}'"
            );
            // Special case: code is valid in the underlying CodeSystem but
            // inactive, and the VS filtered it out (compose.inactive=false
            // or activeOnly=true). The IG expects a business-rule error
            // ("valid but not active"), the not-in-vs error, AND a
            // code-comment warning ("has a status of inactive").
            if is_inactive_in_underlying_cs {
                issues.push(crate::types::ValidationIssue {
                    severity: "error".into(),
                    fhir_code: "business-rule".into(),
                    tx_code: "code-rule".into(),
                    text: format!("The concept '{code}' is valid but is not active"),
                    expression: Some("Coding.code".into()),
                    location: None,
                    message_id: Some("STATUS_CODE_WARNING_CODE".into()),
                });
            }
            issues.push(crate::types::ValidationIssue {
                severity: "error".into(),
                fhir_code: "code-invalid".into(),
                tx_code: "not-in-vs".into(),
                text: not_in_vs_text.clone(),
                expression: Some("Coding.code".into()),
                location: None,
                message_id: Some("None_of_the_provided_codes_are_in_the_value_set_one".into()),
            });
            // Companion issue: when the code isn't in the underlying CodeSystem
            // at all (but the CodeSystem itself IS loaded), the IG fixtures
            // (permutations/bad-coding-*-request) expect a separate
            // `code-invalid` / `invalid-code` issue. Skip when the CodeSystem
            // is itself unknown — the operations layer already adds a
            // `not-found` / `not-found` issue for that case, and double-emitting
            // would inflate the issue count.
            //
            // A code system stored without a version is as much loaded as
            // one with: the issue then names no version (#4131).
            if code_unknown_in_cs && (cs_version_for_msg.is_some() || cs_is_stored) {
                if let Some(sys) = system_for_msg {
                    let (cs_text, message_id) = match cs_version_for_msg {
                        Some(v) => (
                            format!(
                                "Unknown code '{code}' in the CodeSystem '{sys}' version '{v}'"
                            ),
                            "Unknown_Code_in_Version",
                        ),
                        None => (
                            format!("Unknown code '{code}' in the CodeSystem '{sys}'"),
                            "Unknown_Code_in",
                        ),
                    };
                    issues.push(crate::types::ValidationIssue {
                        severity: "error".into(),
                        fhir_code: "code-invalid".into(),
                        tx_code: "invalid-code".into(),
                        text: cs_text,
                        expression: Some("Coding.code".into()),
                        location: None,
                        message_id: Some(message_id.into()),
                    });
                }
            }
            if is_inactive_in_underlying_cs {
                issues.push(crate::types::ValidationIssue {
                    severity: "warning".into(),
                    fhir_code: "business-rule".into(),
                    tx_code: "code-comment".into(),
                    text: format!(
                        "The concept '{code}' has a status of inactive and its use should be reviewed"
                    ),
                    // code-comment requires both location[] and expression[]
                    expression: Some("Coding".into()),
                    location: Some("Coding".into()),
                    message_id: Some("INACTIVE_CONCEPT_FOUND".into()),
                });
            }
            // Compose the message text from issues sorted alphabetically,
            // joined with `; ` — matches the IG fixture's `message` parameter.
            let mut texts: Vec<&str> = issues.iter().map(|i| i.text.as_str()).collect();
            texts.sort();
            let message = texts.join("; ");
            // When the code exists in the underlying CS (just excluded from
            // this VS), echo display/system/version so the IG fixtures can
            // show which code was checked.
            //
            // Special case: when the code is missing from the CS *only* at
            // the requested version (overload pattern — code4 at v1, code3
            // at v2), still echo system + version (without display) so the
            // consumer can see which version was actually checked. This
            // matches the IG `overload/validate-bad-v1code4` / `validate-bad-v2code3`
            // fixtures.
            //
            // When the caller didn't supply a display but the CS does carry
            // one for this (system, code, version), echo the looked-up CS
            // display — IG `overload/validate-bad-enum-code1` etc. expect
            // it in the response even when the code is *not* in this VS.
            let (echo_display, echo_system) = if !code_unknown_in_cs {
                let disp = expected_display
                    .map(str::to_string)
                    .or_else(|| cs_display_lookup.map(str::to_string));
                (disp, system_for_msg.map(str::to_string))
            } else if code_unknown_at_version_only {
                (None, system_for_msg.map(str::to_string))
            } else {
                (None, None)
            };
            Ok(ValidateCodeResponse {
                result: false,
                message: Some(message),
                display: echo_display,
                system: echo_system,
                cs_version: if !code_unknown_in_cs || code_unknown_at_version_only {
                    cs_version_for_msg.map(|s| s.to_string())
                } else {
                    None
                },
                inactive: if is_inactive_in_underlying_cs {
                    Some(true)
                } else {
                    None
                },
                issues,
                caused_by_unknown_system: None,
                concept_status: None,
                normalized_code: None,
                unknown_system: None,
            })
        }
        Some(concept) => {
            // Abstract / notSelectable concepts are present in the VS but
            // cannot be selected by users — reject with the IG wording.
            // The IG fixtures expect TWO issues here: a `business-rule` /
            // `code-rule` for the abstract violation, and a `code-invalid` /
            // `not-in-vs` because the abstract code is excluded from the
            // selectable set.
            if is_abstract {
                let abstract_text =
                    format!("Code '{qualified}' is abstract, and not allowed in this context");
                let not_in_vs_text = format!(
                    "The provided code '{qualified}' was not found in the value set '{url_with_version}'"
                );
                issues.push(crate::types::ValidationIssue {
                    severity: "error".into(),
                    fhir_code: "business-rule".into(),
                    tx_code: "code-rule".into(),
                    text: abstract_text.clone(),
                    expression: Some("Coding.code".into()),
                    location: None,
                    message_id: Some("ABSTRACT_CODE_NOT_ALLOWED".into()),
                });
                issues.push(crate::types::ValidationIssue {
                    severity: "error".into(),
                    fhir_code: "code-invalid".into(),
                    tx_code: "not-in-vs".into(),
                    text: not_in_vs_text,
                    expression: Some("Coding.code".into()),
                    location: None,
                    message_id: Some("None_of_the_provided_codes_are_in_the_value_set_one".into()),
                });
                return Ok(ValidateCodeResponse {
                    result: false,
                    message: Some(abstract_text),
                    display: concept.display,
                    system: None,
                    cs_version: concept
                        .version
                        .or_else(|| cs_version_for_msg.map(|s| s.to_string())),
                    inactive: None,
                    issues,
                    caused_by_unknown_system: None,
                    concept_status: None,
                    normalized_code: None,
                    unknown_system: None,
                });
            }
            // Inactive: the IG fixtures expect a warning-severity
            // `business-rule` / `code-comment` issue ("...has a status of
            // inactive and its use should be reviewed"). Emitted for every
            // inactive match — even when validation otherwise succeeds —
            // because that's what the validator-and-fixtures contract is.
            if is_inactive {
                issues.push(crate::types::ValidationIssue {
                    severity: "warning".into(),
                    fhir_code: "business-rule".into(),
                    tx_code: "code-comment".into(),
                    text: format!(
                        "The concept '{code}' has a status of inactive and its use should be reviewed"
                    ),
                    // code-comment requires both location[] and expression[]
                    expression: Some("Coding".into()),
                    location: Some("Coding".into()),
                    message_id: Some("INACTIVE_CONCEPT_FOUND".into()),
                });
            }
            // Case-insensitive match: emit a `CODE_CASE_DIFFERENCE` informational
            // issue when the caller's code differs from the canonical code only
            // by case, and the underlying CodeSystem is `caseSensitive: false`.
            // Matches the IG `case/case-coding-insensitive-code1-{2,3}` fixtures.
            if let Some(canonical) = normalized_code {
                // The version the answer names for the code system: the one
                // asked for, else the one the concept was found in.
                let version_validated = req_version_hint
                    .filter(|v| !v.is_empty() && !v.contains(".x") && *v != "x")
                    .or(concept.version.as_deref())
                    .or(cs_version_for_msg);
                let cs_qualifier: String = match (system_for_msg, version_validated) {
                    (Some(s), Some(v)) => format!("{s}|{v}"),
                    (Some(s), None) => s.to_string(),
                    _ => String::new(),
                };
                let text = format!(
                    "The code '{code}' differs from the correct code '{canonical}' by case. Although the code system '{cs_qualifier}' is case insensitive, implementers are strongly encouraged to use the correct case anyway"
                );
                issues.push(crate::types::ValidationIssue {
                    severity: "information".into(),
                    fhir_code: "business-rule".into(),
                    tx_code: "code-rule".into(),
                    text,
                    expression: Some("Coding.code".into()),
                    location: Some("Coding.code".into()),
                    message_id: Some("CODE_CASE_DIFFERENCE".into()),
                });
            }
            let mut display_message: Option<String> = None;
            if let Some(expected) = expected_display {
                if let Some(actual) = concept.display.as_deref() {
                    if !actual.eq_ignore_ascii_case(expected) {
                        // IG canonical format (matches messages-tx.fhir.org.json):
                        //   "Wrong Display Name 'X' for system#code. Valid
                        //    display is 'Y' (en) (for the language(s) '--')"
                        // The trailing "(en) (for the language(s) '--')" is
                        // boilerplate the IG fixtures always include — no
                        // language negotiation is performed here, so the
                        // suffix is literal.
                        let qualified = match system_for_msg {
                            Some(s) => format!("{s}#{code}"),
                            None => code.to_string(),
                        };
                        let text = format!(
                            "Wrong Display Name '{expected}' for {qualified}. Valid display is '{actual}' (en) (for the language(s) '--')"
                        );
                        display_message = Some(text.clone());
                        // With lenient-display-validation the mismatch is a
                        // warning (result stays true); without it it's an
                        // error that flips result to false.
                        issues.push(crate::types::ValidationIssue {
                            severity: if lenient_display { "warning" } else { "error" }.into(),
                            fhir_code: "invalid".into(),
                            tx_code: "invalid-display".into(),
                            text,
                            expression: Some("Coding.display".into()),
                            location: None,
                            message_id: Some(
                                "Display_Name_for__should_be_one_of__instead_of".into(),
                            ),
                        });
                    }
                }
            }
            // Result is false iff there's at least one error-severity issue.
            // Display mismatch is a warning so it does not flip result; the
            // legacy `display_message` is preserved on `message` for the
            // single-issue fallback path.
            let has_error = issues.iter().any(|i| i.severity == "error");
            let message = if !issues.is_empty() {
                let mut sorted: Vec<&str> = issues.iter().map(|i| i.text.as_str()).collect();
                sorted.sort();
                Some(sorted.join("; "))
            } else {
                display_message
            };
            // cs_version priority for the success path:
            //   1. The caller's explicit (non-wildcard) request version, when
            //      supplied — this is what the response should echo back.
            //   2. The matched concept's version (from the expansion, which
            //      may have used a different CS row when the include is a
            //      wildcard like `1.x.x`).
            //   3. The latest stored CS version, as a final fallback.
            //
            // The IG `version/coding-v10-vs1w` fixture pins request_version=1.0.0
            // against a wildcard VS include (`1.x.x`); without this prefer-req
            // ordering the echoed `version` would be 1.2.0 (the latest match
            // for the wildcard) instead of 1.0.0.
            let req_version_owned = req_version_hint
                .filter(|v| !v.is_empty() && !v.contains(".x") && *v != "x")
                .map(|s| s.to_string());
            let cs_version = req_version_owned
                .or_else(|| concept.version.clone())
                .or_else(|| cs_version_for_msg.map(|s| s.to_string()));
            Ok(ValidateCodeResponse {
                result: !has_error,
                message,
                display: concept.display,
                system: Some(concept.system),
                cs_version,
                inactive: if is_inactive { Some(true) } else { None },
                issues,
                caused_by_unknown_system: None,
                concept_status: None,
                normalized_code: normalized_code.map(|s| s.to_string()),
                unknown_system: None,
            })
        }
    }
}

/// Check whether `req_ver` (caller-supplied CS version) conflicts with the
/// versions there are or with what is pinned in the VS compose.
///
/// `candidates` are the `(id, version)` rows of the code system in precedence
/// order, so the first entry is the one an unversioned reference resolves to,
/// not merely the one with the highest version string: the reported version
/// must name the one validation actually ran against.
///
/// Returns `Some((issues, caused_by, echo_version))` when a mismatch is detected:
/// - issues: validation issues to report
/// - caused_by: `Some(url|ver)` canonical for the `x-caused-by-unknown-system`
///   parameter (only when the requested version is missing from the DB).
/// - echo_version: the CS version to echo in the response `version` parameter.
///
/// Returns `None` when there is no mismatch (caller should proceed normally).
pub(crate) fn cs_version_mismatch(
    candidates: &[(String, Option<String>)],
    system_url: &str,
    req_ver: &str,
    compose_json: Option<&str>,
    vs_version: Option<&str>,
    version_loc: &str,
    system_loc: &str,
) -> Option<VersionConflict> {
    if candidates.is_empty() {
        return None; // no such code system — handled by the not-found path elsewhere
    }

    // Resolve req_ver (handles short-forms like "1.0" → "1.0.0")
    let resolved_req = resolve_ver_against_candidates(candidates, req_ver);

    // Parse compose to find include pin for this system. A VS may pin the
    // same system to multiple versions (the "overload" pattern). When the
    // requested version matches *any* of those pins, there is no mismatch.
    let all_include_pins: Option<Vec<Option<String>>> =
        compose_json.and_then(|cj| vs_all_pinned_include_versions(cj, system_url));
    let include_pin: Option<Option<String>> =
        compose_json.and_then(|cj| vs_pinned_include_version(cj, system_url));

    // Highest stored version (for use in warning text when req_ver is missing)
    let actual_ver: Option<String> = candidates.iter().find_map(|(_, v)| v.clone());

    if resolved_req.is_none() {
        // req_ver does not match any stored CS version → UNKNOWN_CODESYSTEM_VERSION
        let all_versions = versions_in_order(candidates);
        let valid_str = format_valid_versions_msg(&all_versions);
        let error_text = format!(
            "A definition for CodeSystem '{system_url}' version '{req_ver}' could not be found, \
             so the code cannot be validated. Valid versions: {valid_str}"
        );

        // Optionally supplement with a VALUESET_VALUE_MISMATCH when a VS include
        // provides context about which version was expected.
        // - VS pins a specific (known) version that differs → VALUESET_VALUE_MISMATCH (error)
        // - VS is versionless (effective = latest) and latest differs → VALUESET_VALUE_MISMATCH_DEFAULT (warning)
        // - No VS context → no supplement
        let extra: Option<(String, &str, &str)> = match include_pin.as_ref() {
            Some(Some(inc_ver)) => Some((
                format!(
                    "The code system '{system_url}' version '{inc_ver}' in the ValueSet include \
                     is different to the one in the value ('{req_ver}')"
                ),
                "VALUESET_VALUE_MISMATCH",
                "error",
            )),
            Some(None) => {
                let latest = actual_ver.as_deref().unwrap_or(req_ver);
                Some((
                    format!(
                        "The code system '{system_url}' version '{latest}' for the versionless \
                         include in the ValueSet include is different to the one in the value ('{req_ver}')"
                    ),
                    "VALUESET_VALUE_MISMATCH_DEFAULT",
                    "warning",
                ))
            }
            // No VS context — just UNKNOWN_CODESYSTEM_VERSION, no mismatch supplement.
            None => None,
        };

        // Echo version: use the VS-pinned resolved version when available,
        // otherwise use the highest stored version.
        let echo_version: Option<String> = match include_pin.as_ref() {
            Some(Some(inc_ver)) => {
                resolve_ver_against_candidates(candidates, inc_ver).or_else(|| actual_ver.clone())
            }
            _ => actual_ver.clone(),
        };

        let unknown_issue = crate::types::ValidationIssue {
            severity: "error".into(),
            fhir_code: "not-found".into(),
            tx_code: "not-found".into(),
            text: error_text,
            expression: Some(system_loc.into()),
            location: Some(system_loc.into()),
            message_id: Some("UNKNOWN_CODESYSTEM_VERSION".into()),
        };
        // Order: VALUESET_VALUE_MISMATCH (error) before UNKNOWN when present as error;
        //        UNKNOWN before VALUESET_VALUE_MISMATCH_DEFAULT (warning).
        let issues = match extra {
            Some((mismatch_text, mismatch_id, "error")) => {
                vec![
                    crate::types::ValidationIssue {
                        severity: "error".into(),
                        fhir_code: "invalid".into(),
                        tx_code: "vs-invalid".into(),
                        text: mismatch_text,
                        expression: Some(version_loc.into()),
                        location: Some(version_loc.into()),
                        message_id: Some(mismatch_id.into()),
                    },
                    unknown_issue,
                ]
            }
            Some((warn_text, warn_id, warn_sev)) => {
                vec![
                    unknown_issue,
                    crate::types::ValidationIssue {
                        severity: warn_sev.into(),
                        fhir_code: "invalid".into(),
                        tx_code: "vs-invalid".into(),
                        text: warn_text,
                        expression: Some(version_loc.into()),
                        location: Some(version_loc.into()),
                        message_id: Some(warn_id.into()),
                    },
                ]
            }
            None => vec![unknown_issue],
        };
        let caused_by = Some(format!("{system_url}|{req_ver}"));
        return Some((issues, caused_by, echo_version));
    }

    let req_full = resolved_req.as_deref().unwrap_or(req_ver);

    // "Overload" pattern: when the VS pins the same system to multiple
    // versions, accept the request if it matches *any* of those pins. Without
    // this short-circuit, the legacy single-pin code below picks the first
    // include and emits a spurious VALUESET_VALUE_MISMATCH for callers whose
    // version matches a later include.
    if let Some(pins) = all_include_pins.as_ref() {
        if pins.len() > 1 {
            let any_match = pins.iter().any(|p| match p {
                Some(v) if v.contains(".x") || v == "x" => version_satisfies_wildcard(req_full, v),
                Some(v) => resolve_ver_against_candidates(candidates, v)
                    .map(|rv| rv == req_full)
                    .unwrap_or_else(|| v == req_full),
                // Versionless include: the effective version is the latest
                // stored, which we'll have already accepted as `req_full`
                // when it matches; otherwise flag below.
                None => actual_ver.as_deref() == Some(req_full),
            });
            if any_match {
                return None;
            }
        }
    }

    // req_ver exists in the CS. Check if the VS include pins a conflicting version.
    match include_pin {
        Some(Some(ref inc_ver)) => {
            // When inc_ver is a wildcard pattern (e.g. "1.x"), check whether
            // req_full satisfies it. If so, no mismatch — "1.0.0" matches "1.x".
            if inc_ver.contains(".x") || inc_ver.as_str() == "x" {
                if version_satisfies_wildcard(req_full, inc_ver.as_str()) {
                    return None;
                }
            }

            let resolved_inc = resolve_ver_against_candidates(candidates, inc_ver);
            let inc_full = resolved_inc.as_deref().unwrap_or(inc_ver.as_str());
            if inc_full != req_full {
                let mismatch_text = format!(
                    "The code system '{system_url}' version '{inc_full}' in the ValueSet include \
                     is different to the one in the value ('{req_full}')"
                );
                // When the VS pin itself doesn't exist in the DB, add UNKNOWN for
                // the pin version (e.g. VS include has version "1" but only "1.0.0"
                // and "1.2.0" are stored).
                if resolved_inc.is_none() {
                    let all_versions = versions_in_order(candidates);
                    let valid_str = format_valid_versions_msg(&all_versions);
                    let unknown_text = format!(
                        "A definition for CodeSystem '{system_url}' version '{inc_ver}' could not \
                         be found, so the code cannot be validated. Valid versions: {valid_str}"
                    );
                    let issues = vec![
                        crate::types::ValidationIssue {
                            severity: "error".into(),
                            fhir_code: "invalid".into(),
                            tx_code: "vs-invalid".into(),
                            text: mismatch_text,
                            expression: Some(version_loc.into()),
                            location: Some(version_loc.into()),
                            message_id: Some("VALUESET_VALUE_MISMATCH".into()),
                        },
                        crate::types::ValidationIssue {
                            severity: "error".into(),
                            fhir_code: "not-found".into(),
                            tx_code: "not-found".into(),
                            text: unknown_text,
                            expression: Some(system_loc.into()),
                            location: Some(system_loc.into()),
                            message_id: Some("UNKNOWN_CODESYSTEM_VERSION".into()),
                        },
                    ];
                    let caused_by = Some(format!("{system_url}|{inc_ver}"));
                    // Echo req_full (the code's existing version) when pin doesn't exist.
                    return Some((issues, caused_by, Some(req_full.to_string())));
                }
                // Both versions exist but differ → VALUESET_VALUE_MISMATCH only.
                let issues = vec![crate::types::ValidationIssue {
                    severity: "error".into(),
                    fhir_code: "invalid".into(),
                    tx_code: "vs-invalid".into(),
                    text: mismatch_text,
                    expression: Some(version_loc.into()),
                    location: Some(version_loc.into()),
                    message_id: Some("VALUESET_VALUE_MISMATCH".into()),
                }];
                // Echo inc_full (the VS-pinned version), not the requested version.
                return Some((issues, None, Some(inc_full.to_string())));
            }
        }
        Some(None) => {
            // Versionless VS include: the effective CS version is the latest stored.
            // When the caller requested a different (but existing) version, emit
            // VALUESET_VALUE_MISMATCH (error) — same form as a pinned-version conflict.
            //
            // Exception: when the VS itself carries a wildcard version (e.g. "1.x")
            // and req_full satisfies it (e.g. "1.0.0" satisfies "1.x"), no mismatch.
            if let Some(vs_ver) = vs_version {
                if (vs_ver.contains(".x") || vs_ver == "x")
                    && version_satisfies_wildcard(req_full, vs_ver)
                {
                    return None;
                }
            }
            let latest = actual_ver.as_deref().unwrap_or(req_ver);
            if latest != req_full {
                let mismatch_text = format!(
                    "The code system '{system_url}' version '{latest}' in the ValueSet include \
                     is different to the one in the value ('{req_full}')"
                );
                let issues = vec![crate::types::ValidationIssue {
                    severity: "error".into(),
                    fhir_code: "invalid".into(),
                    tx_code: "vs-invalid".into(),
                    text: mismatch_text,
                    expression: Some(version_loc.into()),
                    location: Some(version_loc.into()),
                    message_id: Some("VALUESET_VALUE_MISMATCH".into()),
                }];
                // Echo the stored version (latest), not the requested version.
                return Some((issues, None, actual_ver.clone()));
            }
        }
        None => {} // No VS context — req_ver was found, no mismatch to report.
    }

    None // No mismatch detected
}

/// When the caller provides **no** version, the versions of `system_url` the
/// value set pins and that have to be checked with [`unknown_vs_pins`].
///
/// The clauses of a compose are a union, so a code another clause selects
/// (`found`) is in the value set whatever the unreadable clause would have
/// said, and there is nothing to check.
///
/// `unknown_pins` are the `system|version` pairs the walk over the compose
/// met, imports included. When the walk did not run, the first clause of the
/// compose that names the system is checked instead.
pub(crate) fn vs_pins_to_check(
    system_url: &str,
    compose_json: Option<&str>,
    unknown_pins: &[String],
    found: bool,
) -> Vec<String> {
    let versions: Vec<String> = unknown_pins
        .iter()
        .filter_map(|canonical| canonical.rsplit_once('|'))
        .filter(|(system, _)| *system == system_url)
        .map(|(_, version)| version.to_string())
        .collect();
    if versions.is_empty() {
        // Only when the include has an explicit version.
        return compose_json
            .and_then(|cj| vs_pinned_include_version(cj, system_url))
            .flatten()
            .into_iter()
            .collect();
    }
    if found { Vec::new() } else { versions }
}

/// `true` when the includes of `compose` that pin one of `versions` of
/// `system_url` all list the codes they take, and none of them lists `code`.
/// Whatever those versions hold, such an include does not select the code,
/// so the unknown versions are not why it is not in the value set
/// (`validation/validation-include-unknown-twice-bad`). `false` when the
/// compose cannot be read, or an include of those versions filters, takes
/// all of the code system or imports a value set.
pub(crate) fn unknown_pins_list_other_codes(
    compose: &serde_json::Value,
    system_url: &str,
    versions: &[String],
    code: &str,
) -> bool {
    let Some(includes) = compose.get("include").and_then(|v| v.as_array()) else {
        return false;
    };
    let mut pinned = includes
        .iter()
        .filter(|inc| inc.get("system").and_then(|v| v.as_str()) == Some(system_url))
        .filter(|inc| {
            inc.get("version")
                .and_then(|v| v.as_str())
                .is_some_and(|version| versions.iter().any(|v| v == version))
        })
        .peekable();
    if pinned.peek().is_none() {
        // The pins come from a value set it imports.
        return false;
    }
    pinned.all(|inc| {
        let lists_only = inc.get("filter").is_none()
            && inc.get("valueSet").is_none()
            && inc.get("concept").and_then(|c| c.as_array()).is_some();
        lists_only
            && !inc["concept"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|c| c.get("code").and_then(|v| v.as_str()) == Some(code))
    })
}

/// Report the pins of [`unknown_pins_list_other_codes`] on the answer for a
/// code that is not in the value set: `UNKNOWN_CODESYSTEM_VERSION`, once for
/// each version, after the issues of the miss, and `x-unknown-system` in
/// place of `x-caused-by-unknown-system`. No code system version was used for
/// those clauses, so the answer names none.
pub(crate) fn report_unknown_pins_beside(
    response: &mut crate::types::ValidateCodeResponse,
    (issues, caused_by, _): VersionConflict,
) {
    response.issues.extend(issues);
    response.unknown_system = caused_by;
    response.cs_version = None;
    let mut texts: Vec<&str> = response
        .issues
        .iter()
        .filter(|i| i.severity == "error")
        .map(|i| i.text.as_str())
        .collect();
    texts.sort_unstable();
    response.message = Some(texts.join("; "));
}

/// The answer when the value set pins a version of `system_url` that is not
/// among `candidates`: whether the code is in the value set cannot be said.
/// `UNKNOWN_CODESYSTEM_VERSION`, once for each version and not once for each
/// clause, with the first as `x-caused-by-unknown-system`.
///
/// A code the code system does not have at all is reported too, in front:
/// the caller adds [`crate::backends::unknown_code_issue`] for it.
///
/// Returns `None` when there is no issue.
pub(crate) fn unknown_vs_pins(
    candidates: &[(String, Option<String>)],
    system_url: &str,
    mut versions: Vec<String>,
    system_loc: &str,
) -> Option<VersionConflict> {
    if candidates.is_empty() {
        return None;
    }

    // A pin that resolves to a stored version is no issue.
    versions.retain(|version| resolve_ver_against_candidates(candidates, version).is_none());
    let first = versions.first()?.clone();

    let valid_str = format_valid_versions_msg(&versions_in_order(candidates));
    let issues: Vec<crate::types::ValidationIssue> = versions
        .iter()
        .map(|version| crate::types::ValidationIssue {
            severity: "error".into(),
            fhir_code: "not-found".into(),
            tx_code: "not-found".into(),
            text: format!(
                "A definition for CodeSystem '{system_url}' version '{version}' could not be \
                 found, so the code cannot be validated. Valid versions: {valid_str}"
            ),
            expression: Some(system_loc.into()),
            location: Some(system_loc.into()),
            message_id: Some("UNKNOWN_CODESYSTEM_VERSION".into()),
        })
        .collect();
    // The version shown when the pin doesn't exist: the default one.
    let echo_version = candidates.iter().find_map(|(_, v)| v.clone());
    let caused_by = Some(format!("{system_url}|{first}"));
    Some((issues, caused_by, echo_version))
}
