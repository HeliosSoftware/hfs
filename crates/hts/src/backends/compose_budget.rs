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

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::supplement_filters::SupplementSet;
use super::{request_rows, request_rows::RequestTotal, request_scope};
use crate::error::HtsError;
use crate::types::ExpansionContains;

/// Depth at which the backends stop following `valueSet` references.
pub(crate) const MAX_REFERENCE_DEPTH: u8 = 4;

/// A request that evaluates several value sets may read this many times the
/// limit of one evaluation in total; see [`request_rows::with_total`].
const REQUEST_TOTAL_FACTOR: usize = 10;

/// The most reads one request may spend on evaluating references again for
/// other supplements; see [`RowBudget::enter_reference`]. Each read is a few
/// statements whatever number of rows it returns, so the row limit does not
/// bound the time they take: on PostgreSQL this many take a few seconds, well
/// inside the request timeout.
pub(crate) const MAX_REPEATED_READS: usize = 5_000;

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
    /// Reads spent on evaluating references again, when the evaluation is not
    /// part of a [`RequestTotal`], which counts them otherwise.
    repeated_reads: AtomicUsize,
    references: Mutex<References>,
}

/// The expansions of the `valueSet` references resolved so far.
#[derive(Debug, Default)]
struct References {
    expansions: HashMap<String, Vec<KeptExpansions>>,
    /// The references evaluated so far whose codes depend on the supplements
    /// asked for, with or without an expansion kept for them. Shared by the
    /// parts of one evaluation ([`request_rows::as_part`]).
    supplement_dependent: Arc<Mutex<HashSet<String>>>,
    /// The reference being resolved is one of `supplement_dependent`.
    repeating: bool,
    /// Deepest reference followed inside the reference being resolved.
    deepest: u8,
    /// The supplements that the filters evaluated so far inside the
    /// reference being resolved read when they are asked for.
    consulted: SupplementSet,
}

/// The expansions of one reference that looked at the same supplements.
///
/// What a value set holds depends on where it is referred to only through
/// the supplements asked for there, and of those only through the ones a
/// filter in it, or in a value set it imports, would read. So two places
/// that agree on `consulted` get the same codes, whatever else they ask for.
#[derive(Debug)]
struct KeptExpansions {
    consulted: SupplementSet,
    /// By the part of `consulted` that was asked for.
    by_asked: HashMap<SupplementSet, ReferenceExpansion>,
}

/// What was known of the enclosing reference when another was entered; see
/// [`RowBudget::enter_reference`].
#[derive(Debug)]
pub(crate) struct OuterReference {
    repeating: bool,
    deepest: u8,
    consulted: SupplementSet,
}

#[derive(Debug)]
struct ReferenceExpansion {
    codes: Arc<Vec<ExpansionContains>>,
    /// Levels of references below this one.
    levels: u8,
}

impl References {
    fn dependent(&self) -> MutexGuard<'_, HashSet<String>> {
        self.supplement_dependent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether `reference` is one of `supplement_dependent`.
    fn depends_on_supplements(&self, reference: &str) -> bool {
        self.dependent().contains(reference)
    }
}

