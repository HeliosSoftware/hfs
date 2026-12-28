//! Codes a ValueSet definition refers to that its code system does not have.
//!
//! A `compose.include` can list a code (`concept[].code`), or select by the
//! hierarchy below or above a code (`is-a`, `is-not-a`, `descendent-of`,
//! `child-of`, `generalizes`, `descendent-leaf` on `concept`), that the code
//! system does not define. Such a value set is not valid, but it is still
//! expanded: the code contributes nothing, and the expansion says so in an
//! `expansion-issue`. `ValueSet/$validate-code` says so when it is why a code
//! is not in the value set.
//!
//! The check costs statements, so it is lazy and bounded: a code the caller
//! already knows to be in the code system is not looked up, at most
//! [`MAX_CHECKED_SYSTEMS`] code system versions and [`MAX_CHECKED_CODES`]
//! codes are looked at, and it stops after [`MAX_REPORTED_CODES`] findings.
//! The codes of a code system are looked up together, in whatever case they
//! are written when the code system is not case sensitive; only a code that
//! lookup does not find is confirmed on its own, and at most
//! [`MAX_CONFIRMED_CODES`] are.
//!
//! A code in a code space the code system reserves
//! (`codesystem-reservedCodeSpace`) is not unknown: a value set may list it.

use std::collections::HashMap;

use helios_persistence::tenant::TenantContext;
use regex::Regex;
use serde_json::Value;

use crate::backends::regex_filter;
use crate::traits::{CodeSystemOperations, TerminologyBackend};
use crate::types::{ResourceSearchQuery, ValidateCodeRequest};

/// Most `system|version` pairs of one ValueSet whose codes are looked up.
pub(super) const MAX_CHECKED_SYSTEMS: usize = 16;
/// Most codes of one ValueSet that are looked up.
pub(super) const MAX_CHECKED_CODES: usize = 5_000;
/// Most unknown codes reported for one ValueSet.
pub(super) const MAX_REPORTED_CODES: usize = 10;
/// Most codes of one ValueSet that are confirmed one by one, with a
/// `CodeSystem/$validate-code` each, because the store does not list them.
/// When that many have been confirmed the check ends: what it found so far
/// is reported, and the rest of the definition is not looked at.
pub(super) const MAX_CONFIRMED_CODES: usize = 20;

/// Most reserved code spaces of one code system that are honoured; a code
/// system with more is not checked.
const MAX_RESERVED_CODE_SPACES: usize = 16;

const RESERVED_CODE_SPACE: &str =
    "http://hl7.org/fhir/StructureDefinition/codesystem-reservedCodeSpace";

/// Where the definition refers to the code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reference {
    /// `compose.include[].concept[].code`.
    Listed,
    /// The `value` of a hierarchy filter.
    Filter,
}

/// A code the definition refers to that the code system does not have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct UnknownCode {
    pub reference: Reference,
    pub system: String,
    /// The version of the code system that was looked at, when one is known.
    pub version: Option<String>,
    pub code: String,
}

impl UnknownCode {
    fn code_system(&self) -> String {
        match self.version.as_deref() {
            Some(version) => format!("{}|{version}", self.system),
            None => self.system.clone(),
        }
    }

    /// The message id of the warning in an expansion.
    pub(super) fn expansion_message_id(&self) -> &'static str {
        match self.reference {
            Reference::Listed => "VALUESET_EXPANSION_INCLUDE_UNKNOWN_CODE",
            Reference::Filter => "VALUESET_EXPANSION_FILTER_UNKNOWN_CODE",
        }
    }

    /// What is wrong with the definition, as a clause.
    pub(super) fn describe(&self) -> String {
        let code_system = self.code_system();
        match self.reference {
            Reference::Listed => format!(
                "it includes the code '{}', which is not in the code system '{code_system}'",
                self.code
            ),
            Reference::Filter => format!(
                "it has a filter on the code '{}', which is not in the code system '{code_system}'",
                self.code
            ),
        }
    }

    /// The text of the warning in an expansion.
    pub(super) fn expansion_text(&self) -> String {
        let code_system = self.code_system();
        match self.reference {
            Reference::Listed => format!(
                "The code '{}' is not in the code system '{code_system}', so the include that \
                 lists it adds nothing for it",
                self.code
            ),
            Reference::Filter => format!(
                "The code '{}' is not in the code system '{code_system}', so the filter that \
                 refers to it selects nothing",
                self.code
            ),
        }
    }
}

