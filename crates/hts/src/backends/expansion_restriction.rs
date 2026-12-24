//! What an expansion leaves out at the caller's request, and the rule that
//! one code is listed once.
//!
//! `activeOnly` and `excludeNotForUI` describe the expansion itself, not a
//! view of one page of it: `expansion.total` is the number of codes the
//! expansion holds once the inactive (resp. not-selectable) codes are gone,
//! and `count`/`offset` page through that same list. A backend therefore
//! applies the restriction to the whole code list **before** it counts or
//! pages, never to the page it is about to return. The helpers here are the
//! pieces both backends share so they cannot drift apart.

use std::collections::{HashMap, HashSet};

use crate::traits::ConceptExpansionFlags;
use crate::types::{ExpandRequest, ExpansionContains};

/// The codes a request asks the expansion to leave out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ExpansionRestriction {
    /// `activeOnly=true`, or `compose.inactive = false`: no inactive codes.
    pub active_only: bool,
    /// `excludeNotForUI=true`: no abstract (`notSelectable`) codes.
    pub exclude_not_for_ui: bool,
}

impl ExpansionRestriction {
    pub(crate) fn of(req: &ExpandRequest) -> Self {
        Self {
            active_only: req.active_only,
            exclude_not_for_ui: req.exclude_not_for_ui,
        }
    }

    /// True when the request restricts the expansion at all.
    pub(crate) fn any(self) -> bool {
        self.active_only || self.exclude_not_for_ui
    }

    /// True when a code with these flags is left out.
    pub(crate) fn drops(self, flags: ConceptExpansionFlags) -> bool {
        (self.active_only && flags.inactive) || (self.exclude_not_for_ui && flags.is_abstract)
    }

    /// The key under which the restricted form of a cached expansion is kept,
    /// next to the unrestricted one. `\u{1}` cannot occur in a canonical URL
    /// or in a hash, so the key cannot name another expansion.
    #[cfg(feature = "sqlite")]
    pub(crate) fn variant_key(self, base: &str) -> String {
        format!(
            "{base}\u{1}restrict:{}{}",
            if self.active_only { "a" } else { "" },
            if self.exclude_not_for_ui { "n" } else { "" },
        )
    }

    /// Mixed into a numeric cache key, for the caches that hash theirs.
    #[cfg(feature = "postgres")]
    pub(crate) fn variant_hash(self, base: u64) -> u64 {
        let salt: u64 = match (self.active_only, self.exclude_not_for_ui) {
            (false, false) => return base,
            (true, false) => 0x9E37_79B9_7F4A_7C15,
            (false, true) => 0xC2B2_AE3D_27D4_EB4F,
            (true, true) => 0x1656_67B1_9E37_79F9,
        };
        (base ^ salt)
            .rotate_left(17)
            .wrapping_mul(0x0000_0100_0000_01B3)
    }
}

/// `(system, code)` of every code the restriction leaves out.
pub(crate) type DroppedCodes = HashSet<(String, String)>;

/// Keep the first occurrence of each code.
///
/// Two includes that bring in the same code of the same code system version
/// contribute it once: an expansion is a set. Entries of different versions
/// of one code system are distinct (the `overload` value sets list both); an
/// entry without a version stands for whichever version the others name.
pub(crate) fn dedupe_expansion(codes: &mut Vec<ExpansionContains>) {
    if codes.len() < 2 {
        return;
    }
    let mut seen: HashMap<(&str, &str), Vec<Option<&str>>> = HashMap::with_capacity(codes.len());
    let mut keep: Vec<bool> = Vec::with_capacity(codes.len());
    let mut any_dropped = false;
    for c in codes.iter() {
        let versions = seen
            .entry((c.system.as_str(), c.code.as_str()))
            .or_default();
        let version = c.version.as_deref();
        let repeat = versions
            .iter()
            .any(|v| v.is_none() || version.is_none() || *v == version);
        if repeat {
            any_dropped = true;
        } else {
            versions.push(version);
        }
        keep.push(!repeat);
    }
    if !any_dropped {
        return;
    }
    drop(seen);
    let mut keep = keep.into_iter();
    codes.retain(|_| keep.next().unwrap_or(true));
}

/// Remove the dropped codes from a flat code list.
pub(crate) fn retain_kept(codes: &mut Vec<ExpansionContains>, dropped: &DroppedCodes) {
    if dropped.is_empty() {
        return;
    }
    // The lookup key is built in a reused buffer pair, so a large list costs
    // no allocation per code that stays.
    let mut key = (String::new(), String::new());
    codes.retain(|c| {
        key.0.clear();
        key.0.push_str(&c.system);
        key.1.clear();
        key.1.push_str(&c.code);
        !dropped.contains(&key)
    });
}

/// Remove the dropped codes from a tree, moving the children of a removed
/// node up to where it stood: an inactive parent does not hide its active
/// children.
pub(crate) fn splice_dropped(
    tree: Vec<ExpansionContains>,
    dropped: &DroppedCodes,
) -> Vec<ExpansionContains> {
    if dropped.is_empty() {
        return tree;
    }
    let mut out: Vec<ExpansionContains> = Vec::with_capacity(tree.len());
    for mut entry in tree {
        let children = splice_dropped(std::mem::take(&mut entry.contains), dropped);
        if dropped.contains(&(entry.system.clone(), entry.code.clone())) {
            out.extend(children);
        } else {
            entry.contains = children;
            out.push(entry);
        }
    }
    out
}

