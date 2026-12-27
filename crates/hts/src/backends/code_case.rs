//! Codes of code systems that are not case sensitive.
//!
//! `CodeSystem.caseSensitive = false` says that `ALPHA`, `Alpha` and `alpha`
//! are one code. A code system that does not state `caseSensitive` is treated
//! the same way: FHIR asks a server that does not know the rule to accept a
//! code in any case, and the tx-ecosystem IG reads an absent value as "not
//! case sensitive". Only `caseSensitive = true` makes case significant.
//!
//! # What "the same code" means
//!
//! Two codes are the same when they are equal after folding the 26 ASCII
//! letters `A`–`Z` to lower case. Nothing else is folded: `Ä` and `ä` stay
//! different, and so do the composed and decomposed forms of a character.
//! This is deliberate:
//!
//! * it is the one definition both storage backends compute identically with
//!   an index (SQLite `COLLATE NOCASE`; PostgreSQL `lower(code COLLATE "C")`,
//!   which leaves non-ASCII characters alone whatever the database locale is),
//! * it does not depend on a locale (no Turkish dotless i) or a Unicode
//!   version, and it cannot merge codes that are distinct by a full Unicode
//!   folding (`ß` and `SS`),
//! * the codes of published code systems are ASCII.
//!
//! # How codes are matched
//!
//! Code comparison is never done case-insensitively in bulk. A code that a
//! request, a value set or a supplement writes is looked for as written
//! first; only when that finds nothing and the code system is not case
//! sensitive is the stored spelling looked up, and from then on the stored
//! spelling is used. So a case sensitive code system, and a code written the
//! way the code system writes it, take exactly the statements they took
//! before.
//!
//! The stored spelling is found through two index probes (see the backends'
//! `code_case` modules):
//!
//! 1. the all-lower-case form of the code, in the unique `(system_id, code)`
//!    index, and
//! 2. a partial index over the folded code of the concepts whose code has an
//!    upper-case ASCII letter.
//!
//! A stored code without an upper-case letter is its own folded form, so the
//! first probe finds it and it needs no entry in the second index. That keeps
//! the index to the codes that can differ by case: numeric code systems
//! (SNOMED CT, RxNorm, NDC, most of LOINC) add nothing to it.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};

use serde_json::Value;

/// `code` with its ASCII letters in lower case.
pub(crate) fn fold(code: &str) -> Cow<'_, str> {
    if code.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Owned(code.to_ascii_lowercase())
    } else {
        Cow::Borrowed(code)
    }
}

/// Whether `a` and `b` are one code in a code system that is not case
/// sensitive.
pub(crate) fn same_code(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// Whether another spelling of `code` can exist: it has a letter to fold.
pub(crate) fn can_differ_by_case(code: &str) -> bool {
    code.bytes().any(|b| b.is_ascii_alphabetic())
}

/// Whether a code system with this `CodeSystem.caseSensitive` treats codes
/// that differ only by case as one code. An absent value does.
pub(crate) fn is_case_insensitive(case_sensitive: Option<bool>) -> bool {
    case_sensitive != Some(true)
}

/// `caseSensitive` of the stored code system `url`: what it states, or, for
/// one of the code systems a native importer of an earlier release stored
/// without the element, what that code system is known to be
/// ([`crate::import::known_case_sensitivity`]).
pub(crate) fn stated_or_known(url: &str, stated: Option<bool>) -> Option<bool> {
    stated.or_else(|| crate::import::known_case_sensitivity(url))
}

/// The stored spelling to use for `requested`, among the `stored` codes of a
/// code system that is not case sensitive.
///
/// The spelling as requested wins when it is stored. Otherwise it is the one
/// stored code that folds to the same string. When a code system (against
/// the rule it follows) stores several such codes and none as requested,
/// there is no telling which concept is meant: the answer is `None`, the
/// code is not found, on both backends and for every request. A code system
/// with the codes `m` and `M` therefore keeps both, each found as written
/// only.
pub(crate) fn stored_spelling<'a, I>(requested: &str, stored: I) -> Option<&'a str>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut other: Option<&'a str> = None;
    let mut several = false;
    for candidate in stored {
        if candidate == requested {
            return Some(candidate);
        }
        if same_code(candidate, requested) {
            match other {
                Some(seen) if seen != candidate => several = true,
                _ => other = Some(candidate),
            }
        }
    }
    if several { None } else { other }
}