impl RowBudget {
    /// A budget of `limit` rows. Inside [`request_rows::with_total`] its rows
    /// also count towards the total of the request, so call this on the task
    /// of the request and not on a blocking thread.
    pub(crate) fn new(limit: usize) -> Self {
        let part = request_rows::current_part().unwrap_or_default();
        Self {
            limit,
            shared: Arc::new(Shared {
                references: Mutex::new(References {
                    supplement_dependent: part.supplement_dependent,
                    repeating: part.repeating,
                    ..References::default()
                }),
                ..Shared::default()
            }),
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
        if self.references().repeating {
            self.charge_repeated_read()?;
        }
        self.charge_request(rows.max(1))
    }

    /// Counts one read spent on evaluating a reference again, for the whole
    /// request when it evaluates several value sets.
    fn charge_repeated_read(&self) -> Result<(), HtsError> {
        let reads = match &self.request_total {
            Some(total) => &total.repeated_reads,
            None => &self.shared.repeated_reads,
        };
        if add(reads, 1) <= MAX_REPEATED_READS {
            return Ok(());
        }
        if let Some(total) = &self.request_total {
            total.spent.store(true, Ordering::Relaxed);
        }
        Err(HtsError::ExpansionTooCostly(format!(
            "the request evaluates the same value sets again for too many different selections \
             of supplements (more than {MAX_REPEATED_READS} repeated reads); ask for fewer \
             different supplements in the value sets that import them"
        )))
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

    /// True when [`Self::reuse_reference`] has to know which supplements are
    /// asked for to answer for `reference`: an expansion of it is kept in
    /// which a filter could have read one.
    pub(crate) fn reuse_depends_on_supplements(&self, reference: &str) -> bool {
        self.references()
            .expansions
            .get(reference)
            .is_some_and(|kept| kept.iter().any(|k| !k.consulted.is_empty()))
    }

    /// The expansion of `reference` when this evaluation has resolved it
    /// before and it means the same `depth` levels down, where the
    /// supplements `asked` are asked for. (`asked` may be empty when
    /// [`Self::reuse_depends_on_supplements`] is false.)
    ///
    /// Its rows are not charged again. They are copied into the result again,
    /// though, so the rows reused are held to the same limit on their own.
    pub(crate) fn reuse_reference(
        &self,
        reference: &str,
        depth: u8,
        asked: &SupplementSet,
    ) -> Result<Option<Arc<Vec<ExpansionContains>>>, HtsError> {
        let codes = {
            let mut references = self.references();
            let References {
                expansions,
                deepest: deepest_so_far,
                consulted,
                ..
            } = &mut *references;
            let known = expansions
                .get(reference)
                .into_iter()
                .flatten()
                .find_map(|k| {
                    let known = k.by_asked.get(&asked.intersection(&k.consulted))?;
                    Some((&k.consulted, known))
                });
            let Some((known_consulted, known)) = known else {
                return Ok(None);
            };
            let deepest = depth + known.levels;
            if deepest >= MAX_REFERENCE_DEPTH {
                return Ok(None);
            }
            *deepest_so_far = (*deepest_so_far).max(deepest);
            // The reference around this one depends on what this one does.
            consulted.add(known_consulted);
            Arc::clone(&known.codes)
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

    /// Starts resolving `reference` of a compose at `depth`. Pass the result
    /// to [`Self::keep_reference`].
    ///
    /// When it was evaluated before and its codes depend on the supplements
    /// asked for, this evaluation repeats that one for another selection of
    /// them. The number of selections can grow with the product of the value
    /// sets on each level, so the repetition and each read made for it count
    /// towards [`MAX_REPEATED_READS`], past which this fails.
    pub(crate) fn enter_reference(
        &self,
        reference: &str,
        depth: u8,
    ) -> Result<OuterReference, HtsError> {
        let repeating = self.references().depends_on_supplements(reference);
        if repeating {
            self.charge_repeated_read()?;
        }
        let mut references = self.references();
        Ok(OuterReference {
            repeating: std::mem::replace(&mut references.repeating, repeating),
            deepest: std::mem::replace(&mut references.deepest, depth),
            consulted: std::mem::take(&mut references.consulted),
        })
    }

    /// Records that the codes of the reference being resolved depend on which
    /// of `supplements` are asked for.
    pub(crate) fn note_supplements(&self, supplements: &SupplementSet) {
        self.references().consulted.add(supplements);
    }

    /// True when [`Self::note_supplements`] was called with a supplement
    /// inside the reference being resolved.
    pub(crate) fn consulted_supplements(&self) -> bool {
        !self.references().consulted.is_empty()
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
    /// `asked` are the supplements asked for where the reference is made; it
    /// may be empty when [`Self::consulted_supplements`] is false.
    pub(crate) fn keep_reference(
        &self,
        reference: &str,
        depth: u8,
        outer: OuterReference,
        codes: &Arc<Vec<ExpansionContains>>,
        complete: bool,
        asked: &SupplementSet,
    ) {
        let mut references = self.references();
        references.repeating = outer.repeating;
        let deepest = references.deepest;
        references.deepest = deepest.max(outer.deepest);
        let consulted = std::mem::replace(&mut references.consulted, outer.consulted);
        references.consulted.add(&consulted);
        if !consulted.is_empty() && !references.depends_on_supplements(reference) {
            references.dependent().insert(reference.to_owned());
        }
        if complete && deepest < MAX_REFERENCE_DEPTH {
            let asked = asked.intersection(&consulted);
            let expansion = ReferenceExpansion {
                codes: Arc::clone(codes),
                levels: deepest.saturating_sub(depth),
            };
            let kept = references
                .expansions
                .entry(reference.to_owned())
                .or_default();
            let at = match kept.iter().position(|k| k.consulted == consulted) {
                Some(at) => at,
                None => {
                    kept.push(KeptExpansions {
                        consulted,
                        by_asked: HashMap::new(),
                    });
                    kept.len() - 1
                }
            };
            kept[at].by_asked.insert(asked, expansion);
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

    fn none() -> SupplementSet {
        SupplementSet::default()
    }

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
        assert!(budget.reuse_reference("a", 0, &none()).unwrap().is_none());
        // "a" refers to "b", one level down.
        let outer = budget.enter_reference("a", 0).unwrap();
        let inner = budget.enter_reference("b", 1).unwrap();
        budget.keep_reference("b", 1, inner, &codes(1), true, &none());
        budget.keep_reference("a", 0, outer, &codes(2), true, &none());

        assert_eq!(
            budget
                .reuse_reference("a", 2, &none())
                .unwrap()
                .unwrap()
                .len(),
            2
        );
        // Three levels down, "b" would be at the depth where references stop.
        assert!(budget.reuse_reference("a", 3, &none()).unwrap().is_none());
        assert_eq!(
            budget
                .reuse_reference("b", 3, &none())
                .unwrap()
                .unwrap()
                .len(),
            1
        );
        // The reused rows did not touch the budget, and have their own limit.
        budget.charge(5).unwrap();
        budget.reuse_reference("a", 0, &none()).unwrap().unwrap();
        assert!(budget.reuse_reference("b", 0, &none()).is_err());
    }

    #[test]
    fn a_reference_cut_short_is_not_reused() {
        let budget = RowBudget::new(5);
        let outer = budget.enter_reference("cycle", 0).unwrap();
        budget.keep_reference("cycle", 0, outer, &codes(1), false, &none());
        assert!(
            budget
                .reuse_reference("cycle", 0, &none())
                .unwrap()
                .is_none()
        );

        let outer = budget.enter_reference("deep", 3).unwrap();
        budget.note_reference_depth(MAX_REFERENCE_DEPTH);
        budget.keep_reference("deep", 3, outer, &codes(1), true, &none());
        assert!(
            budget
                .reuse_reference("deep", 0, &none())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_reference_is_reused_where_the_supplements_it_consults_are_asked_for_alike() {
        let set = |members: &[usize]| members.iter().copied().collect::<SupplementSet>();
        let budget = RowBudget::new(100);
        // "outer" imports "inner"; a filter in "inner" would read 1 or 70.
        // Where they are made, 1 and 5 are asked for.
        let outer = budget.enter_reference("outer", 0).unwrap();
        let inner = budget.enter_reference("inner", 1).unwrap();
        budget.note_supplements(&set(&[1, 70]));
        assert!(budget.consulted_supplements());
        budget.keep_reference("inner", 1, inner, &codes(1), true, &set(&[1, 5]));
        budget.keep_reference("outer", 0, outer, &codes(2), true, &set(&[1, 5]));
        // A reference beside them consults nothing.
        let other = budget.enter_reference("other", 0).unwrap();
        assert!(!budget.consulted_supplements());
        budget.keep_reference("other", 0, other, &codes(3), true, &set(&[1]));

        assert!(!budget.reuse_depends_on_supplements("other"));
        assert!(!budget.reuse_depends_on_supplements("unknown"));
        let reused = |reference, asked: &[usize]| {
            let known = budget.reuse_reference(reference, 0, &set(asked)).unwrap();
            known.map(|codes| codes.len())
        };
        for (reference, size) in [("inner", 1), ("outer", 2)] {
            assert!(budget.reuse_depends_on_supplements(reference));
            // Whatever else is asked for.
            for asked in [&[1][..], &[1, 5], &[1, 2, 69]] {
                assert_eq!(reused(reference, asked), Some(size), "{asked:?}");
            }
            for asked in [&[][..], &[70], &[1, 70], &[5]] {
                assert_eq!(reused(reference, asked), None, "{asked:?}");
            }
        }
        assert_eq!(reused("other", &[70]), Some(3));

        // Each combination has its own expansion.
        let outer = budget.enter_reference("inner", 0).unwrap();
        budget.note_supplements(&set(&[1, 70]));
        budget.keep_reference("inner", 0, outer, &codes(4), true, &set(&[70, 3]));
        assert_eq!(reused("inner", &[70]), Some(4));
        assert_eq!(reused("inner", &[1]), Some(1));

        // A reference that only reuses one depends on the same supplements.
        let outer = budget.enter_reference("again", 0).unwrap();
        budget
            .reuse_reference("inner", 1, &set(&[1]))
            .unwrap()
            .unwrap();
        budget.keep_reference("again", 0, outer, &codes(5), true, &set(&[1]));
        assert_eq!(reused("again", &[1]), Some(5));
        assert_eq!(reused("again", &[]), None);
    }

    /// Evaluates `reference`, which consults supplement 1, with `reads` reads.
    fn evaluate(budget: &RowBudget, reference: &str, reads: usize) -> Result<(), HtsError> {
        let outer = budget.enter_reference(reference, 0)?;
        budget.note_supplements(&[1].into_iter().collect());
        for _ in 0..reads {
            budget.charge(1)?;
        }
        budget.keep_reference(reference, 0, outer, &codes(1), true, &none());
        Ok(())
    }

    #[test]
    fn only_reads_that_repeat_a_reference_for_other_supplements_are_bounded() {
        let budget = RowBudget::new(usize::MAX);
        // The first evaluation is free, and so is what is read outside.
        evaluate(&budget, "a", 2 * MAX_REPEATED_READS).unwrap();
        for _ in 0..2 * MAX_REPEATED_READS {
            budget.charge(1).unwrap();
        }
        // A reference that consults no supplement may be evaluated again, as
        // one that gave a warning is.
        for _ in 0..2 * MAX_REPEATED_READS {
            let outer = budget.enter_reference("plain", 0).unwrap();
            budget.charge(1).unwrap();
            budget.keep_reference("plain", 0, outer, &codes(1), false, &none());
        }
        // The repetition counts as well as its reads.
        evaluate(&budget, "a", MAX_REPEATED_READS - 1).unwrap();
        // One not seen before is still free.
        evaluate(&budget, "b", 10).unwrap();
        let err = evaluate(&budget, "a", 0).unwrap_err();
        assert!(matches!(err, HtsError::ExpansionTooCostly(_)), "{err:?}");
        assert!(err.to_string().contains("supplements"), "{err}");
    }

    #[tokio::test]
    async fn the_evaluations_of_one_request_share_the_repeated_reads() {
        request_rows::with_total(async {
            for _ in 0..2 {
                let budget = RowBudget::new(usize::MAX);
                evaluate(&budget, "a", 1).unwrap();
                evaluate(&budget, "a", MAX_REPEATED_READS / 2 - 1).unwrap();
            }
            assert!(!request_rows::spent());
            let budget = RowBudget::new(usize::MAX);
            evaluate(&budget, "a", 1).unwrap();
            assert!(evaluate(&budget, "a", 0).is_err());
            assert!(request_rows::spent());
        })
        .await;
    }

    #[tokio::test]
    async fn the_parts_of_an_evaluation_know_what_the_others_resolved() {
        let part = request_rows::EvaluationPart::default();
        let budget = |repeating| {
            let part = request_rows::EvaluationPart {
                repeating,
                ..part.clone()
            };
            request_rows::as_part(part, async { RowBudget::new(usize::MAX) })
        };
        let reads = |budget: &RowBudget| budget.shared.repeated_reads.load(Ordering::Relaxed);
        let first = budget(false).await;
        first.charge(1).unwrap();
        evaluate(&first, "a", 3).unwrap();
        assert_eq!(reads(&first), 0);
        // Another part evaluates "a" again; what is new to it is free.
        let second = budget(false).await;
        evaluate(&second, "a", 3).unwrap();
        evaluate(&second, "b", 3).unwrap();
        assert_eq!(reads(&second), 4);
        // All that is read directly for a value set evaluated again counts.
        let again = budget(true).await;
        again.charge(5).unwrap();
        evaluate(&again, "c", 3).unwrap();
        again.charge(5).unwrap();
        assert_eq!(reads(&again), 2);
        // An evaluation of its own starts anew.
        let alone = RowBudget::new(usize::MAX);
        evaluate(&alone, "a", 3).unwrap();
        assert_eq!(reads(&alone), 0);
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
