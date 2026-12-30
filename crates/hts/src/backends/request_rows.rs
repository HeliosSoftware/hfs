//! Total of the compose rows read by one request that evaluates value sets
//! more than once, such as `$batch-validate-code` and `ConceptMap/$translate`.
//!
//! Each evaluation has a budget of its own (`compose_budget::RowBudget`). A
//! request that repeats evaluations runs inside [`with_total`], and every
//! budget started inside it also counts towards that total. The expansions of
//! stored value sets are kept there too, so each is loaded and counted once.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::types::ExpansionContains;

/// What the evaluations of one request share.
#[derive(Debug, Default)]
pub(super) struct RequestTotal {
    pub(super) rows: AtomicUsize,
    /// Reads spent on evaluating references again for other supplements.
    pub(super) repeated_reads: AtomicUsize,
    /// An evaluation was refused because `rows` or `repeated_reads` passed
    /// its bound.
    pub(super) spent: AtomicBool,
    pub(super) stored: Mutex<StoredExpansions>,
}

#[derive(Debug, Default)]
pub(super) struct StoredExpansions {
    pub(super) by_key: HashMap<String, Arc<Vec<ExpansionContains>>>,
    /// Rows held by `by_key`.
    pub(super) rows: usize,
}

tokio::task_local! {
    static TOTAL: Arc<RequestTotal>;
    static OF_ONE_REQUEST: ();
    static STATING_VERSIONS: ();
    static PART: EvaluationPart;
}

/// One of several expansions that are parts of one evaluation. Each starts
/// without what the others resolved, so what it evaluates again for other
/// supplements is told from this.
#[derive(Clone, Default)]
pub(super) struct EvaluationPart {
    /// The references the evaluation resolved so far whose codes depend on
    /// the supplements asked for.
    pub(super) supplement_dependent: Arc<Mutex<HashSet<String>>>,
    /// The value set itself was evaluated before, for other supplements.
    pub(super) repeating: bool,
}

/// Runs `work`, an expansion that is `part` of an evaluation.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(super) async fn as_part<F: Future>(part: EvaluationPart, work: F) -> F::Output {
    PART.scope(part, work).await
}

/// What the current task is a part of ([`as_part`]). It belongs to the task,
/// as [`current`] does.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(super) fn current_part() -> Option<EvaluationPart> {
    PART.try_with(Clone::clone).ok()
}

/// Runs `work`, whose inline value sets were put together for one request:
/// no other is likely to ask for them, so their expansions are not written to
/// the store, where they would push out those that are.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(super) async fn without_persisting<F: Future>(work: F) -> F::Output {
    OF_ONE_REQUEST.scope((), work).await
}

/// Whether the expansion of an inline value set may be written to the store.
/// It belongs to the task, as [`current`] does.
#[cfg(feature = "sqlite")]
pub(super) fn may_persist() -> bool {
    OF_ONE_REQUEST.try_with(|_| ()).is_err()
}

/// Runs `work`, whose expansions are to say which version of its code system
/// every code is from. Kept expansions that do not are neither read nor made.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(super) async fn stating_versions<F: Future>(work: F) -> F::Output {
    STATING_VERSIONS.scope((), work).await
}

/// Whether the versions are asked for ([`stating_versions`]). It belongs to
/// the task, as [`current`] does.
#[cfg(feature = "sqlite")]
pub(super) fn states_versions() -> bool {
    STATING_VERSIONS.try_with(|_| ()).is_ok()
}

/// Runs `work` with one row total for all its value set evaluations. Work
/// that is already inside a total keeps counting towards that one.
pub(crate) async fn with_total<F: Future>(work: F) -> F::Output {
    if TOTAL.try_with(|_| ()).is_ok() {
        work.await
    } else {
        TOTAL.scope(Arc::default(), work).await
    }
}

/// Whether an evaluation of this request was refused because the request had
/// spent its total. A `too-costly` error is then about the request and not
/// about the value set being evaluated.
pub(crate) fn spent() -> bool {
    TOTAL
        .try_with(|total| total.spent.load(Ordering::Relaxed))
        .unwrap_or(false)
}

/// The total the current task counts towards, if any. It belongs to the task,
/// so read it before handing work to a blocking thread.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(super) fn current() -> Option<Arc<RequestTotal>> {
    TOTAL.try_with(Arc::clone).ok()
}

/// Runs `work` with `total` as its row total, or with one of its own when
/// there is none: for work that moves to another thread, where the total of
/// the request is not known. See [`current`].
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(super) async fn within<F: Future>(total: Option<Arc<RequestTotal>>, work: F) -> F::Output {
    TOTAL.scope(total.unwrap_or_default(), work).await
}
