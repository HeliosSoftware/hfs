//! BCP-47 / RFC 4647 language-tag matching for designation selection.
//!
//! Designation languages come from heterogeneous sources — SNOMED RF2 ships
//! bare primary tags (`de`, `da`), LOINC linguistic variants ship
//! region-qualified tags (`de-DE`, `fr-FR`) — while clients send whatever
//! their locale produces (browsers typically `de-DE` via `Accept-Language`).
//! Exact string equality therefore fails in both directions. The helpers
//! here implement RFC 4647 §3.4 *Lookup* with progressive truncation of the
//! requested tag, plus the extends-with-a-subtag rule already used by
//! `$expand` (requested `de` accepts stored `de-CH`).

/// Rank a stored designation language tag against a requested tag.
///
/// Lower rank is a better match; `None` means no match. The tiers, from best
/// to worst, encode the preference order "`es-ES`, then `esES`, then `es` or
/// `es*`" (and likewise for every language):
///
/// * **0 — exact:** the stored tag equals the requested tag, region and all
///   (`es-ES` → `es-ES`, case-insensitive).
/// * **1 — separator-insensitive exact:** the stored tag equals the requested
///   tag with separators removed (`es-ES` → `esES`).
/// * **2 — same primary language:** the stored tag is the bare primary subtag
///   of the request (`es-ES` → `es`) *or* any regional sibling/extension under
///   that primary (`es-ES` → `es-AR`, `es-MX`; `es` → `es-MX`). These all share
///   one tier, so a bare tag and its regional siblings are equal-preference —
///   "`es` or `es*`, whichever appears first". A more specific tier-0/1 match,
///   when one exists among the candidates, outranks and therefore excludes
///   them.
///
/// Examples (requested → stored): `es-ES`→`es-ES` is 0, `es-ES`→`esES` is 1,
/// `es-ES`→`es` is 2, `es-ES`→`es-MX` is 2, `de`→`de-CH` is 2, `de`→`den` is
/// `None`.
pub(crate) fn lang_match_rank(requested: &str, stored: &str) -> Option<u32> {
    let r = requested.trim().to_ascii_lowercase();
    let s = stored.trim().to_ascii_lowercase();

    // Tier 0: exact match (identical region included).
    if s == r {
        return Some(0);
    }
    // Tier 1: separator-insensitive exact match (es-ES vs esES). Only meaningful
    // when the request carries a separator; otherwise this collapses into tier 0.
    if r.contains('-') && s == r.replace('-', "") {
        return Some(1);
    }
    // Tier 2: same primary language subtag — either the bare primary itself or
    // any regional sibling/extension under it. The `de-DE` → bare `de` case
    // (SNOMED RF2 ships bare language codes) lands here too.
    let primary = r.split('-').next().unwrap_or(r.as_str());
    if !primary.is_empty()
        && (s == primary
            || (s.len() > primary.len()
                && s.starts_with(primary)
                && s.as_bytes()[primary.len()] == b'-'))
    {
        return Some(2);
    }
    None
}

/// `true` when the stored tag satisfies the requested tag under
/// [`lang_match_rank`].
pub(crate) fn lang_matches(requested: &str, stored: &str) -> bool {
    lang_match_rank(requested, stored).is_some()
}

/// The languages a `displayLanguage` value asks for.
///
/// The value is a language tag or, like `Accept-Language`, a comma-separated
/// list of them, each with an optional weight (`de-CH, de;q=0.8, *;q=0.1`).
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct RequestedLanguages {
    /// The tags, in the order given. A tag with `q=0` is not acceptable and
    /// is left out.
    pub(crate) tags: Vec<String>,
    /// True when the list has the wildcard `*` (not with `q=0`): any
    /// language is acceptable.
    pub(crate) wildcard: bool,
}

impl RequestedLanguages {
    /// True when `stored` is one of the languages asked for, under the
    /// BCP-47 matching of this module.
    pub(crate) fn matches(&self, stored: &str) -> bool {
        self.tags
            .iter()
            .any(|tag| crate::language::lang_matches(tag, stored))
    }
}

