//! Cancellation of blocking work that belongs to a request.
//!
//! A request runs its blocking work on a blocking thread, which keeps going
//! when the future of the request is dropped (the request timeout of the
//! server, or a client that went away). [`request_blocking`] ties the two
//! together: it marks the blocking thread with a flag that is raised when the
//! awaiting future is dropped. Work on that thread reads the flag with
//! [`cancelled`] or [`check`] and ends early once it is raised.
//!
//! Work that is not started through [`request_blocking`] (startup, imports,
//! background threads) has no flag and is never stopped.
//!
//! The flag is only ever raised, so testing it at the time of a write covers
//! everything computed before.

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::task::{AbortHandle, JoinError};

use crate::error::HtsError;

thread_local! {
    static CANCEL: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
}

/// Puts the previous flag of this thread back when dropped.
#[must_use]
pub(crate) struct Restore(Option<Arc<AtomicBool>>);

impl Drop for Restore {
    fn drop(&mut self) {
        let previous = self.0.take();
        CANCEL.with(|cell| *cell.borrow_mut() = previous);
    }
}

fn swap(flag: Option<Arc<AtomicBool>>) -> Restore {
    Restore(CANCEL.with(|cell| cell.replace(flag)))
}

/// Whether the request this thread is working for has been dropped.
pub(crate) fn cancelled() -> bool {
    CANCEL.with(|cell| {
        cell.borrow()
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    })
}

/// Fails once the request this thread is working for has been dropped.
///
/// For loops that issue many short statements, each of which may finish
/// before the progress handler is consulted, ahead of a shielded cache fill,
/// and on every row of a loop that computes over rows already read, such as
/// matching a `regex` filter: no statement runs there that could be
/// interrupted, and reading the flag costs little next to one match (#3779).
/// Nobody waits for the error: it only ends the abandoned work.
pub(crate) fn check() -> Result<(), HtsError> {
    if cancelled() {
        return Err(HtsError::TooCostly(
            "the request was abandoned before its database work finished".to_string(),
        ));
    }
    Ok(())
}

/// Suspends cancellation on this thread until the returned guard is dropped.
///
/// For writes that fill a cache shared by later requests: their cost is set
/// by the stored data, and interrupting one only makes the next request
/// start it again.
#[cfg(feature = "sqlite")]
pub(crate) fn shield() -> Restore {
    swap(None)
}

/// Marks this thread as working for a request that was already dropped.
#[cfg(test)]
pub(crate) fn abandoned_for_test() -> Restore {
    swap(Some(Arc::new(AtomicBool::new(true))))
}

/// Marks this thread as working for a request that is still awaited, and
/// returns the flag that abandons it when set.
#[cfg(test)]
pub(crate) fn awaited_for_test() -> (Restore, Arc<AtomicBool>) {
    let flag = Arc::new(AtomicBool::new(false));
    (swap(Some(Arc::clone(&flag))), flag)
}

struct CancelOnDrop {
    flag: Arc<AtomicBool>,
    abort: AbortHandle,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.flag.store(true, Ordering::Relaxed);
        self.abort.abort();
    }
}

/// Runs `work` on a blocking thread on behalf of the awaiting request.
///
/// Dropping the returned future before it completes raises the flag of that
/// thread: a SQLite statement `work` is running on a pooled connection is
/// interrupted, the ones it starts afterwards fail, and a loop that calls
/// [`check`] ends. Work that has not started yet is not run at all.
pub(crate) async fn request_blocking<F, T>(work: F) -> Result<T, JoinError>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let flag = Arc::new(AtomicBool::new(false));
    let scope_flag = Arc::clone(&flag);
    let handle = tokio::task::spawn_blocking(move || {
        let _scope = swap(Some(scope_flag));
        work()
    });
    let _cancel = CancelOnDrop {
        flag,
        abort: handle.abort_handle(),
    };
    handle.await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn a_blocking_thread_keeps_no_flag_after_its_request() {
        let inside = request_blocking(|| CANCEL.with(|cell| cell.borrow().is_some()))
            .await
            .expect("join");
        assert!(inside);

        let after = tokio::task::spawn_blocking(|| CANCEL.with(|cell| cell.borrow().is_some()))
            .await
            .expect("join");
        assert!(!after);
    }

    /// A loop that checks on every item stops at the first item after the
    /// flag is raised, wherever in the loop that happens (#3779).
    #[test]
    fn check_fails_on_the_first_item_after_the_flag_is_raised() {
        for raised_after in [0usize, 1, 2, 255, 256, 257] {
            let (_scope, flag) = awaited_for_test();
            let mut handled = 0usize;
            let outcome: Result<(), HtsError> = (0..1000usize).try_for_each(|index| {
                check()?;
                handled += 1;
                if index + 1 == raised_after {
                    flag.store(true, Ordering::Relaxed);
                }
                Ok(())
            });
            if raised_after == 0 {
                assert!(outcome.is_ok());
                assert_eq!(handled, 1000);
            } else {
                assert!(matches!(outcome, Err(HtsError::TooCostly(_))));
                assert_eq!(handled, raised_after);
            }
        }
    }

    /// Loops over items without running a statement, for at most `limit` so
    /// a failing test still ends.
    fn loop_until_abandoned(limit: Duration) -> Result<(), HtsError> {
        let started = std::time::Instant::now();
        let mut index = 0usize;
        while started.elapsed() < limit {
            check()?;
            index = std::hint::black_box(index + 1);
        }
        Ok(())
    }

    #[tokio::test]
    async fn dropping_the_request_ends_a_loop_that_checks_the_flag() {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel();

        let mut request = Box::pin(request_blocking(move || {
            let _ = started_tx.send(());
            let _ = done_tx.send(loop_until_abandoned(Duration::from_secs(30)));
        }));

        tokio::select! {
            _ = &mut request => panic!("the loop should still be running"),
            started = started_rx => started.expect("the work should have started"),
        }
        drop(request);

        let outcome =
            tokio::task::spawn_blocking(move || done_rx.recv_timeout(Duration::from_secs(60)))
                .await
                .expect("join")
                .expect("the abandoned work should report back");
        assert!(matches!(outcome, Err(HtsError::TooCostly(_))));
    }
}
