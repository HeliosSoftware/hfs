//! Computed ValueSet expansions, kept in memory and computed once.
//!
//! Each entry is the full, unfiltered code list of one compose under one set
//! of version pins, as a [`CompactExpansion`]; a request filters and pages it
//! in memory. A request whose
//! expansion is already being computed waits for that computation instead of
//! starting its own, whether or not the result is kept afterwards.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::OnceCell;

use super::compact_expansion::CompactExpansion;
use crate::backends::response_cache::{ResponseCache, recall};
use crate::config::DEFAULT_EXPANSION_CACHE_BYTES;
use crate::error::HtsError;
use crate::state::{BoundedCache, CacheCost};
use crate::types::ExpansionContains;

/// Most expansions kept.
const MAX_ENTRIES: usize = 16_384;

type Codes = Arc<CompactExpansion>;
type Cell = Arc<OnceCell<Codes>>;

/// The cache; clones share it.
#[derive(Clone)]
pub(crate) struct ExpansionCache {
    ready: ResponseCache<CompactExpansion>,
    /// Expansions some request is computing or waiting for right now. Lock it
    /// before `ready` when both are needed.
    in_flight: Arc<Mutex<HashMap<String, Cell>>>,
}

impl ExpansionCache {
    pub(super) fn new() -> Self {
        Self::with_budget(DEFAULT_EXPANSION_CACHE_BYTES)
    }

    /// One expansion may take half of `bytes`, so that a single huge one does
    /// not empty the cache for itself.
    pub(super) fn with_budget(bytes: usize) -> Self {
        Self {
            ready: Arc::new(std::sync::RwLock::new(
                BoundedCache::new(MAX_ENTRIES, bytes).with_max_value_bytes(bytes / 2),
            )),
            in_flight: Arc::default(),
        }
    }

    /// The kept expansion for `key`. Needs no connection and never waits.
    pub(super) fn get(&self, key: &str) -> Option<Codes> {
        recall(&self.ready, key)
    }

    /// The expansion for `key`: kept, being computed by another request, or
    /// computed here by `compute`. It is kept however many codes it holds, so
    /// that the pages of a large one share one computation, unless it takes
    /// more than half of the cache's bytes.
    ///
    /// An error is answered to the request that ran into it; one waiting for
    /// the same key then computes for itself.
    pub(super) async fn get_or_compute(
        &self,
        key: &str,
        compute: impl Future<Output = Result<Vec<ExpansionContains>, HtsError>>,
    ) -> Result<Codes, HtsError> {
        if let Some(codes) = self.get(key) {
            return Ok(codes);
        }
        let waiting = self.wait(key);
        let cell = waiting.cell.as_ref().expect("held until dropped");
        let mut computed = false;
        let codes = cell
            .get_or_try_init(|| async {
                let codes = compute.await?;
                computed = true;
                Ok::<_, HtsError>(Arc::new(codes.into()))
            })
            .await?
            .clone();
        if computed {
            // Measured before and freed after the locks: an expansion may be
            // large, and all requests go through these locks.
            let bytes = codes.cache_cost();
            let evicted = self.keep(key, cell, &codes, bytes);
            drop(evicted);
        }
        Ok(codes)
    }

    /// Joins the computation in flight for `key`, or opens one.
    fn wait<'a>(&'a self, key: &'a str) -> Waiting<'a> {
        let cell = Arc::clone(self.in_flight().entry(key.to_owned()).or_default());
        Waiting {
            cache: self,
            key,
            cell: Some(cell),
        }
    }

    /// The expansion for `key`, computed by `derive` from `base`, the one for
    /// `base_key`. It is not kept when `base` is no longer the kept expansion:
    /// the content may have changed since `base` was computed.
    pub(super) async fn get_or_derive(
        &self,
        key: &str,
        (base_key, base): (&str, &Codes),
        derive: impl Future<Output = Result<Vec<ExpansionContains>, HtsError>>,
    ) -> Result<Codes, HtsError> {
        self.get_or_compute(key, async {
            // The cell for `key` is in flight by now, so a `clear` after this
            // check drops it.
            if !self
                .get(base_key)
                .is_some_and(|kept| Arc::ptr_eq(&kept, base))
            {
                self.in_flight().remove(key);
            }
            derive.await
        })
        .await
    }

