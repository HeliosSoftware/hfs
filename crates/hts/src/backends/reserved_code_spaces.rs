//! What both backends remember about the reserved code spaces of the stored
//! code systems (`CodeSystemOperations::reserved_code_spaces`).
//!
//! The answer for a code system version is read from its resource once and
//! kept until the next write: `$expand` asks for it for every code system a
//! value set includes, and `$validate-code` and `$lookup` for every code the
//! code system does not define.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use crate::traits::ReservedCodeSpaces;

/// Most code system versions whose answer is remembered.
const MAX_ENTRIES: usize = 1024;

/// Most remembered code system versions that do reserve code spaces. Their
/// entries hold compiled patterns, each as large as
/// `traits::reserved_code_space::PATTERN_SIZE_LIMIT` allows.
const MAX_ENTRIES_WITH_SPACES: usize = 64;

/// Longest `url` plus `version`, in bytes, that is remembered. Both come from
/// the request.
const MAX_KEY_BYTES: usize = 1024;

type Key = (String, Option<String>);

/// `None` for a code system that is not stored.
type Entry = Option<Arc<ReservedCodeSpaces>>;

#[derive(Default)]
pub(crate) struct ReservedCodeSpaceCache {
    entries: RwLock<HashMap<Key, Entry>>,
}

impl ReservedCodeSpaceCache {
    /// The remembered answer for `url` at `version`, if there is one.
    pub(crate) fn get(&self, url: &str, version: Option<&str>) -> Option<Entry> {
        let entries = self.entries.read().ok()?;
        // Looked up without allocating a key for the common case of a miss
        // on an empty cache.
        if entries.is_empty() {
            return None;
        }
        entries
            .get(&(url.to_string(), version.map(str::to_string)))
            .cloned()
    }

    /// Remembers `entry` for `url` at `version`. A cache that is full is
    /// emptied first: the entries are cheap to read again.
    ///
    /// Nothing is remembered for a request that has been dropped, whose
    /// statement may have been interrupted.
    pub(crate) fn put(&self, url: &str, version: Option<&str>, entry: &Entry) {
        if url.len() + version.map_or(0, str::len) > MAX_KEY_BYTES
            || super::request_scope::cancelled()
        {
            return;
        }
        // Said when the answer is first remembered, so once per write and
        // not once per request.
        if let Some(spaces) = entry.as_ref().filter(|spaces| !spaces.complete) {
            tracing::warn!(
                code_system = %url,
                version = version.unwrap_or_default(),
                used = spaces.len(),
                "A reserved code space of the code system is not used: its pattern is missing, \
                 too long or not a regular expression, or the code system has too many"
            );
        }
        let Ok(mut entries) = self.entries.write() else {
            return;
        };
        let reserves = |entry: &Entry| entry.as_ref().is_some_and(|spaces| !spaces.is_empty());
        let full = entries.len() >= MAX_ENTRIES
            || (reserves(entry)
                && entries.values().filter(|held| reserves(held)).count()
                    >= MAX_ENTRIES_WITH_SPACES);
        if full {
            entries.clear();
        }
        entries.insert(
            (url.to_string(), version.map(str::to_string)),
            entry.clone(),
        );
    }

    /// Forgets everything: a code system was written.
    pub(crate) fn clear(&self) {
        if let Ok(mut entries) = self.entries.write() {
            entries.clear();
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries
            .read()
            .map(|entries| entries.len())
            .unwrap_or(0)
    }
}

/// The code system versions an enumerated compose lists codes of: the
/// `(system, version)` of every include that has a `concept` list, each once.
///
/// The enumerated fast path of a paged `$expand` builds its page from the
/// codes as the compose lists them. It must not do that for a code system
/// that reserves code spaces: which listed codes are in the value set, with
/// what display and in which order, is then decided by the full expansion,
/// and a page must be a page of that.
pub(crate) fn enumerated_systems(compose: &serde_json::Value) -> Vec<(&str, Option<&str>)> {
    let mut systems: Vec<(&str, Option<&str>)> = Vec::new();
    for include in compose["include"].as_array().into_iter().flatten() {
        if include["concept"].as_array().is_none_or(|c| c.is_empty()) {
            continue;
        }
        let Some(system) = include["system"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        let key = (system, include["version"].as_str());
        if !systems.contains(&key) {
            systems.push(key);
        }
    }
    systems
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn reserving() -> Entry {
        Some(Arc::new(ReservedCodeSpaces::from_code_system(&json!({
            "resourceType": "CodeSystem", "url": "http://example.org/cs",
            "extension": [{
                "url": crate::traits::RESERVED_CODE_SPACE_EXTENSION_URL,
                "extension": [{"url": "reservedCodeSpace", "valueString": "X.+"}]
            }]
        }))))
    }

    #[test]
    fn an_answer_is_remembered_per_version_until_cleared() {
        let cache = ReservedCodeSpaceCache::default();
        assert!(cache.get("http://example.org/cs", None).is_none());
        cache.put("http://example.org/cs", None, &None);
        cache.put("http://example.org/cs", Some("1"), &reserving());
        // A code system that is not stored is remembered as such.
        assert!(matches!(
            cache.get("http://example.org/cs", None),
            Some(None)
        ));
        let held = cache
            .get("http://example.org/cs", Some("1"))
            .unwrap()
            .unwrap();
        assert!(held.space_of("X1").is_some());
        assert!(cache.get("http://example.org/cs", Some("2")).is_none());
        cache.clear();
        assert!(cache.get("http://example.org/cs", Some("1")).is_none());
    }

    #[test]
    fn the_cache_stays_within_its_bounds() {
        let cache = ReservedCodeSpaceCache::default();
        for n in 0..MAX_ENTRIES * 2 + 10 {
            cache.put(&format!("http://example.org/{n}"), None, &None);
            assert!(cache.len() <= MAX_ENTRIES);
        }
        cache.clear();
        for n in 0..MAX_ENTRIES_WITH_SPACES * 2 + 10 {
            cache.put(&format!("http://example.org/{n}"), None, &reserving());
            assert!(cache.len() <= MAX_ENTRIES_WITH_SPACES);
        }
        // A key the request made too long is not kept.
        cache.clear();
        cache.put(&"u".repeat(MAX_KEY_BYTES + 1), None, &None);
        cache.put(&"u".repeat(MAX_KEY_BYTES), Some("v"), &None);
        assert_eq!(cache.len(), 0);
    }
}
