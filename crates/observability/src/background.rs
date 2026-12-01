//! Panic containment for long-lived background loops (#3065).
//!
//! A periodic task spawned with `tokio::spawn` ends for the life of the
//! process when one of its iterations panics: tokio drops the panic with the
//! task and the server keeps answering requests. [`guard`] runs one iteration
//! so that a panic ends only that iteration: it is logged at `ERROR`, counted
//! in `hfs_background_task_panics_total{task}`, and the loop goes on to its
//! next iteration.
//!
//! ## Cardinality
//!
//! The only label is `task`, a `&'static str` chosen at the call site. The
//! panic message goes to the log, never into a label.
//!
//! Every function is safe to call without an installed recorder: the
//! [`metrics`] facade then records into its no-op recorder.

use std::any::Any;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::task::Poll;

/// Counter: iterations of a background task that ended in a panic, labelled
/// by `task`.
pub const TASK_PANICS: &str = "hfs_background_task_panics_total";

/// Run one iteration of the background task `task`.
///
/// Returns the iteration's output, or `None` when it panicked. A panic is
/// logged and counted ([`record_panic`]); the iteration's future is dropped
/// and not polled again.
pub async fn guard<F>(task: &'static str, iteration: F) -> Option<F::Output>
where
    F: Future,
{
    let mut iteration = std::pin::pin!(iteration);
    let outcome = std::future::poll_fn(|cx| {
        match catch_unwind(AssertUnwindSafe(|| iteration.as_mut().poll(cx))) {
            Ok(Poll::Pending) => Poll::Pending,
            Ok(Poll::Ready(output)) => Poll::Ready(Ok(output)),
            Err(payload) => Poll::Ready(Err(payload)),
        }
    })
    .await;
    match outcome {
        Ok(output) => Some(output),
        Err(payload) => {
            record_panic(task, panic_message(payload.as_ref()));
            None
        }
    }
}

/// Log and count one panicked iteration of `task`. For a caller that learns
/// of the panic some other way than [`guard`], such as a `JoinError`.
pub fn record_panic(task: &'static str, message: &str) {
    tracing::error!(
        task,
        panic = message,
        "Background task iteration panicked; the task continues with its next iteration"
    );
    metrics::counter!(TASK_PANICS, "task" => task).increment(1);
}

/// The message of a panic payload, when it carries one.
pub fn panic_message(payload: &(dyn Any + Send)) -> &str {
    if let Some(message) = payload.downcast_ref::<&'static str>() {
        *message
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.as_str()
    } else {
        "panic payload is not a string"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
    }

    fn fail() -> u32 {
        panic!("boom")
    }

    #[test]
    fn an_iteration_that_completes_returns_its_output() {
        let output = runtime().block_on(guard("test_task", async { 7 }));
        assert_eq!(output, Some(7));
    }

    #[test]
    fn a_panicking_iteration_returns_none() {
        let output = runtime().block_on(guard("test_task", async { fail() }));
        assert_eq!(output, None);
    }

    #[test]
    fn a_panic_after_an_await_is_caught() {
        let output = runtime().block_on(guard("test_task", async {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            fail()
        }));
        assert_eq!(output, None);
    }

    /// The shape every periodic task has: a spawned loop whose iterations go
    /// through [`guard`]. A panic in one iteration must not end the task.
    #[test]
    fn a_spawned_loop_survives_a_panicking_iteration() {
        let rt = runtime();
        let passes = Arc::new(AtomicUsize::new(0));
        let completed = Arc::new(AtomicUsize::new(0));
        let task = rt.spawn({
            let (passes, completed) = (passes.clone(), completed.clone());
            async move {
                loop {
                    guard("test_task", async {
                        let pass = passes.fetch_add(1, Ordering::SeqCst);
                        assert!(pass != 1, "second pass panics");
                        completed.fetch_add(1, Ordering::SeqCst);
                    })
                    .await;
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                }
            }
        });
        rt.block_on(async {
            while passes.load(Ordering::SeqCst) < 4 {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        });
        assert!(!task.is_finished(), "the loop outlives the panic");
        assert!(completed.load(Ordering::SeqCst) >= 2);
        assert_eq!(
            completed.load(Ordering::SeqCst) + 1,
            passes.load(Ordering::SeqCst)
        );
        task.abort();
    }

    #[test]
    fn panic_message_reads_str_and_string_payloads() {
        let from_str = std::panic::catch_unwind(|| panic!("static message")).unwrap_err();
        assert_eq!(panic_message(from_str.as_ref()), "static message");
        let from_string = std::panic::catch_unwind(|| panic!("formatted {}", 3)).unwrap_err();
        assert_eq!(panic_message(from_string.as_ref()), "formatted 3");
        let other = std::panic::catch_unwind(|| std::panic::panic_any(5_u8)).unwrap_err();
        assert_eq!(
            panic_message(other.as_ref()),
            "panic payload is not a string"
        );
    }

    /// Renders through a recorder built exactly as [`crate::metrics::init`]
    /// builds the global one, installed only for this thread.
    #[test]
    fn a_panic_is_counted_by_task_only() {
        let recorder = crate::metrics::builder("test").build_recorder();
        let handle = recorder.handle();
        let rt = runtime();
        metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                guard("wal", async { panic!("first") }).await;
                guard("wal", async { panic!("second") }).await;
                guard("cleanup", async { panic!("third") }).await;
                guard("quiet", async {}).await;
            });
        });
        let text = handle.render();

        let series = |task: &str, value: u64| {
            text.lines().any(|line| {
                line.starts_with(TASK_PANICS)
                    && line.contains(&format!("task=\"{task}\""))
                    && line.ends_with(&format!(" {value}"))
            })
        };
        assert!(series("wal", 2), "wal counted twice:\n{text}");
        assert!(series("cleanup", 1), "cleanup counted once:\n{text}");
        assert!(
            !text.contains("task=\"quiet\""),
            "no panic, no series:\n{text}"
        );

        for line in text.lines().filter(|line| line.starts_with(TASK_PANICS)) {
            let Some((_, labels)) = line.split_once('{') else {
                continue;
            };
            let labels = labels.split_once('}').map(|(l, _)| l).unwrap_or(labels);
            for label in labels.split(',') {
                let key = label.split_once('=').map(|(k, _)| k).unwrap_or(label);
                assert!(
                    ["service", "task"].contains(&key),
                    "unexpected label {key} in: {line}"
                );
            }
        }
    }
}
