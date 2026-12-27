//! What the backend response memos share: their keys, their byte budget and
//! what each stored answer is charged against it.
//!
//! The memos are [`BoundedCache`]s, so a full one evicts instead of refusing
//! every later key, and none retains more than its budget however large the
//! answers in it are.

use std::mem::size_of;
use std::sync::{Arc, RwLock};

use serde::Serialize;

use crate::state::{BoundedCache, CacheCost};
use crate::types::{LookupRequest, LookupResponse};
#[cfg(feature = "postgres")]
use crate::types::{SubsumesResponse, TranslateResponse};

/// Bytes one response memo may retain, keys included.
pub(crate) const RESPONSE_CACHE_BUDGET_BYTES: usize = 64 * 1024 * 1024;

/// Backend answers by [`cache_key`].
pub type ResponseCache<T> = Arc<RwLock<BoundedCache<String, Arc<T>>>>;

/// An empty memo of at most `max_entries` answers and
/// [`RESPONSE_CACHE_BUDGET_BYTES`].
pub(crate) fn response_cache<T: CacheCost>(max_entries: usize) -> ResponseCache<T> {
    Arc::new(RwLock::new(BoundedCache::new(
        max_entries,
        RESPONSE_CACHE_BUDGET_BYTES,
    )))
}

/// The stored answer for `key`, if any.
pub(crate) fn recall<T: CacheCost>(cache: &ResponseCache<T>, key: &str) -> Option<Arc<T>> {
    cache.read().ok()?.get(key).cloned()
}

/// Stores `answer` under `key`, unless the request it was computed for has
/// been dropped: its statements may have been interrupted, and `answer` may
/// come from one that was (see [`super::request_scope`]). A key that is
/// already stored keeps its answer.
///
/// Measuring and freeing an answer take time in proportion to its size, so
/// both are done without the lock.
pub(crate) fn remember<T: CacheCost>(cache: &ResponseCache<T>, key: String, answer: Arc<T>) {
    if super::request_scope::cancelled() {
        return;
    }
    let bytes = answer.cache_cost();
    // The closure releases the lock when it returns, before the evicted
    // answers, and `answer` if it was refused, are dropped.
    let stored = cache
        .write()
        .map(|mut cache| cache.insert_measured(key, Arc::clone(&answer), bytes));
    drop(stored);
}

/// A fixed-size cache key for `inputs`, everything that decides the cached
/// answer. Serializing them keeps the parts apart whatever characters they
/// hold, and SHA-256 keeps a caller from finding a second set of inputs that
/// is answered with the first one's entry. A map among the inputs must be
/// ordered.
pub(crate) fn cache_key(inputs: &impl Serialize) -> String {
    super::sha256_hex(&serde_json::to_vec(inputs).unwrap_or_default())
}

/// The key of a `$lookup` answer, or `None` when it must not be stored: with
/// `useSupplement` the answer depends on how the supplements resolve.
pub(crate) fn lookup_cache_key(req: &LookupRequest) -> Option<String> {
    if !req.use_supplements.is_empty() {
        return None;
    }
    let mut properties: Vec<&String> = req.properties.iter().collect();
    properties.sort();
    Some(cache_key(&(
        &req.selected_code_system_id,
        &req.system,
        &req.code,
        &req.version,
        &req.display_language,
        &req.date,
        properties,
    )))
}

/// Bytes of an optional string.
pub(super) fn text(value: &Option<String>) -> usize {
    value.as_ref().map_or(0, String::len)
}

impl CacheCost for LookupResponse {
    fn cache_cost(&self) -> usize {
        let properties = self.properties.iter().map(|p| {
            size_of_val(p)
                + p.code.len()
                + p.value_type.len()
                + p.value.len()
                + text(&p.description)
        });
        let designations = self.designations.iter().map(|d| {
            size_of_val(d)
                + text(&d.language)
                + text(&d.use_system)
                + text(&d.use_code)
                + d.value.len()
        });
        size_of::<Self>()
            + self.name.len()
            + text(&self.version)
            + text(&self.display)
            + text(&self.default_display)
            + text(&self.definition)
            + properties.sum::<usize>()
            + designations.sum::<usize>()
    }
}

#[cfg(feature = "postgres")]
impl CacheCost for TranslateResponse {
    fn cache_cost(&self) -> usize {
        let strings = |values: &[String]| {
            values
                .iter()
                .map(|value| size_of_val(value) + value.len())
                .sum::<usize>()
        };
        // `dependsOn` and `product` are free-form JSON: their text stands for
        // their size.
        let json = |values: &[serde_json::Value]| {
            values
                .iter()
                .map(|value| size_of_val(value) + value.to_string().len())
                .sum::<usize>()
        };
        let matches = self.matches.iter().map(|m| {
            size_of_val(m)
                + m.equivalence.len()
                + m.concept_system.len()
                + m.concept_code.len()
                + text(&m.concept_display)
                + text(&m.concept_version)
                + text(&m.source)
                + text(&m.map_version)
                + text(&m.source_system)
                + text(&m.source_code)
                + text(&m.source_version)
                + text(&m.source_comment)
                + text(&m.target_comment)
                + json(&m.depends_on)
                + json(&m.product)
                + strings(&m.via)
        });
        let issues = self.issues.iter().map(|i| {
            size_of_val(i)
                + i.message_id.len()
                + i.code.len()
                + i.tx_issue_type.len()
                + i.text.len()
        });
        size_of::<Self>()
            + text(&self.message)
            + matches.sum::<usize>()
            + issues.sum::<usize>()
            + strings(&self.errors)
            + strings(&self.used_concept_maps)
    }
}

