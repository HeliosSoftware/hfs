//! A text `filter` on `$expand`, in the language the request asks for.
//!
//! A text filter matches displays and designations in one language per code
//! system: the first language the request asks for (`displayLanguage`,
//! `Accept-Language`) that the code system's codes in the value set have,
//! else the code system's own. The designations of the supplements in use
//! are searched as well.
//!
//! The backends match a text filter against the code and the display of the
//! code system. That is the whole answer when the language searched is the
//! code system's own, so this module only steps in when it is another one.
//! It then expands the value set without the filter, bounded by the
//! expansion limit and by [`MAX_SEARCHED_CODES`], reads the designations of
//! what it got and matches them here. A value set too large for that is
//! searched in the code system's own language, as before.

use std::collections::{BTreeSet, HashMap};

use helios_persistence::tenant::TenantContext;

use crate::language::lang_matches;
use crate::traits::{TerminologyBackend, ValueSetOperations};
use crate::types::{ExpandRequest, ExpansionContains};

/// Largest expansion whose designations are read to search them.
pub(super) const MAX_SEARCHED_CODES: u32 = 10_000;

/// The result of a search in a language other than the code system's own.
pub(super) struct Found {
    /// The page of matching codes.
    pub contains: Vec<ExpansionContains>,
    /// The number of matching codes.
    pub total: u32,
    /// The supplements (`url|version`) one of whose designations matched.
    pub supplements: BTreeSet<String>,
}

/// A text of a code that can be searched.
struct Text {
    /// `None`: in the code system's own language.
    language: Option<String>,
    /// Lowercased.
    value: String,
    /// The supplement (`url|version`) it comes from, if any.
    supplement: Option<String>,
}

/// The texts of each code, by `(system, code)`.
type Texts = HashMap<(String, String), Vec<Text>>;

/// True when the search cannot be in another language than the code
/// system's own: the first language asked for is the language of every code
/// system involved.
pub(super) fn own_language_is_asked_for(
    asked: &[String],
    own: &HashMap<String, Option<String>>,
) -> bool {
    let Some(first) = asked.first() else {
        return true;
    };
    !own.is_empty()
        && own.values().all(|language| {
            language
                .as_deref()
                .is_some_and(|own| lang_matches(first, own))
        })
}

/// The language searched for one code system: the first one asked for that
/// is its own or that one of `texts` is in. `None`: its own.
fn language_searched<'a>(
    asked: &'a [String],
    own: Option<&str>,
    texts: &[&Text],
) -> Option<&'a str> {
    asked
        .iter()
        .find(|tag| {
            own.is_some_and(|own| lang_matches(tag, own))
                || texts.iter().any(|text| {
                    text.language
                        .as_deref()
                        .is_some_and(|language| lang_matches(tag, language))
                })
        })
        .map(String::as_str)
}

/// Whether every word of `needle` (lowercased) is in `text` (lowercased).
fn has_words(text: &str, needle: &str) -> bool {
    needle.split_whitespace().all(|word| text.contains(word))
}

/// The codes of `entries` that match `needle`, and the supplements that
/// made a match. `None` when no code system is searched in another language
/// than its own, in which case the backend's answer stands.
fn matching(
    entries: Vec<ExpansionContains>,
    texts: &Texts,
    needle: &str,
    asked: &[String],
    own: &HashMap<String, Option<String>>,
) -> Option<(Vec<ExpansionContains>, BTreeSet<String>)> {
    let needle = needle.to_lowercase();
    let mut by_system: HashMap<&str, Vec<&Text>> = HashMap::new();
    for entry in &entries {
        let of_entry = texts
            .get(&(entry.system.clone(), entry.code.clone()))
            .map(Vec::as_slice)
            .unwrap_or_default();
        by_system
            .entry(entry.system.as_str())
            .or_default()
            .extend(of_entry);
    }
    let own_of = |system: &str| own.get(system).and_then(|language| language.as_deref());
    let searched: HashMap<String, Option<&str>> = by_system
        .iter()
        .map(|(system, texts)| {
            (
                (*system).to_string(),
                language_searched(asked, own_of(system), texts),
            )
        })
        .collect();
    let another = searched.iter().any(|(system, language)| {
        language.is_some_and(|tag| !own_of(system).is_some_and(|own| lang_matches(tag, own)))
    });
    if !another {
        return None;
    }

    let mut supplements: BTreeSet<String> = BTreeSet::new();
    let mut found: Vec<ExpansionContains> = Vec::new();
    for entry in entries {
        let own = own_of(&entry.system);
        let language = searched.get(&entry.system).copied().flatten();
        // The display is in the code system's own language.
        let own_is_searched = match language {
            Some(tag) => own.is_some_and(|own| lang_matches(tag, own)),
            None => true,
        };
        let in_language = |text: &Text| match (text.language.as_deref(), language) {
            (Some(of_text), Some(tag)) => lang_matches(tag, of_text),
            (Some(of_text), None) => own.is_some_and(|own| lang_matches(own, of_text)),
            (None, _) => own_is_searched,
        };
        let mut hit = entry.code.to_lowercase().contains(&needle)
            || (own_is_searched
                && entry
                    .display
                    .as_deref()
                    .is_some_and(|display| has_words(&display.to_lowercase(), &needle)));
        let of_entry = texts
            .get(&(entry.system.clone(), entry.code.clone()))
            .map(Vec::as_slice)
            .unwrap_or_default();
        for text in of_entry {
            if in_language(text) && has_words(&text.value, &needle) {
                hit = true;
                supplements.extend(text.supplement.clone());
            }
        }
        if hit {
            found.push(entry);
        }
    }
    Some((found, supplements))
}