pub(crate) fn requested_languages(display_language: Option<&str>) -> RequestedLanguages {
    let mut out = RequestedLanguages::default();
    for entry in display_language.unwrap_or_default().split(',') {
        let mut parts = entry.split(';').map(str::trim);
        let tag = parts.next().unwrap_or_default();
        if tag.is_empty() {
            continue;
        }
        let refused = parts.any(|param| {
            param
                .strip_prefix("q=")
                .and_then(|q| q.trim().parse::<f32>().ok())
                .is_some_and(|q| q <= 0.0)
        });
        if refused {
            continue;
        }
        if tag == "*" {
            out.wildcard = true;
        } else {
            out.tags.push(tag.to_string());
        }
    }
    out
}

/// Give the `parent` and `child` properties of a `$lookup` the display of the
/// code they name in the first of the languages `requested` that the code has
/// a designation in. `designations` are `(code, language, value)` rows of the
/// named codes, in stored order. A property whose code has no matching
/// designation keeps the description it has; one that has none gets one.
pub(crate) fn localise_related_descriptions(
    properties: &mut [crate::types::PropertyValue],
    requested: &RequestedLanguages,
    designations: &[(String, Option<String>, String)],
) {
    for property in properties.iter_mut().filter(|p| names_related_code(p)) {
        let of_code = || {
            designations
                .iter()
                .filter(|(code, ..)| *code == property.value)
        };
        // The languages are tried in the order the request lists them.
        let translated = requested.tags.iter().find_map(|tag| {
            let best = best_lang_match_index(tag, of_code().map(|(_, lang, _)| lang.as_deref()))?;
            of_code().nth(best).map(|(.., value)| value.clone())
        });
        if translated.is_some() {
            property.description = translated;
        }
    }
}

/// True for the `parent` and `child` properties of a `$lookup`, whose value
/// is another code of the code system.
pub(crate) fn names_related_code(property: &crate::types::PropertyValue) -> bool {
    matches!(property.code.as_str(), "parent" | "child")
}

