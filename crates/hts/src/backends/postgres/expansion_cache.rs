//! Computed ValueSet expansions, kept in memory and computed once.
//!
//! Each entry is the full, unfiltered code list of one compose under one set
//! of version pins; a request filters and pages it in memory. A request whose
//! expansion is already being computed waits for that computation instead of
//! starting its own, whether or not the result is kept afterwards.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::OnceCell;

use crate::backends::response_cache::{ResponseCache, recall};
use crate::error::HtsError;
use crate::state::BoundedCache;
use crate::types::ExpansionContains;

/// Most expansions kept.
const MAX_ENTRIES: usize = 16_384;

/// Bytes the kept expansions may hold together.
const BUDGET_BYTES: usize = 256 * 1024 * 1024;

type Codes = Arc<Vec<ExpansionContains>>;
type Cell = Arc<OnceCell<Codes>>;

/// The cache; clones share it.
#[derive(Clone)]
pub(crate) struct ExpansionCache {
    ready: ResponseCache<Vec<ExpansionContains>>,
    /// Expansions some request is computing or waiting for right now. Lock it
    /// before `ready` when both are needed.
    in_flight: Arc<Mutex<HashMap<String, Cell>>>,
}

impl ExpansionCache {
    pub(super) fn new() -> Self {
        Self::with_budget(BUDGET_BYTES)
    }

    fn with_budget(bytes: usize) -> Self {
        Self {
            ready: Arc::new(std::sync::RwLock::new(BoundedCache::new(
                MAX_ENTRIES,
                bytes,
            ))),
            in_flight: Arc::default(),
        }
    }

    /// The kept expansion for `key`. Needs no connection and never waits.
    pub(super) fn get(&self, key: &str) -> Option<Codes> {
        recall(&self.ready, key)
    }

    /// The expansion for `key`: kept, being computed by another request, or
    /// computed here by `compute`. It is kept only when it holds at most
    /// `keep_limit` codes, so that paging over a large system does not leave
    /// the whole system in memory.
    ///
    /// An error is answered to the request that ran into it; one waiting for
    /// the same key then computes for itself.
    pub(super) async fn get_or_compute(
        &self,
        key: &str,
        keep_limit: Option<u32>,
        compute: impl Future<Output = Result<Vec<ExpansionContains>, HtsError>>,
    ) -> Result<Codes, HtsError> {
        if let Some(codes) = self.get(key) {
            return Ok(codes);
        }
        let cell = Arc::clone(self.in_flight().entry(key.to_owned()).or_default());
        let _waiting = Waiting {
            cache: self,
            key,
            cell: &cell,
        };
        let mut computed = false;
        let codes = cell
            .get_or_try_init(|| async {
                let codes = compute.await?;
                computed = true;
                Ok::<_, HtsError>(Arc::new(codes))
            })
            .await?
            .clone();
        if computed && keep_limit.is_none_or(|limit| codes.len() <= limit as usize) {
            // A cell `clear` has dropped was computed from content that has
            // changed since.
            let in_flight = self.in_flight();
            if in_flight.get(key).is_some_and(|c| Arc::ptr_eq(c, &cell))
                && let Ok(mut ready) = self.ready.write()
            {
                ready.insert(key.to_owned(), Arc::clone(&codes));
            }
        }
        Ok(codes)
    }

    /// Drops every expansion, including those still being computed.
    pub(super) fn clear(&self) {
        let mut in_flight = self.in_flight();
        in_flight.clear();
        if let Ok(mut ready) = self.ready.write() {
            ready.clear();
        }
    }

    fn in_flight(&self) -> MutexGuard<'_, HashMap<String, Cell>> {
        self.in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// One request's interest in a cell. The last one to leave takes the cell off
/// the in-flight map, also when the request failed or was dropped.
struct Waiting<'a> {
    cache: &'a ExpansionCache,
    key: &'a str,
    cell: &'a Cell,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut in_flight = self.cache.in_flight();
        // Cells are only cloned under this lock: the map's reference and this
        // request's are the last two.
        if Arc::strong_count(self.cell) == 2
            && in_flight
                .get(self.key)
                .is_some_and(|cell| Arc::ptr_eq(cell, self.cell))
        {
            in_flight.remove(self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn codes(n: usize) -> Vec<ExpansionContains> {
        (0..n)
            .map(|i| ExpansionContains {
                system: "http://example.org/cs".into(),
                version: None,
                code: format!("c{i}"),
                display: None,
                is_abstract: None,
                inactive: None,
                designations: vec![],
                properties: vec![],
                extensions: vec![],
                contains: vec![],
            })
            .collect()
    }

    #[tokio::test]
    async fn only_expansions_within_the_limit_are_kept() {
        let cache = ExpansionCache::new();
        for (key, size, kept) in [("fits", 3, true), ("larger", 4, false)] {
            let answer = cache
                .get_or_compute(key, Some(3), async { Ok(codes(size)) })
                .await
                .unwrap();
            assert_eq!(answer.len(), size);
            assert_eq!(cache.get(key).is_some(), kept, "{key}");
        }
        assert!(cache.in_flight().is_empty());
    }

    #[tokio::test]
    async fn simultaneous_misses_compute_once_even_when_the_result_is_not_kept() {
        let cache = ExpansionCache::new();
        let runs = AtomicUsize::new(0);
        let request = || {
            cache.get_or_compute("k", Some(1), async {
                runs.fetch_add(1, Ordering::SeqCst);
                tokio::task::yield_now().await;
                Ok(codes(5))
            })
        };
        let answers = futures::future::join_all((0..10).map(|_| request())).await;
        assert!(answers.iter().all(|a| a.as_ref().unwrap().len() == 5));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert!(cache.get("k").is_none());
        assert!(cache.in_flight().is_empty());
    }

    #[tokio::test]
    async fn a_failed_or_dropped_request_leaves_nothing_behind() {
        let cache = ExpansionCache::new();
        let failed = cache
            .get_or_compute("k", None, async { Err(HtsError::Internal("no".into())) })
            .await;
        assert!(failed.is_err());
        assert!(cache.in_flight().is_empty());

        let pending = cache.get_or_compute("k", None, std::future::pending());
        assert!(futures::FutureExt::now_or_never(pending).is_none());
        assert!(cache.in_flight().is_empty());
        let answer = cache
            .get_or_compute("k", None, async { Ok(codes(1)) })
            .await;
        assert_eq!(answer.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_expansion_computed_across_a_clear_is_not_kept() {
        let cache = ExpansionCache::new();
        let answer = cache
            .get_or_compute("k", None, async {
                cache.clear();
                Ok(codes(1))
            })
            .await;
        assert_eq!(answer.unwrap().len(), 1);
        assert!(cache.get("k").is_none());
        assert!(cache.in_flight().is_empty());
    }

    #[tokio::test]
    async fn the_kept_expansions_stay_within_the_byte_budget() {
        let budget = 1024 * 1024;
        let cache = ExpansionCache::with_budget(budget);
        for i in 0..20 {
            let key = format!("k{i}");
            cache
                .get_or_compute(&key, None, async { Ok(codes(1000)) })
                .await
                .unwrap();
            assert!(cache.get(&key).is_some(), "the newest one is kept");
        }
        let ready = cache.ready.read().unwrap();
        assert!(ready.len() < 20, "{} kept", ready.len());
        assert!(ready.bytes() <= budget);
    }
}