/// Moves the codes of `nested` and of everything below them to `flat`, in
/// order, each once. `None` when there are more than `limit`.
fn flatten(
    nested: Vec<ExpansionContains>,
    flat: &mut Vec<ExpansionContains>,
    limit: usize,
) -> Option<()> {
    let mut seen: std::collections::HashSet<(String, Option<String>, String)> =
        std::collections::HashSet::new();
    let mut pending: Vec<ExpansionContains> = nested.into_iter().rev().collect();
    while let Some(mut entry) = pending.pop() {
        pending.extend(std::mem::take(&mut entry.contains).into_iter().rev());
        if !seen.insert((
            entry.system.clone(),
            entry.version.clone(),
            entry.code.clone(),
        )) {
            continue;
        }
        if flat.len() >= limit {
            return None;
        }
        flat.push(entry);
    }
    Some(())
}

/// Expands `request` without its text filter and searches the result for
/// `needle` in the languages `asked` for.
///
/// `own` is the language of each code system involved, `supplement_urls` the
/// supplements in use. `None` when the search is in the code systems' own
/// language after all, or when the value set cannot be searched this way
/// (too large, an error): the backend's answer then stands.
#[allow(clippy::too_many_arguments)]
pub(super) async fn search<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    mut request: ExpandRequest,
    needle: &str,
    asked: &[String],
    own: &HashMap<String, Option<String>>,
    supplement_urls: &[String],
) -> Option<Found> {
    let offset = request.offset.unwrap_or(0) as usize;
    let count = request.count.map(|count| count as usize);
    request.filter = None;
    request.offset = None;
    request.count = None;
    request.hierarchical = None;
    request.hierarchical_explicit = false;
    let limit = request
        .max_expansion_size
        .map_or(MAX_SEARCHED_CODES, |limit| limit.min(MAX_SEARCHED_CODES));
    request.max_expansion_size = Some(limit);
    let expanded = match ValueSetOperations::expand(backend, ctx, request).await {
        Ok(expanded) => expanded.contains,
        Err(error) => {
            tracing::debug!(%error, "text filter not searched in the language asked for");
            return None;
        }
    };
    // A filtered expansion is a flat list, also where the unfiltered one
    // nests the codes of a hierarchy.
    let mut entries: Vec<ExpansionContains> = Vec::new();
    flatten(expanded, &mut entries, limit as usize)?;

    let mut codes_by_system: HashMap<&str, Vec<String>> = HashMap::new();
    for entry in &entries {
        codes_by_system
            .entry(entry.system.as_str())
            .or_default()
            .push(entry.code.clone());
    }
    let mut texts: Texts = HashMap::new();
    for (system, codes) in &codes_by_system {
        let designations = backend
            .concept_designations(ctx, system, codes)
            .await
            .ok()?;
        for (code, list) in designations {
            texts
                .entry(((*system).to_string(), code))
                .or_default()
                .extend(list.into_iter().map(|designation| Text {
                    language: designation.language,
                    value: designation.value.to_lowercase(),
                    supplement: None,
                }));
        }
    }
    if !supplement_urls.is_empty() {
        let mut codes: Vec<String> = entries.iter().map(|entry| entry.code.clone()).collect();
        codes.sort_unstable();
        codes.dedup();
        let designations = backend
            .supplement_designations(ctx, supplement_urls, &codes)
            .await
            .ok()?;
        // A supplement's designations come by code, as they do where they
        // are shown: they go to the code of every code system that has it.
        for entry in &entries {
            let Some(list) = designations.get(&entry.code) else {
                continue;
            };
            texts
                .entry((entry.system.clone(), entry.code.clone()))
                .or_default()
                .extend(list.iter().map(|designation| Text {
                    language: designation.language.clone(),
                    value: designation.value.to_lowercase(),
                    supplement: designation.source.clone(),
                }));
        }
    }

    let (found, supplements) = matching(entries, &texts, needle, asked, own)?;
    let total = found.len() as u32;
    let contains: Vec<ExpansionContains> = found
        .into_iter()
        .skip(offset)
        .take(count.unwrap_or(usize::MAX))
        .collect();
    Some(Found {
        contains,
        total,
        supplements,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SYSTEM: &str = "http://example.org/cs";

    fn entry(code: &str, display: &str) -> ExpansionContains {
        ExpansionContains {
            system: SYSTEM.to_string(),
            version: None,
            code: code.to_string(),
            display: Some(display.to_string()),
            is_abstract: None,
            inactive: None,
            designations: vec![],
            properties: vec![],
            extensions: vec![],
            contains: vec![],
        }
    }

    fn text(language: &str, value: &str, supplement: Option<&str>) -> Text {
        Text {
            language: Some(language.to_string()),
            value: value.to_lowercase(),
            supplement: supplement.map(str::to_string),
        }
    }

    fn fixture() -> (Vec<ExpansionContains>, Texts) {
        let entries = vec![entry("a", "Summary"), entry("b", "Data Exchange")];
        let mut texts = HashMap::new();
        texts.insert(
            (SYSTEM.to_string(), "a".to_string()),
            vec![
                text("de", "Zusammenfassung", None),
                text("fr", "Sommaire", Some("http://example.org/fr|1")),
            ],
        );
        (entries, texts)
    }

    fn codes(
        needle: &str,
        asked: &[&str],
        own: Option<&str>,
    ) -> Option<(Vec<String>, Vec<String>)> {
        let (entries, texts) = fixture();
        let asked: Vec<String> = asked.iter().map(|tag| (*tag).to_string()).collect();
        let own: HashMap<String, Option<String>> =
            [(SYSTEM.to_string(), own.map(str::to_string))].into();
        matching(entries, &texts, needle, &asked, &own).map(|(found, supplements)| {
            (
                found.into_iter().map(|entry| entry.code).collect(),
                supplements.into_iter().collect(),
            )
        })
    }

    #[test]
    fn a_designation_in_the_language_asked_for_matches() {
        let (found, supplements) = codes("zusammen", &["de"], Some("en")).expect("searched");
        assert_eq!(found, ["a"]);
        assert!(supplements.is_empty());
        // The display is not in the language searched.
        let (found, _) = codes("exchange", &["de"], Some("en")).expect("searched");
        assert!(found.is_empty());
        // A regional tag finds the designation of its language.
        let (found, _) = codes("zusammen", &["de-CH"], Some("en")).expect("searched");
        assert_eq!(found, ["a"]);
    }

    #[test]
    fn the_supplement_that_matched_is_named() {
        let (found, supplements) = codes("sommaire", &["fr"], None).expect("searched");
        assert_eq!(found, ["a"]);
        assert_eq!(supplements, ["http://example.org/fr|1"]);
    }

    #[test]
    fn the_first_language_the_codes_have_is_searched() {
        // No Dutch text: French is the first one asked for that there is.
        let (found, _) = codes("sommaire", &["nl", "fr", "de"], Some("en")).expect("searched");
        assert_eq!(found, ["a"]);
        let (found, _) = codes("zusammen", &["nl", "fr", "de"], Some("en")).expect("searched");
        assert!(found.is_empty());
    }

    #[test]
    fn the_own_language_is_left_to_the_backend() {
        // English asked for first, or no language the codes have.
        assert!(codes("summary", &["en", "de"], Some("en")).is_none());
        assert!(codes("summary", &["nl"], Some("en")).is_none());
        assert!(codes("summary", &[], Some("en")).is_none());
        let own = |language: Option<&str>| -> HashMap<String, Option<String>> {
            [(SYSTEM.to_string(), language.map(str::to_string))].into()
        };
        let asked = ["en-US".to_string()];
        assert!(own_language_is_asked_for(&asked, &own(Some("en"))));
        assert!(!own_language_is_asked_for(&asked, &own(Some("de"))));
        assert!(!own_language_is_asked_for(&asked, &own(None)));
        assert!(!own_language_is_asked_for(&asked, &HashMap::new()));
        assert!(own_language_is_asked_for(&[], &own(None)));
    }

    #[test]
    fn a_tree_is_searched_as_the_list_of_its_codes() {
        let mut parent = entry("p", "Parent");
        let mut child = entry("c", "Child");
        child.contains = vec![entry("g", "Grandchild")];
        parent.contains = vec![child, entry("d", "Second child")];
        let mut flat = Vec::new();
        flatten(
            vec![parent.clone(), entry("z", "Last"), entry("c", "Again")],
            &mut flat,
            10,
        )
        .expect("within the limit");
        let codes: Vec<&str> = flat.iter().map(|entry| entry.code.as_str()).collect();
        assert_eq!(codes, ["p", "c", "g", "d", "z"]);
        assert!(flat.iter().all(|entry| entry.contains.is_empty()));
        assert!(flatten(vec![parent], &mut Vec::new(), 3).is_none());
    }

    #[test]
    fn every_word_has_to_be_there_and_a_code_matches_in_any_language() {
        assert!(has_words("data exchange format", "exchange data"));
        assert!(!has_words("data exchange", "exchange rate"));
        let (found, _) = codes("b", &["de"], Some("en")).expect("searched");
        assert_eq!(found, ["b"]);
    }
}