fn is_hierarchy_filter(filter: &Value) -> bool {
    let text = |name: &str| filter.get(name).and_then(Value::as_str).unwrap_or_default();
    matches!(text("property"), "concept" | "code")
        && matches!(
            text("op"),
            "is-a" | "is-not-a" | "descendent-of" | "child-of" | "generalizes" | "descendent-leaf"
        )
}

/// The codes `compose.include` of `value_set` refers to, grouped by the code
/// system and the version the include names: `(reference, code)`.
type Referenced<'a> = Vec<((&'a str, Option<&'a str>), Vec<(Reference, &'a str)>)>;

fn referenced_codes<'a>(value_set: &'a Value, only_system: Option<&str>) -> Referenced<'a> {
    let mut groups: Referenced<'a> = Vec::new();
    let includes = value_set
        .pointer("/compose/include")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    for include in includes {
        let Some(system) = include.get("system").and_then(Value::as_str) else {
            continue;
        };
        if only_system.is_some_and(|only| only != system) {
            continue;
        }
        let version = include.get("version").and_then(Value::as_str);
        let listed = include
            .get("concept")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|concept| concept.get("code").and_then(Value::as_str))
            .map(|code| (Reference::Listed, code));
        let filtered = include
            .get("filter")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|filter| is_hierarchy_filter(filter))
            .filter_map(|filter| filter.get("value").and_then(Value::as_str))
            .filter(|value| !value.is_empty())
            .map(|code| (Reference::Filter, code));
        let codes: Vec<(Reference, &str)> = listed.chain(filtered).collect();
        if codes.is_empty() {
            continue;
        }
        match groups.iter_mut().find(|(key, _)| *key == (system, version)) {
            Some((_, group)) => group.extend(codes),
            None => groups.push(((system, version), codes)),
        }
    }
    groups
}

/// The code spaces the code system reserves for codes it does not define
/// (`codesystem-reservedCodeSpace`), as patterns a whole code matches.
///
/// A value set may list a code in one: it is a member, not an unknown code.
/// `None` when the code system cannot be read or a pattern cannot be used,
/// in which case nothing can be said about its codes.
async fn reserved_code_spaces<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    system: &str,
    version: Option<&str>,
) -> Option<Vec<Regex>> {
    let code_system = CodeSystemOperations::search(
        backend,
        ctx,
        ResourceSearchQuery {
            url: Some(system.to_string()),
            version: version.map(str::to_string),
            count: Some(1),
            ..Default::default()
        },
    )
    .await
    .ok()?
    .pop()?;
    reserved_code_space_patterns(&code_system)
}

fn reserved_code_space_patterns(code_system: &Value) -> Option<Vec<Regex>> {
    let patterns: Vec<&str> = code_system
        .get("extension")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|extension| {
            extension.get("url").and_then(Value::as_str) == Some(RESERVED_CODE_SPACE)
        })
        .filter_map(|extension| {
            extension
                .get("extension")?
                .as_array()?
                .iter()
                .find(|part| part.get("url").and_then(Value::as_str) == Some("reservedCodeSpace"))?
                .get("valueString")?
                .as_str()
        })
        .collect();
    if patterns.len() > MAX_RESERVED_CODE_SPACES {
        return None;
    }
    patterns
        .into_iter()
        .map(|pattern| regex_filter::compile(pattern).ok())
        .collect()
}

