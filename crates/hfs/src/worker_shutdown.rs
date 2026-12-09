//! Graceful shutdown of the in-process bulk export and submit worker pools
//! (#1531).
//!
//! Without this, a stopping server dropped its workers along with the runtime,
//! and every job they held stayed leased until the lease expired
//! (`HFS_BULK_{EXPORT,SUBMIT}_LEASE_DURATION`, 60 s by default). During a
//! rolling restart no other instance could pick those jobs up in the
//! meantime. Now the shutdown path cancels a shared token: each worker stops
//! claiming, stops its job at a safe boundary, releases the lease, and exits.
//! [`WorkerPools::drain`] waits for that, up to a deadline.
//!
//! The pools are process-global because the worker pools are spawned deep in
//! each backend's bootstrap and the HTTP server is started from a different
//! place. Threading one handle through every combination would add a
//! parameter to a dozen functions for no gain.
//!
//! The pools also know the local scratch directories of the S3 output stores
//! the workers write to, and remove them once the workers have stopped. A
//! store can outlive the server in a process-wide registry, so its own `Drop`
//! is not a reliable place for that.

use std::future::Future;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

/// How long shutdown waits for the workers to release their leases when
/// `HFS_WORKER_SHUTDOWN_TIMEOUT` is unset. Kept below the 30 s grace period
/// that Kubernetes and most process supervisors allow before `SIGKILL`.
const DEFAULT_DRAIN_TIMEOUT: Duration = Duration::from_secs(20);

static POOLS: LazyLock<WorkerPools> = LazyLock::new(WorkerPools::default);

/// The process's bulk worker pools.
pub(crate) fn pools() -> &'static WorkerPools {
    &POOLS
}

/// The bulk export and submit worker loops, and the token that stops them.
#[derive(Default)]
pub(crate) struct WorkerPools {
    shutdown: CancellationToken,
    tracker: TaskTracker,
    scratch_dirs: Mutex<Vec<PathBuf>>,
}

impl WorkerPools {
    /// The token a worker watches: cancelled once shutdown begins.
    pub(crate) fn token(&self) -> CancellationToken {
        self.shutdown.clone()
    }

    /// Spawns a worker loop that shutdown waits for.
    pub(crate) fn spawn<F>(&self, worker: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.tracker.spawn(worker);
    }

    /// Tells every worker to stop claiming and to hand its lease back.
    pub(crate) fn begin_shutdown(&self) {
        self.shutdown.cancel();
    }

    /// Stops the workers and waits, up to `timeout`, for each to release its
    /// lease and exit. Returns whether all of them did.
    ///
    /// A worker still running at the deadline is dropped with the runtime,
    /// and its lease lapses on its own, as it did before #1531.
    pub(crate) async fn drain(&self, timeout: Duration) -> bool {
        self.begin_shutdown();
        self.tracker.close();
        tokio::time::timeout(timeout, self.tracker.wait())
            .await
            .is_ok()
    }

    /// How many worker loops are still running.
    pub(crate) fn running(&self) -> usize {
        self.tracker.len()
    }

    /// Records a scratch directory the workers buffer output in, for
    /// [`Self::remove_scratch_dirs`] to delete at shutdown.
    #[cfg(any(feature = "s3", test))]
    pub(crate) fn own_scratch_dir(&self, dir: PathBuf) {
        self.scratch_dirs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(dir);
    }

    /// Deletes every recorded scratch directory and what is in it. Call it
    /// after [`Self::drain`], when no worker is writing there any more.
    pub(crate) fn remove_scratch_dirs(&self) {
        let dirs = std::mem::take(
            &mut *self
                .scratch_dirs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        for dir in dirs {
            match std::fs::remove_dir_all(&dir) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => tracing::warn!(
                    %error,
                    dir = %dir.display(),
                    "could not remove the bulk output scratch directory"
                ),
            }
        }
    }
}

/// `HFS_WORKER_SHUTDOWN_TIMEOUT`, in seconds: how long shutdown waits for the
/// bulk workers to release their leases.
pub(crate) fn drain_timeout() -> Duration {
    parse_drain_timeout(std::env::var("HFS_WORKER_SHUTDOWN_TIMEOUT").ok().as_deref())
}

fn parse_drain_timeout(value: Option<&str>) -> Duration {
    match value.map(str::trim) {
        None | Some("") => DEFAULT_DRAIN_TIMEOUT,
        Some(raw) => match raw.parse::<u64>() {
            Ok(secs) => Duration::from_secs(secs),
            Err(_) => {
                tracing::warn!(
                    value = raw,
                    default_secs = DEFAULT_DRAIN_TIMEOUT.as_secs(),
                    "HFS_WORKER_SHUTDOWN_TIMEOUT is not a whole number of seconds; using the default"
                );
                DEFAULT_DRAIN_TIMEOUT
            }
        },
    }
}

/// Sleeps for `period` unless shutdown begins first. Returns `true` when
/// shutdown began, so a worker loop can stop without waiting out its idle poll.
pub(crate) async fn idle(shutdown: &CancellationToken, period: Duration) -> bool {
    tokio::select! {
        biased;
        _ = shutdown.cancelled() => true,
        _ = tokio::time::sleep(period) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drain_timeout_defaults_and_parses_seconds() {
        assert_eq!(parse_drain_timeout(None), DEFAULT_DRAIN_TIMEOUT);
        assert_eq!(parse_drain_timeout(Some(" ")), DEFAULT_DRAIN_TIMEOUT);
        assert_eq!(parse_drain_timeout(Some("5")), Duration::from_secs(5));
        assert_eq!(parse_drain_timeout(Some("0")), Duration::ZERO);
        assert_eq!(parse_drain_timeout(Some("soon")), DEFAULT_DRAIN_TIMEOUT);
    }

    #[tokio::test]
    async fn drain_stops_idle_workers_and_waits_for_them() {
        let pools = WorkerPools::default();
        for _ in 0..3 {
            let shutdown = pools.token();
            pools.spawn(async move { while !idle(&shutdown, Duration::from_secs(3600)).await {} });
        }
        assert_eq!(pools.running(), 3);
        assert!(pools.drain(Duration::from_secs(5)).await);
        assert_eq!(pools.running(), 0);
    }

    #[test]
    fn remove_scratch_dirs_deletes_each_recorded_directory_and_its_parts() {
        let root = std::env::temp_dir().join(format!(
            "hfs-worker-shutdown-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let export = root.join("export-s3-scratch");
        let submit = root.join("submit-s3-scratch");
        let part = export.join("t1").join("job-1");
        std::fs::create_dir_all(&part).unwrap();
        std::fs::write(part.join("output-Patient-0-1.tmp"), b"{}").unwrap();
        std::fs::create_dir_all(&submit).unwrap();

        let pools = WorkerPools::default();
        pools.own_scratch_dir(export.clone());
        pools.own_scratch_dir(submit.clone());
        pools.own_scratch_dir(root.join("never-created"));
        pools.remove_scratch_dirs();
        assert!(!export.exists());
        assert!(!submit.exists());

        // The list is spent: a directory created afterwards is left alone.
        std::fs::create_dir_all(&export).unwrap();
        pools.remove_scratch_dirs();
        assert!(export.exists());

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn drain_gives_up_on_a_worker_that_outlives_the_deadline() {
        let pools = WorkerPools::default();
        pools.spawn(std::future::pending());
        assert!(!pools.drain(Duration::from_millis(50)).await);
        assert_eq!(pools.running(), 1);
    }
}