    /// Keeps `codes`, computed in `cell`, and returns what made room for it.
    fn keep(&self, key: &str, cell: &Cell, codes: &Codes, bytes: usize) -> Vec<(String, Codes)> {
        // A cell `clear` has dropped was computed from content that has
        // changed since.
        let in_flight = self.in_flight();
        if in_flight.get(key).is_some_and(|c| Arc::ptr_eq(c, cell))
            && let Ok(mut ready) = self.ready.write()
        {
            return ready
                .insert_measured(key.to_owned(), Arc::clone(codes), bytes)
                .1;
        }
        Vec::new()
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
    /// This request's only reference to the cell; `None` once it has left.
    cell: Option<Cell>,
}

impl Waiting<'_> {
    /// Gives up this request's reference while `in_flight` is locked, so that
    /// the next one to leave does not count it. Returns the cell when this may
    /// have been the last reference: the caller frees it after the lock, as it
    /// may hold a large expansion.
    fn leave(&mut self, in_flight: &mut HashMap<String, Cell>) -> Option<Cell> {
        let cell = self.cell.take()?;
        if !in_flight
            .get(self.key)
            .is_some_and(|shared| Arc::ptr_eq(shared, &cell))
        {
            // Dropped from the map while it was computed.
            return Some(cell);
        }
        // Cells are only cloned and given up under this lock: the map's
        // reference and this request's are the last two.
        if Arc::strong_count(&cell) == 2 {
            return in_flight.remove(self.key);
        }
        None
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let cache = self.cache;
        // The lock is released at the end of this statement, before the cell
        // is freed.
        let cell = self.leave(&mut cache.in_flight());
        drop(cell);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ExpansionContainsDesignation;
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
    async fn an_expansion_derived_from_a_dropped_one_is_not_kept() {
        let cache = ExpansionCache::new();
        let base = cache.get_or_compute("k", async { Ok(codes(3)) }).await;
        let base = base.unwrap();
        let derive = || cache.get_or_derive("k active", ("k", &base), async { Ok(codes(2)) });
        cache.clear();
        assert_eq!(derive().await.unwrap().len(), 2);
        assert!(cache.get("k active").is_none());

        let base = cache.get_or_compute("k", async { Ok(codes(3)) }).await;
        let base = base.unwrap();
        let derived = cache.get_or_derive("k active", ("k", &base), async { Ok(codes(2)) });
        assert_eq!(derived.await.unwrap().len(), 2);
        assert!(cache.get("k active").is_some());
    }

    #[tokio::test]
    async fn only_expansions_within_the_entry_bytes_are_kept() {
        let large_designation = || {
            let mut expansion = codes(1);
            expansion[0].designations = vec![ExpansionContainsDesignation {
                language: None,
                use_system: None,
                use_code: None,
                value: "x".repeat(100_000),
                extensions: vec![],
            }];
            expansion
        };
        // The bytes decide, not the number of codes.
        for expansion in [codes(20_000), large_designation()] {
            let size = expansion.len();
            let bytes = Arc::new(CompactExpansion::from(expansion.clone())).cache_cost();
            for (entry_bytes, kept) in [(bytes, true), (bytes - 1, false)] {
                let cache = ExpansionCache::with_budget(2 * entry_bytes);
                let answer = cache
                    .get_or_compute("k", async { Ok(expansion.clone()) })
                    .await
                    .unwrap();
                assert_eq!(answer.len(), size);
                assert_eq!(cache.get("k").is_some(), kept, "{size} codes");
                assert!(cache.in_flight().is_empty());
            }
        }
    }

    /// Two requests that leave one right after the other, before the first
    /// one has run any further than releasing the lock.
    #[test]
    fn the_last_of_two_simultaneous_finishers_takes_the_cell_off_the_map() {
        let cache = ExpansionCache::with_budget(1);
        let (mut a, mut b) = (cache.wait("k"), cache.wait("k"));
        let expansion: Codes = Arc::new(codes(1).into());
        let cell = a.cell.as_ref().unwrap();
        assert!(cell.set(Arc::clone(&expansion)).is_ok());

        let mut in_flight = cache.in_flight();
        let left_by_a = a.leave(&mut in_flight);
        assert!(left_by_a.is_none() && in_flight.contains_key("k"));
        let left_by_b = b.leave(&mut in_flight);
        assert!(in_flight.is_empty());
        drop(in_flight);
        // The expansion outlives the lock and goes with what `leave` returned.
        assert_eq!(Arc::strong_count(&expansion), 2);
        drop(left_by_b);
        assert_eq!(Arc::strong_count(&expansion), 1);
    }

    #[test]
    fn leaving_a_cleared_cell_does_not_touch_the_one_that_replaced_it() {
        let cache = ExpansionCache::with_budget(1);
        let mut old = cache.wait("k");
        cache.clear();
        let new = cache.wait("k");
        let left = old.leave(&mut cache.in_flight());
        assert!(left.is_some(), "freed by the caller, after the lock");
        assert!(cache.in_flight().contains_key("k"));
        drop(new);
        assert!(cache.in_flight().is_empty());
    }

    #[test]
    fn concurrent_finishers_leave_nothing_in_flight() {
        const REQUESTS: usize = 4;
        let cache = ExpansionCache::with_budget(1);
        let together = std::sync::Barrier::new(REQUESTS);
        let left_behind = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..REQUESTS {
                scope.spawn(|| {
                    for _ in 0..20_000 {
                        together.wait();
                        let compute = async { Ok(codes(1)) };
                        let request = cache.get_or_compute("k", compute);
                        let answer = futures::executor::block_on(request);
                        assert_eq!(answer.unwrap().len(), 1);
                        // Every request has returned: one of them looks.
                        if together.wait().is_leader() {
                            left_behind.fetch_add(cache.in_flight().len(), Ordering::SeqCst);
                        }
                    }
                });
            }
        });
        assert_eq!(left_behind.into_inner(), 0);
    }

    #[tokio::test]
    async fn simultaneous_misses_compute_once_even_when_the_result_is_not_kept() {
        let cache = ExpansionCache::with_budget(1);
        let runs = AtomicUsize::new(0);
        let request = || {
            cache.get_or_compute("k", async {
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
            .get_or_compute("k", async { Err(HtsError::Internal("no".into())) })
            .await;
        assert!(failed.is_err());
        assert!(cache.in_flight().is_empty());

        let pending = cache.get_or_compute("k", std::future::pending());
        assert!(futures::FutureExt::now_or_never(pending).is_none());
        assert!(cache.in_flight().is_empty());
        let answer = cache.get_or_compute("k", async { Ok(codes(1)) }).await;
        assert_eq!(answer.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_expansion_computed_across_a_clear_is_not_kept() {
        let cache = ExpansionCache::new();
        let answer = cache
            .get_or_compute("k", async {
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
        let budget = 256 * 1024;
        let cache = ExpansionCache::with_budget(budget);
        for i in 0..20 {
            let key = format!("k{i}");
            cache
                .get_or_compute(&key, async { Ok(codes(1000)) })
                .await
                .unwrap();
            assert!(cache.get(&key).is_some(), "the newest one is kept");
        }
        let ready = cache.ready.read().unwrap();
        assert!(ready.len() < 20, "{} kept", ready.len());
        assert!(ready.bytes() <= budget);
    }

    #[tokio::test]
    async fn a_budget_holds_over_twice_the_codes_of_plain_lists() {
        let snomed = |i: usize| ExpansionContains {
            system: "http://snomed.info/sct".into(),
            version: Some("http://snomed.info/sct/900000000000207008/version/20250101".into()),
            code: format!("{}", 100_000_000 + i),
            display: Some(format!("Structure of left upper body part {i:06}")),
            ..codes(1).remove(0)
        };
        for versioned in [true, false] {
            let code = |i| {
                let mut code = snomed(i);
                code.version = code.version.filter(|_| versioned);
                code
            };
            // What a code took in a `Vec<ExpansionContains>`.
            let plain = code(0);
            let plain_bytes = size_of_val(&plain)
                + plain.system.len()
                + plain.version.map_or(0, |v| v.len())
                + plain.code.len()
                + plain.display.map_or(0, |d| d.len());

            let budget = 2 * 1024 * 1024;
            let cache = ExpansionCache::with_budget(budget);
            for i in 0..100 {
                let expansion = (0..1000).map(|c| code(i * 1000 + c)).collect();
                cache
                    .get_or_compute(&format!("k{i}"), async { Ok(expansion) })
                    .await
                    .unwrap();
            }
            let ready = cache.ready.read().unwrap();
            assert!(ready.len() < 100, "the budget is full");
            let (kept, before) = (ready.len() * 1000, budget / plain_bytes);
            println!(
                "versioned {versioned}: {kept} codes instead of {before} ({:.2}x), {} bytes a code instead of {plain_bytes}",
                kept as f64 / before as f64,
                ready.bytes() / kept,
            );
            assert!(kept >= 2 * before, "{kept} codes, before {before}");
        }
    }
}