/// The codes the definition of `value_set` refers to that their code system
/// does not have.
///
/// `versions` gives the version in use of a code system an include does not
/// pin. `known(system, code)` says that the caller has already seen the code
/// in the code system (it is in the expansion), which saves the lookup.
/// `only_system` restricts the check to the includes of one code system.
///
/// A code system that is not stored, or whose content is not `complete`,
/// cannot show a code to be unknown and is skipped. A code the store does
/// not list, in any case where the code system is not case sensitive, is
/// confirmed with `CodeSystem/$validate-code`, which knows about grammars;
/// at most [`MAX_CONFIRMED_CODES`] codes are, and then the check ends.
/// Storage errors end the check without findings: it adds a warning to an
/// answer, and is no reason to fail it.
pub(super) async fn unknown_codes<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    value_set: &Value,
    versions: &HashMap<String, String>,
    only_system: Option<&str>,
    known: impl Fn(&str, &str) -> bool,
) -> Vec<UnknownCode> {
    let mut found: Vec<UnknownCode> = Vec::new();
    let mut budget = MAX_CHECKED_CODES;
    let mut confirmations = MAX_CONFIRMED_CODES;
    for ((system, pinned), codes) in referenced_codes(value_set, only_system)
        .into_iter()
        .take(MAX_CHECKED_SYSTEMS)
    {
        let mut unseen: Vec<(Reference, &str)> = Vec::new();
        for (reference, code) in codes {
            if !known(system, code) && !unseen.iter().any(|(_, seen)| *seen == code) {
                unseen.push((reference, code));
            }
        }
        unseen.truncate(budget);
        budget -= unseen.len();
        if unseen.is_empty() {
            continue;
        }
        let version = pinned
            .map(str::to_string)
            .or_else(|| versions.get(system).cloned());
        let asked: Vec<String> = unseen.iter().map(|(_, code)| (*code).to_string()).collect();
        let Ok(present) = backend
            .concept_codes_present(ctx, system, version.as_deref(), &asked)
            .await
        else {
            return found;
        };
        if !present.system_known || present.content.as_deref().unwrap_or("complete") != "complete" {
            continue;
        }
        // Looked up once, when the store first lacks a code.
        let mut reserved: Option<Vec<Regex>> = None;
        for (reference, code) in unseen {
            if present.present.contains(code) {
                continue;
            }
            if reserved.is_none() {
                reserved = Some(
                    match reserved_code_spaces(backend, ctx, system, version.as_deref()).await {
                        Some(spaces) => spaces,
                        None => break,
                    },
                );
            }
            if reserved
                .iter()
                .flatten()
                .any(|space| regex_filter::is_match(space, code).unwrap_or(true))
            {
                continue;
            }
            if confirmations == 0 {
                return found;
            }
            confirmations -= 1;
            let request = ValidateCodeRequest {
                selected_value_set_id: None,
                url: None,
                value_set_version: None,
                system: Some(system.to_string()),
                code: code.to_string(),
                version: version.clone(),
                display: None,
                date: None,
                include_abstract: None,
                input_form: None,
                lenient_display_validation: None,
                default_value_set_versions: HashMap::new(),
                use_supplements: Vec::new(),
            };
            match CodeSystemOperations::validate_code(backend, ctx, request).await {
                Ok(answer) if !answer.result && answer.caused_by_unknown_system.is_none() => {}
                _ => continue,
            }
            found.push(UnknownCode {
                reference,
                system: system.to_string(),
                version: version.clone(),
                code: code.to_string(),
            });
            if found.len() >= MAX_REPORTED_CODES {
                return found;
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn referenced_codes_are_the_listed_codes_and_the_hierarchy_filter_values() {
        let value_set = json!({"compose": {"include": [
            {"system": "s", "concept": [{"code": "a"}, {"code": "b"}]},
            {"system": "s", "filter": [
                {"property": "concept", "op": "is-a", "value": "root"},
                {"property": "concept", "op": "regex", "value": "x.*"},
                {"property": "status", "op": "=", "value": "active"}
            ]},
            {"system": "s", "version": "2", "concept": [{"code": "c"}]},
            {"valueSet": ["http://example.org/other"]}
        ]}});
        let groups = referenced_codes(&value_set, None);
        assert_eq!(
            groups,
            vec![
                (
                    ("s", None),
                    vec![
                        (Reference::Listed, "a"),
                        (Reference::Listed, "b"),
                        (Reference::Filter, "root")
                    ]
                ),
                (("s", Some("2")), vec![(Reference::Listed, "c")]),
            ]
        );
        assert!(referenced_codes(&value_set, Some("other")).is_empty());
    }

    #[test]
    fn reserved_code_spaces_match_a_whole_code() {
        let reserving = |patterns: &[&str]| {
            json!({"extension": patterns.iter().map(|pattern| json!({
                "url": RESERVED_CODE_SPACE,
                "extension": [
                    {"url": "reservedCodeSpace", "valueString": pattern},
                    {"url": "description", "valueMarkdown": "reserved"}
                ]
            })).collect::<Vec<_>>()})
        };
        let spaces = reserved_code_space_patterns(&reserving(&["X.+", "Z.+"])).expect("usable");
        let reserved = |code: &str| {
            spaces
                .iter()
                .any(|space| regex_filter::is_match(space, code).unwrap())
        };
        assert!(reserved("X99") && reserved("Z1"));
        assert!(!reserved("A1") && !reserved("AX9") && !reserved("X"));
        assert_eq!(
            reserved_code_space_patterns(&json!({})).map(|s| s.len()),
            Some(0)
        );
        // A pattern that cannot be used: nothing can be said.
        assert!(reserved_code_space_patterns(&reserving(&["X("])).is_none());
        let many: Vec<&str> = vec!["X.+"; MAX_RESERVED_CODE_SPACES + 1];
        assert!(reserved_code_space_patterns(&reserving(&many)).is_none());
    }
}
