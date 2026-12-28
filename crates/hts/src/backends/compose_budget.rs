//! Bounds how many rows one evaluation of a ValueSet `compose` may read,
//! shared by every backend.
//!
//! The expansion size limit (`HTS_MAX_EXPANSION_SIZE`) is applied to the
//! finished expansion, and not at all to a paged request. The rows an
//! expansion is built from are a different quantity: a small body can name a
//! large code system in hundreds of clauses, or reach it through nested
//! `valueSet` references. [`RowBudget`] counts those rows as they are read,
//! against `HTS_MAX_COMPOSE_ROWS`.
//!
//! The code that reads rows charges them, so a set is counted where it is
//! read and not again by its callers.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::{request_rows, request_rows::RequestTotal, request_scope};
use crate::error::HtsError;
use crate::types::ExpansionContains;

/// Depth at which the backends stop following `valueSet` references.
pub(crate) const MAX_REFERENCE_DEPTH: u8 = 4;

/// A request that evaluates several value sets may read this many times the
/// limit of one evaluation in total; see [`request_rows::with_total`].
const REQUEST_TOTAL_FACTOR: usize = 10;

/// Rows read by one evaluation. Clones share one count, so a clone passed to
/// a nested value set spends the same budget.
#[derive(Debug, Clone)]
pub(crate) struct RowBudget {
    limit: usize,
    shared: Arc<Shared>,
    /// The total of the request, when it evaluates several value sets.
    request_total: Option<Arc<RequestTotal>>,
}

#[derive(Debug, Default)]
struct Shared {
    read: AtomicUsize,
    /// Rows taken again from [`References`] instead of being read.
    reused: AtomicUsize,
    references: Mutex<References>,
}

/// The expansions of the `valueSet` references resolved so far.
#[derive(Debug, Default)]
struct References {
    expansions: HashMap<String, ReferenceExpansion>,
    /// Deepest reference followed inside the reference being resolved.
    deepest: u8,
}

#[derive(Debug)]
struct ReferenceExpansion {
    codes: Arc<Vec<ExpansionContains>>,
    /// Levels of references below this one.
    levels: u8,
}