#[cfg(feature = "postgres")]
impl CacheCost for SubsumesResponse {
    fn cache_cost(&self) -> usize {
        size_of::<Self>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::PropertyValue;

    fn answer(bytes: usize) -> Arc<LookupResponse> {
        Arc::new(LookupResponse {
            name: "n".into(),
            version: None,
            display: None,
            default_display: None,
            definition: None,
            properties: vec![PropertyValue {
                code: "note".into(),
                value_type: "string".into(),
                value: "x".repeat(bytes),
                description: None,
            }],
            designations: vec![],
            not_selectable: false,
        })
    }

    #[test]
    fn a_memo_stays_within_its_bytes_and_keeps_admitting() {
        let cache = response_cache::<LookupResponse>(16_384);
        let mib = 1024 * 1024;
        for i in 0..100 {
            remember(&cache, format!("k{i}"), answer(mib));
            assert!(recall(&cache, &format!("k{i}")).is_some(), "newest key");
        }
        let cache = cache.read().unwrap();
        assert!(cache.bytes() <= RESPONSE_CACHE_BUDGET_BYTES);
        assert!(cache.len() < 64, "{} answers of 1 MiB", cache.len());
    }

    #[test]
    fn a_memo_stores_nothing_for_an_abandoned_request() {
        let cache = response_cache::<LookupResponse>(8);
        {
            let _abandoned = crate::backends::request_scope::abandoned_for_test();
            remember(&cache, "k".into(), answer(1));
        }
        assert!(recall(&cache, "k").is_none());
    }

    /// Counts how often it is measured and freed, and how often the memo was
    /// locked meanwhile.
    struct Probe {
        cache: std::sync::Weak<RwLock<BoundedCache<String, Arc<Probe>>>>,
        calls: Arc<std::sync::Mutex<(usize, usize)>>,
    }

    impl Probe {
        fn note(&self) {
            // `None` while the memo itself is being dropped.
            let Some(cache) = self.cache.upgrade() else {
                return;
            };
            let mut calls = self.calls.lock().unwrap();
            calls.0 += 1;
            calls.1 += usize::from(cache.try_write().is_err());
        }
    }

    impl CacheCost for Probe {
        fn cache_cost(&self) -> usize {
            self.note();
            1
        }
    }

    impl Drop for Probe {
        fn drop(&mut self) {
            self.note();
        }
    }

    #[test]
    fn answers_are_measured_and_freed_without_the_lock() {
        let cache = response_cache::<Probe>(1);
        let calls = Arc::new(std::sync::Mutex::new((0, 0)));
        let probe = || {
            Arc::new(Probe {
                cache: Arc::downgrade(&cache),
                calls: Arc::clone(&calls),
            })
        };
        let first = Arc::downgrade(&{
            let first = probe();
            remember(&cache, "a".into(), Arc::clone(&first));
            first
        });
        assert_eq!(*calls.lock().unwrap(), (1, 0), "stored");

        remember(&cache, "a".into(), probe());
        assert_eq!(*calls.lock().unwrap(), (3, 0), "refused");
        assert!(
            std::ptr::eq(first.as_ptr(), Arc::as_ptr(&recall(&cache, "a").unwrap())),
            "a stored key keeps its answer"
        );

        remember(&cache, "b".into(), probe());
        assert_eq!(*calls.lock().unwrap(), (5, 0), "evicts the first");
        assert!(recall(&cache, "a").is_none());
        assert!(recall(&cache, "b").is_some());
    }

    #[test]
    fn lookup_keys_keep_their_parts_apart() {
        let request = |system: &str, code: &str, properties: &[&str]| LookupRequest {
            system: system.into(),
            code: code.into(),
            properties: properties.iter().map(|p| p.to_string()).collect(),
            ..Default::default()
        };
        let key = |req: LookupRequest| lookup_cache_key(&req).unwrap();
        assert_ne!(
            key(request("http://x", "a|b", &[])),
            key(request("http://x|a", "b", &[]))
        );
        assert_ne!(
            key(request("s", "c", &["a", "b"])),
            key(request("s", "c", &["a,b"]))
        );
        assert_eq!(
            key(request("s", "c", &["a", "b"])),
            key(request("s", "c", &["b", "a"]))
        );
        let supplemented = LookupRequest {
            use_supplements: vec!["http://x/supplement".into()],
            ..request("s", "c", &[])
        };
        assert!(lookup_cache_key(&supplemented).is_none());
    }
}
