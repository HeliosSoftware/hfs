//! Total of the compose rows read by one request that evaluates value sets
//! more than once, such as `$batch-validate-code` and `ConceptMap/$translate`.
//!
//! Each evaluation has a budget of its own (`compose_budget::RowBudget`). A
//! request that repeats evaluations runs inside [`with_total`], and every
//! budget started inside it also counts towards that total. The expansions of
//! stored value sets are kept there too, so each is loaded and counted once.

use std::collections::HashMap;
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