impl RowBudget {
    /// A budget of `limit` rows. Inside [`request_rows::with_total`] its rows
    /// also count towards the total of the request, so call this on the task
    /// of the request and not on a blocking thread.
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            limit,
            shared: Arc::default(),
            request_total: request_rows::current(),
        }
    }

    /// The most rows one evaluation may read.
    #[cfg(feature = "sqlite")]
    pub(crate) fn limit(&self) -> usize {
        self.limit
    }

    /// Counts the `rows` one filter, clause or reference has read. An empty
    /// one counts as one row, so clauses that match nothing are bounded too.
    ///
    /// Returns [`HtsError::ExpansionTooCostly`] once the count passes the limit, or
    /// once the request has been abandoned.
    pub(crate) fn charge(&self, rows: usize) -> Result<(), HtsError> {
        request_scope::check()?;
        if add(&self.shared.read, rows.max(1)) > self.limit {
            return Err(HtsError::ExpansionTooCostly(format!(
                "ValueSet compose reads more than {} codes across its include, exclude and \
                 valueSet clauses (HTS_MAX_COMPOSE_ROWS); use fewer or narrower clauses",
                self.limit
            )));
        }
        self.charge_request(rows.max(1))
    }

    /// Counts `rows` loaded from a stored expansion. They cost no evaluation,
    /// so they count only towards the total of the request.
    pub(crate) fn charge_request(&self, rows: usize) -> Result<(), HtsError> {
        if let Some(total) = &self.request_total {
            add(&total.rows, rows);
        }
        self.ensure_request_rows_left()
    }

    /// Fails when the evaluations before this one have spent the total of the
    /// request, so that nothing more is read.
    pub(crate) fn ensure_request_rows_left(&self) -> Result<(), HtsError> {
        let limit = self.limit.saturating_mul(REQUEST_TOTAL_FACTOR);
        match &self.request_total {
            Some(total) if total.rows.load(Ordering::Relaxed) > limit => {
                total.spent.store(true, Ordering::Relaxed);
                Err(HtsError::ExpansionTooCostly(format!(
                    "the request reads more than {limit} codes in total to evaluate its value \
                     sets ({REQUEST_TOTAL_FACTOR} times HTS_MAX_COMPOSE_ROWS)"
                )))
            }
            _ => Ok(()),
        }
    }

    /// The expansion that [`Self::keep_stored`] kept under `key` earlier in
    /// this request. Using it reads nothing, so nothing is charged.
    pub(crate) fn stored(&self, key: &str) -> Option<Arc<Vec<ExpansionContains>>> {
        let total = self.request_total.as_ref()?;
        let stored = total.stored.lock().unwrap_or_else(PoisonError::into_inner);
        stored.by_key.get(key).cloned()
    }

    /// Keeps the expansion of a stored value set for the rest of the request.
    /// `key` must change when the store does. The expansions kept hold at most
    /// the limit of one evaluation together; one that does not fit is not kept.
    pub(crate) fn keep_stored(&self, key: String, codes: &Arc<Vec<ExpansionContains>>) {
        let Some(total) = &self.request_total else {
            return;
        };
        let mut stored = total.stored.lock().unwrap_or_else(PoisonError::into_inner);
        let rows = stored.rows.saturating_add(codes.len());
        if rows <= self.limit && !stored.by_key.contains_key(&key) {
            stored.rows = rows;
            stored.by_key.insert(key, Arc::clone(codes));
        }
    }

    /// The expansion of `reference` when this evaluation has resolved it
    /// before and it means the same `depth` levels down.
    ///
    /// Its rows are not charged again. They are copied into the result again,
    /// though, so the rows reused are held to the same limit on their own.
    pub(crate) fn reuse_reference(
        &self,
        reference: &str,
        depth: u8,
    ) -> Result<Option<Arc<Vec<ExpansionContains>>>, HtsError> {
        let codes = {
            let mut references = self.references();
            let Some(known) = references.expansions.get(reference) else {
                return Ok(None);
            };
            let deepest = depth + known.levels;
            if deepest >= MAX_REFERENCE_DEPTH {
                return Ok(None);
            }
            let codes = Arc::clone(&known.codes);
            references.deepest = references.deepest.max(deepest);
            codes
        };
        request_scope::check()?;
        let rows = codes.len().max(1);
        if add(&self.shared.reused, rows) > self.limit {
            return Err(HtsError::ExpansionTooCostly(format!(
                "ValueSet compose uses more than {} codes from repeated valueSet references \
                 (HTS_MAX_COMPOSE_ROWS); refer to each value set fewer times",
                self.limit
            )));
        }
        self.charge_request(rows)?;
        Ok(Some(codes))
    }

    /// Starts resolving a reference of a compose at `depth`. Pass the result
    /// to [`Self::keep_reference`].
    pub(crate) fn enter_reference(&self, depth: u8) -> u8 {
        std::mem::replace(&mut self.references().deepest, depth)
    }

    /// Records that a compose at `depth` has references, whether or not they
    /// are followed.
    pub(crate) fn note_reference_depth(&self, depth: u8) {
        let mut references = self.references();
        references.deepest = references.deepest.max(depth);
    }

    /// Ends what [`Self::enter_reference`] started and keeps `codes` for
    /// [`Self::reuse_reference`]. `complete` is false when the result depends
    /// on where the reference was made or has to be reported again (a cycle,
    /// a value set not found); so does one cut at [`MAX_REFERENCE_DEPTH`].
    pub(crate) fn keep_reference(
        &self,
        reference: &str,
        depth: u8,
        outer_deepest: u8,
        codes: &Arc<Vec<ExpansionContains>>,
        complete: bool,
    ) {
        let mut references = self.references();
        let deepest = references.deepest;
        references.deepest = deepest.max(outer_deepest);
        if complete && deepest < MAX_REFERENCE_DEPTH {
            references.expansions.insert(
                reference.to_owned(),
                ReferenceExpansion {
                    codes: Arc::clone(codes),
                    levels: deepest.saturating_sub(depth),
                },
            );
        }
    }

    fn references(&self) -> MutexGuard<'_, References> {
        self.shared
            .references
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// The key of a stored value set for [`RowBudget::keep_stored`]: `generation`
/// counts the writes to the store, and `pins` choose the versions of the value
/// sets it refers to.
pub(crate) fn stored_expansion_key(
    generation: u64,
    value_set_id: &str,
    pins: &HashMap<String, String>,
) -> String {
    let pins: BTreeMap<_, _> = pins.iter().collect();
    format!("{generation} {pins:?} {value_set_id}")
}

