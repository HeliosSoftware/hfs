//! Cancellation and work budgets for one in-process ViewDefinition run.
//!
//! The engine is synchronous and fans out over resources with rayon, so a
//! server that awaits it needs a way to stop it when the request is abandoned,
//! a bound on the traversal work one request can cause however many resources
//! it carries, and a bound on the rows one resource can expand to.
//! [`RunLimits`] holds all three. It is installed for the duration of a call
//! with [`with_run_limits`]; the engine carries it onto its rayon workers and
//! consults it per resource, per select, per `repeat` node and per row
//! combination a select expands. A run with no limits installed (the CLI,
//! library callers) is not affected.
//!
//! [`run_blocking`] is the server entry point: it moves the engine call off
//! the async worker, so a request timeout can answer, and cancels the run when
//! the awaiting future is dropped.

use crate::SofError;
use std::cell::{Cell, RefCell};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Most `repeat` nodes one run may collect across all of its resources and
/// selects when it runs under [`RunLimits::default`].
/// [`MAX_REPEAT_NODES`](crate::MAX_REPEAT_NODES) bounds a single traversal;
/// this bounds their sum.
pub const MAX_REPEAT_NODES_PER_RUN: usize = 1_000_000;

/// Most row combinations the selects of a view may build for one resource
/// when the run is under [`RunLimits::default`] (#3776).
///
/// Sibling `forEach`, `forEachOrNull` and `repeat` clauses multiply each
/// other's rows, so a few of them over large arrays expand one resource to
/// more rows than memory holds.
/// [`MAX_CROSSED_ITERATIONS`](crate::MAX_CROSSED_ITERATIONS) bounds how many
/// clauses multiply; this bounds the product. Every combination the engine
/// builds is counted, also those a later select replaces, so a resource
/// reaches the limit with somewhat fewer final rows.
pub const MAX_ROW_COMBINATIONS_PER_RESOURCE: usize = 1_000_000;

/// Cancellation flag and `repeat` node budget shared by every resource of one
/// run, and the row combination budget of each of its resources.
#[derive(Debug)]
pub struct RunLimits {
    cancelled: AtomicBool,
    repeat_nodes: AtomicUsize,
    max_repeat_nodes: usize,
    max_row_combinations: usize,
}

impl Default for RunLimits {
    fn default() -> Self {
        Self::with_max_repeat_nodes(MAX_REPEAT_NODES_PER_RUN)
    }
}

impl RunLimits {
    /// Limits with a `repeat` node budget of `max_repeat_nodes` for the run
    /// and [`MAX_ROW_COMBINATIONS_PER_RESOURCE`] row combinations per
    /// resource.
    pub fn with_max_repeat_nodes(max_repeat_nodes: usize) -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            repeat_nodes: AtomicUsize::new(0),
            max_repeat_nodes,
            max_row_combinations: MAX_ROW_COMBINATIONS_PER_RESOURCE,
        }
    }

    /// These limits with a budget of `max_row_combinations` row combinations
    /// for each resource of the run.
    pub fn with_max_row_combinations(mut self, max_row_combinations: usize) -> Self {
        self.max_row_combinations = max_row_combinations;
        self
    }

    /// Asks the run to stop. The engine returns [`SofError::Cancelled`] at its
    /// next check.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    /// Whether [`Self::cancel`] was called.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    /// `repeat` nodes charged to the run so far.
    pub fn repeat_nodes(&self) -> usize {
        self.repeat_nodes.load(Ordering::Relaxed)
    }

    fn check_cancelled(&self) -> Result<(), SofError> {
        if self.is_cancelled() {
            Err(SofError::Cancelled)
        } else {
            Ok(())
        }
    }

    fn charge_repeat_node(&self) -> Result<(), SofError> {
        self.check_cancelled()?;
        let used = self.repeat_nodes.fetch_add(1, Ordering::Relaxed) + 1;
        if used > self.max_repeat_nodes {
            return Err(SofError::InvalidViewDefinition(format!(
                "repeat traversals collected more than {} nodes in one run",
                self.max_repeat_nodes
            )));
        }
        Ok(())
    }

    fn charge_row_combination(&self) -> Result<(), SofError> {
        self.check_cancelled()?;
        let used = RESOURCE_ROW_COMBINATIONS.with(|used| {
            let next = used.get().saturating_add(1);
            used.set(next);
            next
        });
        if used > self.max_row_combinations {
            return Err(SofError::InvalidViewDefinition(format!(
                "one resource expands to more than {} row combinations: sibling forEach, \
                 forEachOrNull and repeat clauses multiply each other's rows",
                self.max_row_combinations
            )));
        }
        Ok(())
    }
}