/// For each of `requested` that is not stored as written and has another
/// stored spelling: that spelling. `stored` is what the backend's probes
/// returned for these codes.
pub(crate) fn respell(requested: &[&str], stored: &[String]) -> HashMap<String, String> {
    let mut by_fold: HashMap<String, Vec<&str>> = HashMap::new();
    for code in stored {
        by_fold
            .entry(fold(code).into_owned())
            .or_default()
            .push(code.as_str());
    }
    let mut out = HashMap::new();
    for code in requested {
        let Some(candidates) = by_fold.get(fold(code).as_ref()) else {
            continue;
        };
        if let Some(spelling) = stored_spelling(code, candidates.iter().copied())
            && spelling != *code
        {
            out.insert((*code).to_string(), spelling.to_string());
        }
    }
    out
}

/// The lower-case forms to probe the unique index with: of each code that has
/// an upper-case letter. A code without one is its own lower-case form and
/// was already looked for as written.
pub(crate) fn lower_case_probes(codes: &[&str]) -> Vec<String> {
    let mut out: BTreeSet<String> = BTreeSet::new();
    for code in codes {
        if let Cow::Owned(lower) = fold(code) {
            out.insert(lower);
        }
    }
    out.into_iter().collect()
}

/// The text of the `CODE_CASE_DIFFERENCE` note of `$validate-code`: `given`
/// is valid, and the code system writes it `stored`.
pub(crate) fn case_difference_text(
    given: &str,
    stored: &str,
    system: &str,
    version: Option<&str>,
) -> String {
    let code_system = match version {
        Some(v) if !v.is_empty() => format!("{system}|{v}"),
        _ => system.to_string(),
    };
    format!(
        "The code '{given}' differs from the correct code '{stored}' by case. Although the code \
         system '{code_system}' is case insensitive, implementers are strongly encouraged to use \
         the correct case anyway"
    )
}

// ─── Codes written in a value set ──────────────────────────────────────────

/// A code system version a compose names: `(system, version)`.
pub(crate) type ComposeSystem = (String, Option<String>);

/// The stored spellings found for the codes a compose writes, per code system.
pub(crate) type ComposeSpellings = HashMap<ComposeSystem, HashMap<String, String>>;

/// The properties whose filter value is a code of the code system itself.
fn names_a_code(property: &str) -> bool {
    matches!(property, "concept" | "code" | "parent" | "child")
}

/// The operators whose value on such a property is one code.
fn takes_one_code(op: &str) -> bool {
    matches!(
        op,
        "=" | "!="
            | "is-a"
            | "descendent-of"
            | "is-not-a"
            | "generalizes"
            | "child-of"
            | "descendent-leaf"
    )
}

/// The operators whose value is a comma-separated list.
fn takes_a_list(op: &str) -> bool {
    matches!(op, "in" | "not-in")
}

fn clause_system(clause: &Value) -> Option<ComposeSystem> {
    let system = clause.get("system")?.as_str().filter(|s| !s.is_empty())?;
    let version = clause
        .get("version")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    Some((system.to_owned(), version))
}

/// The codes `clause` writes that could be spelled otherwise in its code
/// system: the enumerated concepts and the filter values that are codes.
/// Codes without a letter are left out.
fn clause_codes(clause: &Value) -> impl Iterator<Item = &str> {
    let concepts = clause
        .get("concept")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| c.get("code").and_then(Value::as_str));
    let filters = clause
        .get("filter")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .flat_map(|filter| {
            let property = filter.get("property").and_then(Value::as_str).unwrap_or("");
            let op = filter.get("op").and_then(Value::as_str).unwrap_or("");
            let value = filter
                .get("value")
                .and_then(Value::as_str)
                .filter(|_| names_a_code(property));
            let list = takes_a_list(op);
            let one = takes_one_code(op);
            value
                .into_iter()
                .flat_map(move |v| {
                    // `split` of a single code is that code.
                    let parts = if list { v.split(',') } else { v.split('\0') };
                    parts.map(str::trim)
                })
                .filter(move |_| list || one)
        });
    concepts
        .chain(filters)
        .filter(|code| can_differ_by_case(code))
}