/// How many of `codes` the restriction keeps.
pub(crate) fn count_kept(codes: &[ExpansionContains], dropped: &DroppedCodes) -> u32 {
    if dropped.is_empty() {
        return codes.len() as u32;
    }
    codes
        .iter()
        .filter(|c| !dropped.contains(&(c.system.clone(), c.code.clone())))
        .count() as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(system: &str, version: Option<&str>, code: &str) -> ExpansionContains {
        ExpansionContains {
            system: system.to_string(),
            version: version.map(str::to_string),
            code: code.to_string(),
            display: None,
            is_abstract: None,
            inactive: None,
            designations: vec![],
            properties: vec![],
            extensions: vec![],
            contains: vec![],
        }
    }

    fn codes(list: &[ExpansionContains]) -> Vec<(&str, Option<&str>)> {
        list.iter()
            .map(|c| (c.code.as_str(), c.version.as_deref()))
            .collect()
    }

    #[test]
    fn a_code_two_includes_bring_in_is_listed_once() {
        let mut list = vec![
            entry("s", Some("1"), "a"),
            entry("s", Some("1"), "b"),
            entry("s", Some("1"), "b"),
            entry("s", Some("1"), "c"),
            entry("s", Some("1"), "a"),
        ];
        dedupe_expansion(&mut list);
        assert_eq!(
            codes(&list),
            vec![("a", Some("1")), ("b", Some("1")), ("c", Some("1"))]
        );
    }

    #[test]
    fn the_same_code_of_two_versions_or_two_systems_stays() {
        let mut list = vec![
            entry("s", Some("1"), "a"),
            entry("s", Some("2"), "a"),
            entry("t", Some("1"), "a"),
        ];
        dedupe_expansion(&mut list);
        assert_eq!(list.len(), 3);
    }

    #[test]
    fn an_entry_without_a_version_repeats_a_versioned_one() {
        let mut list = vec![
            entry("s", Some("1"), "a"),
            entry("s", None, "a"),
            entry("s", None, "b"),
            entry("s", Some("1"), "b"),
        ];
        dedupe_expansion(&mut list);
        assert_eq!(codes(&list), vec![("a", Some("1")), ("b", None)]);
    }

    #[test]
    fn a_restriction_drops_only_what_it_names() {
        let inactive = ConceptExpansionFlags {
            is_abstract: false,
            inactive: true,
        };
        let abstract_ = ConceptExpansionFlags {
            is_abstract: true,
            inactive: false,
        };
        let none = ExpansionRestriction::default();
        let active = ExpansionRestriction {
            active_only: true,
            exclude_not_for_ui: false,
        };
        let ui = ExpansionRestriction {
            active_only: false,
            exclude_not_for_ui: true,
        };
        assert!(!none.any() && !none.drops(inactive) && !none.drops(abstract_));
        assert!(active.drops(inactive) && !active.drops(abstract_));
        assert!(ui.drops(abstract_) && !ui.drops(inactive));
        assert!(!active.drops(ConceptExpansionFlags::default()));
    }

    #[test]
    fn each_restriction_has_its_own_cache_key() {
        let all = [(false, false), (true, false), (false, true), (true, true)].map(
            |(active_only, exclude_not_for_ui)| ExpansionRestriction {
                active_only,
                exclude_not_for_ui,
            },
        );
        #[cfg(feature = "sqlite")]
        {
            let strings: HashSet<String> = all.iter().map(|r| r.variant_key("k")).collect();
            assert_eq!(strings.len(), 4);
        }
        #[cfg(feature = "postgres")]
        {
            let hashes: HashSet<u64> = all.iter().map(|r| r.variant_hash(42)).collect();
            assert_eq!(hashes.len(), 4);
            assert_eq!(all[0].variant_hash(42), 42);
        }
        assert!(!all[0].any() && all[1..].iter().all(|r| r.any()));
    }

    #[test]
    fn splicing_a_tree_promotes_the_children_of_a_removed_node() {
        let mut parent = entry("s", None, "p");
        let mut mid = entry("s", None, "m");
        mid.contains = vec![entry("s", None, "c1"), entry("s", None, "c2")];
        parent.contains = vec![mid, entry("s", None, "x")];
        let dropped: DroppedCodes = [("s".to_string(), "m".to_string())].into_iter().collect();

        let flat = vec![entry("s", None, "p"), entry("s", None, "m")];
        assert_eq!(count_kept(&flat, &dropped), 1);

        let tree = splice_dropped(vec![parent], &dropped);

        assert_eq!(tree.len(), 1);
        let children: Vec<&str> = tree[0].contains.iter().map(|c| c.code.as_str()).collect();
        assert_eq!(children, vec!["c1", "c2", "x"]);
    }

    #[test]
    fn retaining_keeps_the_order_of_what_stays() {
        let mut list = vec![
            entry("s", None, "a"),
            entry("s", None, "b"),
            entry("t", None, "b"),
            entry("s", None, "c"),
        ];
        let dropped: DroppedCodes = [("s".to_string(), "b".to_string())].into_iter().collect();
        retain_kept(&mut list, &dropped);
        let left: Vec<(&str, &str)> = list
            .iter()
            .map(|c| (c.system.as_str(), c.code.as_str()))
            .collect();
        assert_eq!(left, vec![("s", "a"), ("t", "b"), ("s", "c")]);
    }
}