/// Index of the best-matching language among `langs` for `requested`, or
/// `None` when nothing matches. Ties keep the earliest item, so callers that
/// order designations preferred-first retain that preference.
pub(crate) fn best_lang_match_index<'a>(
    requested: &str,
    langs: impl IntoIterator<Item = Option<&'a str>>,
) -> Option<usize> {
    let mut best: Option<(u32, usize)> = None;
    for (idx, lang) in langs.into_iter().enumerate() {
        if let Some(rank) = lang.and_then(|l| lang_match_rank(requested, l)) {
            if best.is_none_or(|(r, _)| rank < r) {
                best = Some((rank, idx));
            }
        }
    }
    best.map(|(_, idx)| idx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requested_languages_reads_a_list_with_weights_and_a_wildcard() {
        let one = requested_languages(Some("de"));
        assert_eq!(one.tags, ["de"]);
        assert!(!one.wildcard);
        assert!(one.matches("de-CH"));
        assert!(!one.matches("en"));

        let list = requested_languages(Some("es, en;q=0.8"));
        assert_eq!(list.tags, ["es", "en"]);
        assert!(!list.wildcard);
        assert!(list.matches("en"));

        let wildcard = requested_languages(Some("*"));
        assert!(wildcard.tags.is_empty());
        assert!(wildcard.wildcard);

        let refused = requested_languages(Some("de, en;q=0, *; q=0"));
        assert_eq!(refused.tags, ["de"]);
        assert!(!refused.wildcard);

        assert_eq!(requested_languages(None), RequestedLanguages::default());
    }

    #[test]
    fn related_descriptions_take_the_best_designation_of_their_own_code() {
        let property =
            |code: &str, value: &str, description: Option<&str>| crate::types::PropertyValue {
                code: code.into(),
                value_type: "code".into(),
                value: value.into(),
                description: description.map(str::to_string),
            };
        let properties = vec![
            property("parent", "p", Some("Parent")),
            property("child", "a", Some("Child A")),
            property("child", "b", None),
            // Not a related code: the value is not looked up.
            property("status", "p", None),
        ];
        let row = |code: &str, lang: Option<&str>, value: &str| {
            (
                code.to_string(),
                lang.map(str::to_string),
                value.to_string(),
            )
        };
        let designations = [
            row("p", Some("de-CH"), "Eltern (CH)"),
            row("p", Some("de"), "Eltern"),
            row("p", Some("es"), "Padre"),
            row("a", Some("es"), "Hijo A"),
            row("a", None, "untagged"),
            row("b", Some("de-CH"), "Kind B"),
        ];
        let describe = |languages: &str| {
            let mut properties = properties.clone();
            let requested = requested_languages(Some(languages));
            localise_related_descriptions(&mut properties, &requested, &designations);
            properties
                .into_iter()
                .map(|p| p.description)
                .collect::<Vec<_>>()
        };
        let some = |s: &str| Some(s.to_string());
        // `b` has no description of its own and gets one.
        assert_eq!(
            describe("de"),
            [some("Eltern"), some("Child A"), some("Kind B"), None]
        );
        // A list is tried in order, per code; a refused language is not used.
        assert_eq!(
            describe("fr, es;q=0.9, de;q=0.5"),
            [some("Padre"), some("Hijo A"), some("Kind B"), None]
        );
        assert_eq!(
            describe("fr, es;q=0, de"),
            [some("Eltern"), some("Child A"), some("Kind B"), None]
        );
        // A wildcard names no language to translate to.
        assert_eq!(describe("*"), [some("Parent"), some("Child A"), None, None]);
    }

    #[test]
    fn exact_match_is_best() {
        assert_eq!(lang_match_rank("de", "de"), Some(0));
        assert_eq!(lang_match_rank("de-DE", "de-DE"), Some(0));
        assert_eq!(lang_match_rank("en-US", "en-us"), Some(0));
    }

    #[test]
    fn separator_insensitive_exact_is_tier_one() {
        // es-ES, then esES — the hyphen-less form ranks just below exact.
        assert_eq!(lang_match_rank("es-ES", "esES"), Some(1));
        assert_eq!(lang_match_rank("zh-Hans-CN", "zhHansCN"), Some(1));
        // For a bare request there is no separate hyphen-less form.
        assert_eq!(lang_match_rank("de", "de"), Some(0));
    }

    #[test]
    fn bare_primary_and_regional_siblings_share_tier_two() {
        // es-ES → es, and es-ES → es-AR / es-MX are all tier 2 ("es or es*").
        assert_eq!(lang_match_rank("es-ES", "es"), Some(2));
        assert_eq!(lang_match_rank("es-ES", "es-AR"), Some(2));
        assert_eq!(lang_match_rank("es-ES", "es-MX"), Some(2));
        // Bare request extends to any regional variant.
        assert_eq!(lang_match_rank("de", "de-CH"), Some(2));
        assert_eq!(lang_match_rank("fr", "fr-FR"), Some(2));
        // SNOMED RF2 ships bare codes: a de-DE request must accept stored `de`.
        assert_eq!(lang_match_rank("de-DE", "de"), Some(2));
        assert_eq!(lang_match_rank("zh-Hans-CN", "zh"), Some(2));
        // No subtag boundary — must not match.
        assert_eq!(lang_match_rank("de", "den"), None);
    }

    #[test]
    fn unrelated_languages_do_not_match() {
        assert_eq!(lang_match_rank("de", "en"), None);
        assert_eq!(lang_match_rank("de-DE", "en-US"), None);
        assert!(!lang_matches("sv-SE", "da"));
        // A region-specific request must not match a *different* region when an
        // unrelated primary is involved.
        assert_eq!(lang_match_rank("es-ES", "en-US"), None);
    }

    #[test]
    fn best_index_prefers_rank_then_order() {
        // Exact beats dialect-extension regardless of order.
        let langs = [Some("de-CH"), Some("de")];
        assert_eq!(best_lang_match_index("de", langs), Some(1));
        // Equal ranks keep the earliest (preferred-first ordering).
        let langs = [Some("de"), Some("de")];
        assert_eq!(best_lang_match_index("de", langs), Some(0));
        let langs = [Some("en"), None, Some("fr")];
        assert_eq!(best_lang_match_index("fr-FR", langs), Some(2));
        assert_eq!(best_lang_match_index("ja", langs), None);
    }
}