fn compose_clauses(compose: &Value) -> impl Iterator<Item = &Value> {
    ["include", "exclude"]
        .into_iter()
        .filter_map(|key| compose.get(key).and_then(Value::as_array))
        .flatten()
}

/// The code system versions whose clauses write a code that could be spelled
/// otherwise: an enumerated concept or a filter value that is a code, with a
/// letter in it. Empty for the usual value set over numeric codes, so that
/// nothing more is read for it; and found without copying a code, so that a
/// long enumeration costs one pass.
pub(crate) fn compose_systems_with_codes(compose: &Value) -> Vec<ComposeSystem> {
    let mut out: Vec<ComposeSystem> = Vec::new();
    for clause in compose_clauses(compose) {
        let Some(system) = clause_system(clause) else {
            continue;
        };
        if !out.contains(&system) && clause_codes(clause).next().is_some() {
            out.push(system);
        }
    }
    out
}

/// The codes the clauses for `system` write that could be spelled otherwise,
/// each once.
pub(crate) fn compose_codes<'a>(compose: &'a Value, system: &ComposeSystem) -> Vec<&'a str> {
    let mut out: Vec<&str> = compose_clauses(compose)
        .filter(|clause| clause_system(clause).as_ref() == Some(system))
        .flat_map(clause_codes)
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// The codes one include or exclude `clause` writes that could be spelled
/// otherwise in its code system, each once. Empty for a clause over codes
/// without letters.
#[cfg(feature = "postgres")]
pub(crate) fn clause_codes_once(clause: &Value) -> Vec<&str> {
    let mut out: Vec<&str> = clause_codes(clause).collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// Write the stored spellings into a compose: every enumerated concept code
/// and every filter value that is a code and has an entry in `spellings` for
/// its clause's code system is replaced by the stored spelling. Returns
/// whether anything changed.
///
/// After this the compose reads as if its author had written the codes the
/// way the code system does, which is what every later step compares with.
pub(crate) fn respell_compose(compose: &mut Value, spellings: &ComposeSpellings) -> bool {
    if spellings.values().all(HashMap::is_empty) {
        return false;
    }
    let mut changed = false;
    for key in ["include", "exclude"] {
        let Some(clauses) = compose.get_mut(key).and_then(Value::as_array_mut) else {
            continue;
        };
        for clause in clauses {
            let Some(system) = clause_system(clause) else {
                continue;
            };
            if let Some(map) = spellings.get(&system) {
                changed |= respell_clause(clause, map);
            }
        }
    }
    changed
}

/// [`respell_compose`] for one include or exclude clause, with the stored
/// spellings of its code system.
pub(crate) fn respell_clause(clause: &mut Value, map: &HashMap<String, String>) -> bool {
    if map.is_empty() {
        return false;
    }
    let mut changed = false;
    if let Some(concepts) = clause.get_mut("concept").and_then(Value::as_array_mut) {
        for concept in concepts {
            let stored = concept
                .get("code")
                .and_then(Value::as_str)
                .and_then(|code| map.get(code));
            if let Some(stored) = stored {
                concept["code"] = Value::String(stored.clone());
                changed = true;
            }
        }
    }
    let Some(filters) = clause.get_mut("filter").and_then(Value::as_array_mut) else {
        return changed;
    };
    for filter in filters {
        let property = filter.get("property").and_then(Value::as_str).unwrap_or("");
        let op = filter.get("op").and_then(Value::as_str).unwrap_or("");
        if !names_a_code(property) {
            continue;
        }
        let Some(value) = filter.get("value").and_then(Value::as_str) else {
            continue;
        };
        let replacement = if takes_one_code(op) {
            map.get(value).cloned()
        } else if takes_a_list(op) {
            let mut any = false;
            let parts: Vec<&str> = value
                .split(',')
                .map(|part| match map.get(part.trim()) {
                    Some(stored) => {
                        any = true;
                        stored.as_str()
                    }
                    None => part,
                })
                .collect();
            any.then(|| parts.join(","))
        } else {
            None
        };
        if let Some(replacement) = replacement {
            filter["value"] = Value::String(replacement);
            changed = true;
        }
    }
    changed
}

// ─── Supplements ───────────────────────────────────────────────────────────

/// What is wrong with a supplement that states a `caseSensitive` other than
/// that of the code system it supplements, or `None` when nothing is.
///
/// A supplement has the case sensitivity of the code system it supplements.
/// It need not state it; when it does, the value has to be the same, an
/// absent value on the code system counting as `false`.
pub(crate) fn supplement_case_conflict(
    supplement_canonical: &str,
    supplement_states: Option<bool>,
    code_system: &str,
    code_system_states: Option<bool>,
) -> Option<String> {
    let stated = supplement_states?;
    let base_is_sensitive = !is_case_insensitive(code_system_states);
    if stated == base_is_sensitive {
        return None;
    }
    let base = match code_system_states {
        Some(value) => format!("caseSensitive = {value}"),
        None => "no caseSensitive, which means it is not case sensitive".to_string(),
    };
    Some(format!(
        "The supplement '{supplement_canonical}' states caseSensitive = {stated}, but the code \
         system it supplements, '{code_system}', has {base}. A supplement has the case \
         sensitivity of the code system it supplements"
    ))
}

/// How the supplements of a code system that is not case sensitive spell the
/// codes a caller asks about: stored spelling → the asked codes it stands
/// for. Built by the backends' `supplement_spellings`.
#[derive(Default)]
pub(crate) struct SupplementSpellings {
    by_stored: HashMap<String, Vec<String>>,
}

impl SupplementSpellings {
    /// Record which of the `asked` codes each of the spellings
    /// `supplement_codes` of a supplement stands for. `base_codes` are the
    /// codes the supplemented code system stores for all of them.
    ///
    /// A supplement entry is about one concept of the code system, the one
    /// [`stored_spelling`] gives for its code there: itself when the code
    /// system has it as written, else its one other spelling, else none. It
    /// is filed under an asked code only when that code means the same
    /// concept, so `M` in a supplement says nothing about `m` when the code
    /// system has both, and `ph` nothing about either of `pH` and `PH`.
    pub(crate) fn note(
        &mut self,
        asked: &[&str],
        supplement_codes: &[String],
        base_codes: &[String],
    ) {
        let concept = |code: &str| stored_spelling(code, base_codes.iter().map(String::as_str));
        for stored in supplement_codes {
            let Some(meant) = concept(stored) else {
                continue;
            };
            for code in asked {
                if *code != stored && concept(code) == Some(meant) {
                    let list = self.by_stored.entry(stored.clone()).or_default();
                    if !list.iter().any(|c| c == code) {
                        list.push((*code).to_owned());
                    }
                }
            }
        }
    }

    /// The codes to query: the asked ones and the other spellings the
    /// supplements have them under.
    pub(crate) fn with_stored(&self, asked: &[String]) -> Vec<String> {
        let mut codes = asked.to_vec();
        let mut extra: Vec<&String> = self
            .by_stored
            .keys()
            .filter(|stored| !asked.contains(stored))
            .collect();
        extra.sort_unstable();
        codes.extend(extra.into_iter().cloned());
        codes
    }

    /// `found`, which is keyed by the code as a supplement stores it, keyed
    /// by the codes that were asked for. What a supplement says about a code
    /// under the asked spelling comes first.
    pub(crate) fn under_asked<V: Clone>(
        &self,
        mut found: HashMap<String, Vec<V>>,
        asked: &[String],
    ) -> HashMap<String, Vec<V>> {
        if self.by_stored.is_empty() {
            return found;
        }
        let mut out: HashMap<String, Vec<V>> = HashMap::new();
        for code in asked {
            if let Some(values) = found.get(code) {
                out.insert(code.clone(), values.clone());
            }
        }
        let mut stored: Vec<&String> = self.by_stored.keys().collect();
        stored.sort_unstable();
        for spelling in stored {
            let Some(values) = found.remove(spelling) else {
                continue;
            };
            for code in &self.by_stored[spelling] {
                out.entry(code.clone())
                    .or_default()
                    .extend(values.iter().cloned());
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_supplement_entry_is_filed_under_the_concept_it_is_about() {
        let owned = |codes: &[&str]| codes.iter().map(|c| c.to_string()).collect::<Vec<_>>();
        let base = owned(&["m", "M", "pH", "PH", "Beta"]);
        let mut spellings = SupplementSpellings::default();
        spellings.note(
            &["m", "pH", "PH", "Beta", "beta"],
            &owned(&["M", "ph", "BETA"]),
            &base,
        );
        // `M` is a code of its own, `ph` is neither `pH` nor `PH`.
        let asked = owned(&["m", "pH", "PH", "Beta", "beta"]);
        let mut found: HashMap<String, Vec<u8>> = HashMap::new();
        found.insert("M".into(), vec![1]);
        found.insert("ph".into(), vec![2]);
        found.insert("BETA".into(), vec![3]);
        let out = spellings.under_asked(found, &asked);
        assert_eq!(out.get("Beta"), Some(&vec![3]));
        assert_eq!(out.get("beta"), Some(&vec![3]));
        for code in ["m", "pH", "PH"] {
            assert_eq!(out.get(code), None, "{code}");
        }
        assert_eq!(
            spellings.with_stored(&asked).last().map(String::as_str),
            Some("BETA")
        );
    }

    #[test]
    fn only_ascii_letters_are_folded() {
        assert_eq!(fold("AbC-1"), "abc-1");
        assert!(matches!(fold("abc-1"), Cow::Borrowed(_)));
        // Non-ASCII letters keep their case.
        assert_eq!(fold("ÄB"), "Äb");
        assert!(same_code("ÄB", "Äb"));
        assert!(!same_code("ÄB", "äb"));
        assert!(!same_code("STRASSE", "straße"));
        assert!(same_code("alpha", "ALPHA"));
    }

    #[test]
    fn a_code_without_a_letter_has_one_spelling() {
        assert!(!can_differ_by_case("12345-6"));
        assert!(!can_differ_by_case("ä1"));
        assert!(can_differ_by_case("LA12-3"));
        assert!(can_differ_by_case("la12-3"));
    }

    #[test]
    fn an_absent_case_sensitive_is_not_case_sensitive() {
        assert!(is_case_insensitive(None));
        assert!(is_case_insensitive(Some(false)));
        assert!(!is_case_insensitive(Some(true)));
    }

    #[test]
    fn the_spelling_as_requested_wins_and_several_others_are_no_answer() {
        assert_eq!(stored_spelling("b", ["B", "b"]), Some("b"));
        assert_eq!(stored_spelling("B", ["B", "b"]), Some("B"));
        assert_eq!(stored_spelling("bb", ["BB"]), Some("BB"));
        assert_eq!(stored_spelling("bb", ["BB", "BB"]), Some("BB"));
        // `bB` could be any of the three: no guess.
        assert_eq!(stored_spelling("bB", ["bb", "BB", "Bb"]), None);
        assert_eq!(stored_spelling("ph", ["pH", "PH"]), None);
        assert_eq!(stored_spelling("x", ["y"]), None);
    }

    #[test]
    fn respell_leaves_a_code_with_several_other_spellings_as_written() {
        let stored = vec!["pH".to_string(), "PH".to_string(), "Alpha".to_string()];
        let map = respell(&["ph", "ALPHA", "PH"], &stored);
        assert_eq!(map.get("ALPHA").map(String::as_str), Some("Alpha"));
        assert!(!map.contains_key("ph"), "{map:?}");
        assert!(!map.contains_key("PH"), "{map:?}");
    }

    #[test]
    fn respell_names_only_codes_that_are_stored_otherwise() {
        let stored = vec!["Alpha".to_string(), "beta".to_string(), "GAMMA".to_string()];
        let map = respell(&["alpha", "beta", "Gamma", "delta"], &stored);
        assert_eq!(map.len(), 2);
        assert_eq!(map["alpha"], "Alpha");
        assert_eq!(map["Gamma"], "GAMMA");
    }

    #[test]
    fn lower_case_probes_skip_codes_that_are_lower_case_already() {
        assert_eq!(
            lower_case_probes(&["Alpha", "beta", "ALPHA", "12"]),
            vec!["alpha".to_string()]
        );
    }

    fn compose() -> Value {
        json!({
            "include": [
                {"system": "http://x/ci", "concept": [{"code": "alpha"}, {"code": "123"}]},
                {"system": "http://x/ci", "version": "2", "filter": [
                    {"property": "concept", "op": "is-a", "value": "beta"},
                    {"property": "concept", "op": "in", "value": "alpha, 77,Gamma"},
                    {"property": "flavour", "op": "=", "value": "sweet"},
                    {"property": "concept", "op": "regex", "value": "a.*"}
                ]},
                {"valueSet": ["http://x/vs"]}
            ],
            "exclude": [
                {"system": "http://x/ci", "concept": [{"code": "BETA"}]}
            ]
        })
    }

    #[test]
    fn compose_codes_are_the_codes_with_letters_per_system_version() {
        let value = compose();
        let unversioned = ("http://x/ci".to_string(), None);
        let v2 = ("http://x/ci".to_string(), Some("2".to_string()));
        assert_eq!(
            compose_systems_with_codes(&value),
            vec![unversioned.clone(), v2.clone()]
        );
        assert_eq!(compose_codes(&value, &unversioned), ["BETA", "alpha"]);
        assert_eq!(compose_codes(&value, &v2), ["Gamma", "alpha", "beta"]);
        // A compose over numeric codes asks for nothing.
        let numeric = json!({"include": [{"system": "s", "concept": [{"code": "1"}],
            "filter": [{"property": "concept", "op": "is-a", "value": "22"}]}]});
        assert!(compose_systems_with_codes(&numeric).is_empty());
    }

    #[test]
    fn respell_compose_rewrites_concepts_and_code_filters_only() {
        let mut value = compose();
        let mut spellings = ComposeSpellings::new();
        spellings.insert(
            ("http://x/ci".to_string(), None),
            HashMap::from([
                ("alpha".to_string(), "Alpha".to_string()),
                ("BETA".to_string(), "Beta".to_string()),
            ]),
        );
        spellings.insert(
            ("http://x/ci".to_string(), Some("2".to_string())),
            HashMap::from([
                ("beta".to_string(), "Beta".to_string()),
                ("alpha".to_string(), "Alpha".to_string()),
                ("sweet".to_string(), "SWEET".to_string()),
            ]),
        );
        assert!(respell_compose(&mut value, &spellings));
        assert_eq!(value["include"][0]["concept"][0]["code"], "Alpha");
        assert_eq!(value["include"][0]["concept"][1]["code"], "123");
        let filters = &value["include"][1]["filter"];
        assert_eq!(filters[0]["value"], "Beta");
        assert_eq!(filters[1]["value"], "Alpha, 77,Gamma");
        // A property value and a pattern are not codes.
        assert_eq!(filters[2]["value"], "sweet");
        assert_eq!(filters[3]["value"], "a.*");
        assert_eq!(value["exclude"][0]["concept"][0]["code"], "Beta");

        let mut untouched = compose();
        assert!(!respell_compose(&mut untouched, &ComposeSpellings::new()));
        assert_eq!(untouched, compose());
    }

    #[test]
    fn a_supplement_may_only_restate_the_case_sensitivity_of_its_code_system() {
        let conflict = |supp, base| supplement_case_conflict("http://x/supp|1", supp, "cs", base);
        assert!(conflict(None, Some(true)).is_none());
        assert!(conflict(None, None).is_none());
        assert!(conflict(Some(true), Some(true)).is_none());
        assert!(conflict(Some(false), Some(false)).is_none());
        assert!(conflict(Some(false), None).is_none());
        let text = conflict(Some(true), None).unwrap();
        assert!(text.contains("http://x/supp|1") && text.contains("caseSensitive"));
        assert!(conflict(Some(false), Some(true)).is_some());
        assert!(conflict(Some(true), Some(false)).is_some());
    }
}