/// Adds `rows` to `count` and returns the new count.
fn add(count: &AtomicUsize, rows: usize) -> usize {
    count
        .fetch_add(rows, Ordering::Relaxed)
        .saturating_add(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DEFAULT_MAX_COMPOSE_ROWS;

    fn codes(n: usize) -> Arc<Vec<ExpansionContains>> {
        Arc::new(
            (0..n)
                .map(|i| ExpansionContains {
                    system: "http://example.org/cs".to_owned(),
                    version: None,
                    code: i.to_string(),
                    display: None,
                    is_abstract: None,
                    inactive: None,
                    designations: vec![],
                    properties: vec![],
                    extensions: vec![],
                    contains: vec![],
                })
                .collect(),
        )
    }

    #[test]
    fn the_default_budget_admits_four_large_code_systems_together() {
        let budget = RowBudget::new(DEFAULT_MAX_COMPOSE_ROWS);
        // About SNOMED CT, RxNorm, LOINC and ICD-10-CM.
        for rows in [520_000, 390_000, 110_000, 100_000] {
            budget.charge(rows).unwrap();
        }
        budget.charge(1_880_000).unwrap();
        let err = budget.charge(1).unwrap_err();
        assert!(matches!(err, HtsError::ExpansionTooCostly(_)), "{err:?}");
        assert!(err.to_string().contains("3000000 codes"), "{err}");
    }

    #[test]
    fn clones_spend_the_same_budget() {
        let budget = RowBudget::new(5);
        budget.clone().charge(3).unwrap();
        budget.charge(2).unwrap();
        assert!(budget.clone().charge(1).is_err());
    }

    #[test]
    fn an_empty_result_counts_as_one_row() {
        let budget = RowBudget::new(2);
        budget.charge(0).unwrap();
        budget.charge(0).unwrap();
        assert!(budget.charge(0).is_err());
    }

    #[test]
    fn an_abandoned_request_is_refused() {
        let _abandoned = request_scope::abandoned_for_test();
        assert!(RowBudget::new(10).charge(1).is_err());
    }

    #[test]
    fn a_known_reference_is_reused_within_the_limit_and_the_depth() {
        let budget = RowBudget::new(5);
        assert!(budget.reuse_reference("a", 0).unwrap().is_none());
        // "a" refers to "b", one level down.
        let outer = budget.enter_reference(0);
        let inner = budget.enter_reference(1);
        budget.keep_reference("b", 1, inner, &codes(1), true);
        budget.keep_reference("a", 0, outer, &codes(2), true);

        assert_eq!(budget.reuse_reference("a", 2).unwrap().unwrap().len(), 2);
        // Three levels down, "b" would be at the depth where references stop.
        assert!(budget.reuse_reference("a", 3).unwrap().is_none());
        assert_eq!(budget.reuse_reference("b", 3).unwrap().unwrap().len(), 1);
        // The reused rows did not touch the budget, and have their own limit.
        budget.charge(5).unwrap();
        budget.reuse_reference("a", 0).unwrap().unwrap();
        assert!(budget.reuse_reference("b", 0).is_err());
    }

    #[test]
    fn a_reference_cut_short_is_not_reused() {
        let budget = RowBudget::new(5);
        let outer = budget.enter_reference(0);
        budget.keep_reference("cycle", 0, outer, &codes(1), false);
        assert!(budget.reuse_reference("cycle", 0).unwrap().is_none());

        let outer = budget.enter_reference(3);
        budget.note_reference_depth(MAX_REFERENCE_DEPTH);
        budget.keep_reference("deep", 3, outer, &codes(1), true);
        assert!(budget.reuse_reference("deep", 0).unwrap().is_none());
    }

    #[tokio::test]
    async fn stored_expansions_are_kept_for_the_request_within_the_limit() {
        request_rows::with_total(async {
            RowBudget::new(3).keep_stored("a".into(), &codes(2));
            RowBudget::new(3).keep_stored("b".into(), &codes(2));
            RowBudget::new(3).keep_stored("c".into(), &codes(1));
            let kept = |key| RowBudget::new(3).stored(key).map(|codes| codes.len());
            assert_eq!([kept("a"), kept("b"), kept("c")], [Some(2), None, Some(1)]);
        })
        .await;
        // Nothing outlives the request.
        RowBudget::new(3).keep_stored("a".into(), &codes(2));
        assert!(RowBudget::new(3).stored("a").is_none());
    }

    #[tokio::test]
    async fn the_evaluations_of_one_request_share_a_total() {
        request_rows::with_total(async {
            for _ in 0..REQUEST_TOTAL_FACTOR {
                RowBudget::new(3).charge(3).unwrap();
            }
            // A nested scope does not start a new total.
            request_rows::with_total(async {
                let budget = RowBudget::new(3);
                budget.ensure_request_rows_left().unwrap();
                assert!(budget.charge_request(1).is_err());
                assert!(RowBudget::new(3).ensure_request_rows_left().is_err());
            })
            .await;
        })
        .await;
        RowBudget::new(3).ensure_request_rows_left().unwrap();
    }
}