/// Cancels its [`RunLimits`] when dropped.
#[derive(Debug)]
pub struct CancelOnDrop(Arc<RunLimits>);

impl CancelOnDrop {
    /// A guard that cancels `limits` when it goes out of scope.
    pub fn new(limits: Arc<RunLimits>) -> Self {
        Self(limits)
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<RunLimits>>> = const { RefCell::new(None) };
    /// Row combinations charged to the resource this thread is expanding.
    static RESOURCE_ROW_COMBINATIONS: Cell<usize> = const { Cell::new(0) };
}

struct Restore(Option<Arc<RunLimits>>);

impl Drop for Restore {
    fn drop(&mut self) {
        let previous = self.0.take();
        CURRENT.with(|current| *current.borrow_mut() = previous);
    }
}

/// Runs `f` with `limits` applied to every engine call it makes on this
/// thread, including the rayon work those calls fan out.
pub fn with_run_limits<T>(limits: Arc<RunLimits>, f: impl FnOnce() -> T) -> T {
    scope(Some(limits), f)
}

/// The limits installed on this thread, to hand to [`scope`] on a worker.
pub(crate) fn current() -> Option<Arc<RunLimits>> {
    CURRENT.with(|current| current.borrow().as_ref().map(Arc::clone))
}

/// Runs `f` with exactly `limits` installed on this thread (`None` clears
/// them), restoring what was there before when `f` returns or unwinds.
pub(crate) fn scope<T>(limits: Option<Arc<RunLimits>>, f: impl FnOnce() -> T) -> T {
    let previous = CURRENT.with(|current| current.replace(limits));
    let _restore = Restore(previous);
    f()
}

/// [`SofError::Cancelled`] when the run on this thread was cancelled.
pub(crate) fn check_cancelled() -> Result<(), SofError> {
    CURRENT.with(|current| match current.borrow().as_ref() {
        Some(limits) => limits.check_cancelled(),
        None => Ok(()),
    })
}

/// Charges one `repeat` node to the run on this thread. Fails when the run was
/// cancelled or its budget is spent.
pub(crate) fn charge_repeat_node() -> Result<(), SofError> {
    CURRENT.with(|current| match current.borrow().as_ref() {
        Some(limits) => limits.charge_repeat_node(),
        None => Ok(()),
    })
}

struct RestoreRowCombinations(usize);

impl Drop for RestoreRowCombinations {
    fn drop(&mut self) {
        RESOURCE_ROW_COMBINATIONS.with(|used| used.set(self.0));
    }
}

/// Runs `f`, the expansion of one resource, with a fresh row combination
/// count on this thread, restoring the count that was there before when `f`
/// returns or unwinds.
pub(crate) fn resource_scope<T>(f: impl FnOnce() -> T) -> T {
    let _restore = RestoreRowCombinations(RESOURCE_ROW_COMBINATIONS.with(|used| used.replace(0)));
    f()
}

/// Charges one row combination to the resource this thread is expanding.
/// Fails when the run was cancelled or the resource's budget is spent.
pub(crate) fn charge_row_combination() -> Result<(), SofError> {
    CURRENT.with(|current| match current.borrow().as_ref() {
        Some(limits) => limits.charge_row_combination(),
        None => Ok(()),
    })
}

/// Runs a synchronous engine call on the blocking pool under default
/// [`RunLimits`] and awaits it.
///
/// The awaiting task stays free to be timed out or dropped. Dropping the
/// returned future (a request timeout, a client that went away) cancels the
/// run, which then stops at its next check instead of running to completion.
/// A panic in `f` is resumed on the awaiting task.
pub async fn run_blocking<T, F>(f: F) -> Result<T, SofError>
where
    F: FnOnce() -> Result<T, SofError> + Send + 'static,
    T: Send + 'static,
{
    run_blocking_with_limits(Arc::new(RunLimits::default()), f).await
}

/// Like [`run_blocking`], with the caller's `limits`.
pub async fn run_blocking_with_limits<T, F>(limits: Arc<RunLimits>, f: F) -> Result<T, SofError>
where
    F: FnOnce() -> Result<T, SofError> + Send + 'static,
    T: Send + 'static,
{
    let _cancel = CancelOnDrop::new(Arc::clone(&limits));
    match tokio::task::spawn_blocking(move || with_run_limits(limits, f)).await {
        Ok(result) => result,
        Err(join_error) => match join_error.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(_) => Err(SofError::Cancelled),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn no_limits_installed_means_no_checks() {
        assert!(current().is_none());
        assert!(check_cancelled().is_ok());
        assert!(charge_repeat_node().is_ok());
        resource_scope(|| {
            for _ in 0..10 {
                assert!(charge_row_combination().is_ok());
            }
        });
    }

    #[test]
    fn row_combinations_are_counted_per_resource() {
        let limits = Arc::new(RunLimits::default().with_max_row_combinations(3));
        with_run_limits(limits, || {
            for _ in 0..2 {
                resource_scope(|| {
                    for _ in 0..3 {
                        charge_row_combination().expect("within budget");
                    }
                    match charge_row_combination() {
                        Err(SofError::InvalidViewDefinition(message)) => assert!(
                            message.contains("more than 3 row combinations"),
                            "{message}"
                        ),
                        other => panic!("expected the budget to refuse, got {other:?}"),
                    }
                });
            }
        });
    }

    #[test]
    fn resource_scope_restores_the_enclosing_count() {
        let limits = Arc::new(RunLimits::default().with_max_row_combinations(2));
        with_run_limits(limits, || {
            resource_scope(|| {
                charge_row_combination().expect("first");
                resource_scope(|| {
                    charge_row_combination().expect("inner first");
                    charge_row_combination().expect("inner second");
                });
                charge_row_combination().expect("second");
                assert!(charge_row_combination().is_err());
            });
        });
    }

    #[test]
    fn budget_is_shared_across_charges_and_refuses_past_the_limit() {
        let limits = Arc::new(RunLimits::with_max_repeat_nodes(3));
        with_run_limits(Arc::clone(&limits), || {
            for _ in 0..3 {
                charge_repeat_node().expect("within budget");
            }
            match charge_repeat_node() {
                Err(SofError::InvalidViewDefinition(message)) => {
                    assert!(
                        message.contains("more than 3 nodes in one run"),
                        "{message}"
                    )
                }
                other => panic!("expected the budget to refuse, got {other:?}"),
            }
        });
        assert_eq!(limits.repeat_nodes(), 4);
    }

    #[test]
    fn cancel_fails_both_checks() {
        let limits = Arc::new(RunLimits::default());
        with_run_limits(Arc::clone(&limits), || {
            assert!(check_cancelled().is_ok());
            limits.cancel();
            assert!(matches!(check_cancelled(), Err(SofError::Cancelled)));
            assert!(matches!(charge_repeat_node(), Err(SofError::Cancelled)));
            assert!(matches!(charge_row_combination(), Err(SofError::Cancelled)));
        });
    }

    #[test]
    fn scope_restores_the_previous_limits() {
        let outer = Arc::new(RunLimits::default());
        with_run_limits(Arc::clone(&outer), || {
            scope(None, || assert!(current().is_none()));
            let seen = current().expect("outer limits restored");
            assert!(Arc::ptr_eq(&seen, &outer));
        });
        assert!(current().is_none());
    }

    #[test]
    fn cancel_on_drop_sets_the_flag() {
        let limits = Arc::new(RunLimits::default());
        drop(CancelOnDrop::new(Arc::clone(&limits)));
        assert!(limits.is_cancelled());
    }

    #[tokio::test]
    async fn run_blocking_returns_the_closure_result() {
        let value = run_blocking(|| Ok::<_, SofError>(7)).await.expect("ok");
        assert_eq!(value, 7);
    }

    #[tokio::test]
    async fn dropping_the_future_cancels_the_run() {
        let limits = Arc::new(RunLimits::default());
        let (done_tx, done_rx) = std::sync::mpsc::channel::<bool>();
        let run = run_blocking_with_limits(Arc::clone(&limits), move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while check_cancelled().is_ok() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            let _ = done_tx.send(check_cancelled().is_err());
            Ok::<_, SofError>(())
        });

        let timed_out = tokio::time::timeout(Duration::from_millis(200), run).await;
        assert!(timed_out.is_err(), "the run should outlive the timeout");

        let saw_cancel = tokio::task::spawn_blocking(move || {
            done_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("the run stopped")
        })
        .await
        .expect("join");
        assert!(saw_cancel, "the run should observe the cancellation");
        assert!(limits.is_cancelled());
    }
}
