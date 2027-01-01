//! Bulk submit implementation for SQLite backend.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use helios_fhir::FhirVersion;
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::time::Duration as StdDuration;
use tokio::io::AsyncBufRead;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::core::ResourceStorage;
use crate::core::bulk_export::ExportJobId;
use crate::core::bulk_export_worker::{LeaseError, WorkerId};
use crate::core::bulk_submit::{
    BulkEntryOutcome, BulkEntryResult, BulkProcessingOptions, BulkSubmitProvider,
    BulkSubmitRollbackProvider, ChangeType, EntryCountSummary, EntryResultContinuation,
    EntryResultCursor, EntryResultPage, ImportMode, ManifestPhase, ManifestStatus, NdjsonEntry,
    PagedEntryResult, StreamProcessingResult, StreamingBulkSubmitProvider, SubmissionChange,
    SubmissionId, SubmissionManifest, SubmissionStatus, SubmissionSummary, UnindexedEntry,
    invalid_entry_result_page,
};
use crate::core::bulk_submit_publication::{
    ManifestPublicationResult, ManifestPublicationStatus, canonical_publication_files,
};
use crate::core::bulk_submit_secrets::{self, FetchSecretScope};
use crate::core::bulk_submit_worker::split_file_progress;
use crate::core::bulk_submit_worker::{
    ManifestFetchParams, ManifestLease, ManifestWorkerView, PendingReindex, PollTokenTarget,
    SubmitClaimStrategy, SubmitFileRecord, SubmitFileRow, SubmitWorkerStorage,
};
use crate::error::{
    BackendError, BulkSubmitError, QueryErrorExt, StorageError, StorageResult,
    classify_sqlite_error,
};
use crate::search::reindex_checkpoint::{CheckpointProgress, ReindexCheckpoint};
use crate::tenant::{TenantContext, TenantId, TenantPermissions};

use super::SqliteBackend;
use super::backend::OnDrop;
use super::storage::PreparedIndex;

/// One ingested entry: its receipt, the rollback record its write warrants,
/// and the resource as committed (absent when nothing was written).
type IngestedEntry = (
    BulkEntryResult,
    Option<SubmissionChange>,
    Option<crate::types::StoredResource>,
);

/// Process-local lock serializing manifest claims for the single-instance SQLite
/// job store (SQLite has no `SELECT … FOR UPDATE SKIP LOCKED`).
static SUBMIT_CLAIM_LOCK: Mutex<()> = Mutex::const_new(());

/// Builds a `LeaseError::LeaseLost` for a submit manifest (the shared variant
/// carries an `ExportJobId`, so we encode `submission/manifest` into it).
/// The per-file progress of the leased manifest as `(file URL, highest
/// charged line, completed)` rows (#1610), in a stable order.
fn file_progress_rows(
    conn: &rusqlite::Connection,
    lease: &ManifestLease,
) -> StorageResult<Vec<(String, u64, bool)>> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT file_url, max_line, completed FROM bulk_manifest_file_progress
             WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3
               AND manifest_id = ?4
             ORDER BY file_url",
        )
        .map_err(|e| internal_error(format!("prepare file progress read: {e}")))?;
    let rows = stmt
        .query_map(
            params![
                lease.tenant.tenant_id().as_str(),
                lease.submission_id.submitter,
                lease.submission_id.submission_id,
                lease.manifest_id
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?.max(0) as u64,
                    row.get::<_, i64>(2)? != 0,
                ))
            },
        )
        .map_err(|e| internal_error(format!("read file progress: {e}")))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| internal_error(format!("read file progress: {e}")))
}

/// The scope a manifest's fetch credentials are sealed for
/// (GHSA-g93p-8hm6-4f25).
fn fetch_secret_scope<'a>(
    tenant: &'a TenantContext,
    id: &'a SubmissionId,
    manifest_id: &'a str,
) -> FetchSecretScope<'a> {
    FetchSecretScope {
        tenant: tenant.tenant_id().as_str(),
        submitter: &id.submitter,
        submission_id: &id.submission_id,
        manifest_id,
    }
}

fn lease_lost(lease: &ManifestLease) -> LeaseError {
    LeaseError::LeaseLost {
        job_id: ExportJobId::from_string(format!("{}/{}", lease.submission_id, lease.manifest_id)),
    }
}

/// Derives the ingest FHIR version from a stored `outputFormat` MIME string.
fn fhir_version_from_output_format(output_format: Option<&str>) -> FhirVersion {
    output_format
        .and_then(|fmt| {
            fmt.split(';').find_map(|part| {
                let part = part.trim();
                part.strip_prefix("fhirVersion=")
                    .and_then(FhirVersion::from_mime_param)
            })
        })
        .unwrap_or_else(FhirVersion::default_enabled)
}

fn internal_error(message: String) -> StorageError {
    StorageError::Backend(BackendError::Internal {
        backend_name: "sqlite".to_string(),
        message,
        source: None,
    })
}

/// Retry budget for a write guarded by `lease`.
///
/// Half the lease so the retries always end while the lease is still ours:
/// each attempt can itself block for up to the connection's `busy_timeout`,
/// so a budget counted in *attempts* rather than wall-clock time could run
/// well past the lease, let it lapse, and let a second worker claim the
/// manifest under us (#942).
fn lease_retry_budget(lease: &ManifestLease) -> StdDuration {
    lease.lease_duration / 2
}

/// Bounded retry for the manifest bookkeeping writes — the `bulk_manifests`
/// lease, progress and lifecycle `UPDATE`s, and the `bulk_submit_files`
/// insert — each of which runs outside the ingest batch's own transaction.
///
/// Every ingest batch holds SQLite's single write lock for its whole
/// extraction + insert span, so a bookkeeping write queued behind such a hold
/// can outlast `busy_timeout` and fail with `SQLITE_BUSY` even though the
/// database is healthy. Aborting the whole manifest over one contended
/// bookkeeping write is disproportionate (#942): these writes are safe to
/// reissue — an attempt that fails busy/locked never acquired the write lock,
/// so the statement was rolled back and changed nothing — and every one of
/// them is guarded by the lease's `worker_id`/`fencing_token`. Each attempt
/// checks out a fresh pooled connection so no pool slot is held across the
/// backoff sleep.
///
/// `budget` bounds the *elapsed time* spent retrying, not the number of
/// attempts, because a single attempt can block for a whole `busy_timeout`.
/// The first attempt always runs, so a zero budget still issues the write
/// once. Every caller holds a lease and so passes [`lease_retry_budget`].
///
/// Only busy/locked — classified as [`BackendError::Unavailable`] by
/// [`classify_sqlite_error`] — is retried; every other error surfaces
/// immediately. Call sites that report [`LeaseError`] must therefore classify
/// with [`classify_sqlite_error`] *before* wrapping, or the busy never
/// reaches this loop.
///
/// # Write paths deliberately left outside this helper
///
/// Two classes of write still abort on a busy, because retrying them is not
/// obviously safe and needs its own design rather than being folded in here:
///
/// * The manifest **claim** (`claim_next_manifest`): a `SELECT` followed by an
///   `UPDATE` that are not one atomic statement, and the `UPDATE` matches on
///   the *old* fencing token, so a retry has to re-read the row rather than
///   reissue the same statement. A lost claim is also self-healing — the
///   manifest stays `pending` and the next poll picks it up.
/// * The **per-entry** `bulk_submit_entries` inserts inside a batch
///   transaction, and the manifest counter/`updated_at` writes that ride that
///   same transaction. There the busy can surface on `COMMIT`, which leaves
///   the transaction open, so a retry must roll back and replay the whole
///   batch, not just the failing statement.
async fn retry_bookkeeping_on_busy<T>(
    what: &str,
    budget: StdDuration,
    mut attempt: impl FnMut() -> StorageResult<T>,
) -> StorageResult<T> {
    // Tokio's clock, not `std`'s, so the budget can be exercised under
    // `tokio::time::pause()`. Identical behaviour on a live runtime.
    let started = tokio::time::Instant::now();
    let mut backoff = StdDuration::from_millis(50);
    let mut attempt_no = 1u32;
    loop {
        match attempt() {
            Err(StorageError::Backend(BackendError::Unavailable { message, .. }))
                if started.elapsed() + backoff < budget =>
            {
                tracing::warn!(
                    attempt = attempt_no,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    budget_ms = budget.as_millis() as u64,
                    backoff_ms = backoff.as_millis() as u64,
                    "sqlite busy during {what}; retrying: {message}"
                );
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(StdDuration::from_secs(1));
                attempt_no += 1;
            }
            other => return other,
        }
    }
}

/// [`retry_bookkeeping_on_busy`], with every attempt on a blocking thread
/// (#1127).
///
/// The synchronous helper runs each attempt inline on the calling task, and an
/// attempt waiting on SQLite's write lock parks that runtime thread for up to a
/// whole `busy_timeout` with no await point. The lease keeper bounds each
/// heartbeat with `tokio::time::timeout`, and a timeout cannot fire on a future
/// that blocks instead of pending: behind a multi-minute WAL checkpoint the
/// heartbeat landed only after its lease had expired and a sibling worker had
/// reclaimed the manifest, and the whole corpus was walked a second time.
///
/// Here each attempt goes through
/// [`SqliteBackend::run_blocking_to_completion`], so the future stays pending
/// while the statement waits, the caller's timeout works, and the runtime
/// thread keeps serving the other tasks. The retry policy is
/// the synchronous helper's: an elapsed-time budget, only busy/locked retried,
/// the first attempt always issued. `attempt` builds a fresh `'static` closure
/// for each try.
///
/// Dropping the returned future does not cancel an attempt already running on
/// its blocking thread (see `run_blocking_to_completion`); it completes or
/// fails busy on its own. Every write routed here is fenced by the lease, and each issued
/// statement applies at most once, so a straggler cannot corrupt a manifest
/// another worker now owns.
///
/// The tenant registry admin paths in `storage.rs` reuse it too (#1827): on
/// the shared-cache in-memory database a concurrent reader makes a write fail
/// at once with `SQLITE_LOCKED`, which `busy_timeout` never retries.
pub(super) async fn retry_bookkeeping_on_busy_async<T, F>(
    backend: &SqliteBackend,
    what: &str,
    budget: StdDuration,
    attempt: impl FnMut() -> F,
) -> StorageResult<T>
where
    T: Send + 'static,
    F: FnOnce(&rusqlite::Connection) -> StorageResult<T> + Send + 'static,
{
    retry_on_busy_async(backend, OnDrop::Finish, what, budget, attempt).await
}

/// [`retry_bookkeeping_on_busy_async`] for attempts that only read: dropping
/// the returned future interrupts the attempt in progress.
pub(super) async fn retry_bookkeeping_read_on_busy_async<T, F>(
    backend: &SqliteBackend,
    what: &str,
    budget: StdDuration,
    attempt: impl FnMut() -> F,
) -> StorageResult<T>
where
    T: Send + 'static,
    F: FnOnce(&rusqlite::Connection) -> StorageResult<T> + Send + 'static,
{
    retry_on_busy_async(backend, OnDrop::Interrupt, what, budget, attempt).await
}

async fn retry_on_busy_async<T, F>(
    backend: &SqliteBackend,
    on_drop: OnDrop,
    what: &str,
    budget: StdDuration,
    mut attempt: impl FnMut() -> F,
) -> StorageResult<T>
where
    T: Send + 'static,
    F: FnOnce(&rusqlite::Connection) -> StorageResult<T> + Send + 'static,
{
    let started = tokio::time::Instant::now();
    let mut backoff = StdDuration::from_millis(50);
    let mut attempt_no = 1u32;
    loop {
        match backend.run_blocking_with(on_drop, attempt()).await {
            Err(StorageError::Backend(BackendError::Unavailable { message, .. }))
                if started.elapsed() + backoff < budget =>
            {
                tracing::warn!(
                    attempt = attempt_no,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    budget_ms = budget.as_millis() as u64,
                    backoff_ms = backoff.as_millis() as u64,
                    "sqlite busy during {what}; retrying: {message}"
                );
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(StdDuration::from_secs(1));
                attempt_no += 1;
            }
            other => return other,
        }
    }
}

/// How long the file-boundary `TRUNCATE` checkpoint may wait on readers and
/// writers before it gives up and leaves the rest for the next boundary
/// (#1127).
const CHECKPOINT_TRUNCATE_BUSY_TIMEOUT: StdDuration = StdDuration::from_secs(1);

/// How long one heartbeat attempt may wait on the write lock (#1127). The
/// retry loop around it spends the lease's budget in short attempts, so an
/// attempt the keeper's timeout abandoned frees its pooled connection within
/// this bound instead of holding it for a whole default `busy_timeout`.
const HEARTBEAT_ATTEMPT_BUSY_TIMEOUT: StdDuration = StdDuration::from_secs(1);

/// A file-boundary checkpoint slower than this is logged at `warn`: every
/// writer, the lease heartbeat included, waited behind it.
const SLOW_CHECKPOINT: StdDuration = StdDuration::from_secs(5);

/// Shortens a connection's `busy_timeout` and restores the previous value when
/// dropped, on every path out, a panic included (#1127). Pooled connections
/// are reused as they are returned, so a timeout left short would make every
/// later statement on that connection give up after a second.
struct BusyTimeoutGuard<'c> {
    conn: &'c rusqlite::Connection,
    restore: StdDuration,
}

impl<'c> BusyTimeoutGuard<'c> {
    fn shorten(conn: &'c rusqlite::Connection, to: StdDuration) -> rusqlite::Result<Self> {
        let restore_ms: i64 = conn.query_row("PRAGMA busy_timeout", [], |row| row.get(0))?;
        let restore = StdDuration::from_millis(u64::try_from(restore_ms).unwrap_or(0));
        conn.busy_timeout(to)?;
        Ok(Self { conn, restore })
    }
}

impl Drop for BusyTimeoutGuard<'_> {
    fn drop(&mut self) {
        if let Err(error) = self.conn.busy_timeout(self.restore) {
            tracing::warn!(
                %error,
                restore_ms = self.restore.as_millis() as u64,
                "could not restore a sqlite connection's busy_timeout after shortening it"
            );
        }
    }
}

/// How long writes of the `index_pending` marker and the rebuild checkpoint may
/// retry a lock conflict.
const MARKER_RETRY_BUDGET: StdDuration = StdDuration::from_secs(5);

/// `PRAGMA synchronous` levels, as SQLite reports them.
const SYNCHRONOUS_FULL: i64 = 2;

/// Raises a connection to `synchronous = FULL` and restores the previous level
/// when dropped, on every path out (#4342). Connections run at `NORMAL` under
/// WAL, where a power failure can take back the transactions committed since the
/// last checkpoint; a commit at `FULL` syncs the WAL, and with it everything
/// committed before. Left raised, every later commit on this pooled connection
/// would pay for that sync. Must be taken outside a transaction, where SQLite
/// ignores the change.
struct SynchronousGuard<'c> {
    conn: &'c rusqlite::Connection,
    restore: i64,
}

impl<'c> SynchronousGuard<'c> {
    fn full(conn: &'c rusqlite::Connection) -> rusqlite::Result<Self> {
        let restore = conn.query_row("PRAGMA synchronous", [], |row| row.get(0))?;
        if restore < SYNCHRONOUS_FULL {
            conn.execute_batch("PRAGMA synchronous = FULL;")?;
        }
        Ok(Self { conn, restore })
    }
}

impl Drop for SynchronousGuard<'_> {
    fn drop(&mut self) {
        if self.restore >= SYNCHRONOUS_FULL {
            return;
        }
        if let Err(error) = self
            .conn
            .execute_batch(&format!("PRAGMA synchronous = {};", self.restore))
        {
            tracing::warn!(
                %error,
                restore = self.restore,
                "could not restore a sqlite connection's synchronous level after raising it"
            );
        }
    }
}

/// The checkpoint of `tenant_id`, or `None` when there is none this build can
/// read.
fn read_reindex_checkpoint(
    conn: &rusqlite::Connection,
    tenant_id: &str,
) -> StorageResult<Option<ReindexCheckpoint>> {
    let row: Option<(String, String, String)> = conn
        .query_row(
            "SELECT run_id, scope, progress FROM search_reindex_checkpoints
             WHERE tenant_id = ?1",
            params![tenant_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .or_query_error("read reindex checkpoint")?;
    Ok(row
        .and_then(|(run_id, scope, progress)| ReindexCheckpoint::decode(run_id, &scope, &progress)))
}

/// Deletes the checkpoint of `tenant_id` whoever owns it, inside the caller's
/// transaction. For whatever invalidates the progress; a run that finishes
/// uses the fenced `clear_reindex_checkpoint`.
pub(super) fn delete_reindex_checkpoint(
    conn: &rusqlite::Connection,
    tenant_id: &str,
) -> StorageResult<()> {
    conn.execute(
        "DELETE FROM search_reindex_checkpoints WHERE tenant_id = ?1",
        params![tenant_id],
    )
    .or_query_error("delete reindex checkpoint")?;
    Ok(())
}

/// What one file-boundary WAL checkpoint did (#1127).
#[derive(Debug, Clone, Copy)]
pub(super) struct CheckpointReport {
    /// Frames in the WAL when the checkpoint started.
    pub(super) wal_frames: i64,
    /// Frames the `PASSIVE` pass copied into the database.
    pub(super) passive_checkpointed: i64,
    /// Whether the `TRUNCATE` pass gave up on a reader or writer.
    pub(super) truncate_busy: bool,
    /// Frames left in the WAL after the `TRUNCATE` pass (0 once truncated).
    pub(super) truncate_frames: i64,
    pub(super) page_size: i64,
    pub(super) duration: StdDuration,
}

impl CheckpointReport {
    pub(super) fn wal_bytes(&self) -> i64 {
        self.wal_frames.max(0).saturating_mul(self.page_size.max(0))
    }

    fn log(&self) {
        let duration_ms = self.duration.as_millis() as u64;
        if self.duration > SLOW_CHECKPOINT {
            tracing::warn!(
                wal_frames = self.wal_frames,
                wal_bytes = self.wal_bytes(),
                passive_checkpointed = self.passive_checkpointed,
                truncate_busy = self.truncate_busy,
                truncate_frames = self.truncate_frames,
                duration_ms,
                "sqlite WAL checkpoint after a bulk-submit file was slow; \
                 every writer, lease heartbeats included, waited behind it"
            );
        } else {
            tracing::info!(
                wal_frames = self.wal_frames,
                wal_bytes = self.wal_bytes(),
                passive_checkpointed = self.passive_checkpointed,
                truncate_busy = self.truncate_busy,
                truncate_frames = self.truncate_frames,
                duration_ms,
                "sqlite WAL checkpoint after a bulk-submit file"
            );
        }
    }
}

/// Runs `PRAGMA wal_checkpoint(<mode>)` and returns `(busy, log, checkpointed)`.
fn wal_checkpoint(conn: &rusqlite::Connection, mode: &str) -> rusqlite::Result<(bool, i64, i64)> {
    conn.query_row(&format!("PRAGMA wal_checkpoint({mode})"), [], |row| {
        Ok((row.get::<_, i64>(0)? != 0, row.get(1)?, row.get(2)?))
    })
}

/// Folds the WAL back into the database without starving other writers
/// (#1127).
///
/// A bare `TRUNCATE` copies every frame while holding the write lock, and at
/// corpus scale the WAL is gigabytes by the time a file ends, so every writer
/// queued for minutes and the lease expired behind it. `PASSIVE` first copies
/// what it can without blocking anyone; `TRUNCATE` then has little left to copy
/// and waits at most [`CHECKPOINT_TRUNCATE_BUSY_TIMEOUT`] for readers and
/// writers before leaving the WAL for the next file boundary.
pub(super) fn checkpoint_wal(conn: &rusqlite::Connection) -> rusqlite::Result<CheckpointReport> {
    checkpoint_wal_waiting(conn, CHECKPOINT_TRUNCATE_BUSY_TIMEOUT)
}

/// [`checkpoint_wal`] with the `TRUNCATE` step waiting up to `truncate_wait`
/// for readers and writers. WAL maintenance waits longer once the WAL is far
/// past its threshold (#2025).
pub(super) fn checkpoint_wal_waiting(
    conn: &rusqlite::Connection,
    truncate_wait: StdDuration,
) -> rusqlite::Result<CheckpointReport> {
    let started = std::time::Instant::now();
    let page_size: i64 = conn.query_row("PRAGMA page_size", [], |row| row.get(0))?;
    let (_, wal_frames, passive_checkpointed) = wal_checkpoint(conn, "PASSIVE")?;
    let (truncate_busy, truncate_frames, _) = {
        let _short = BusyTimeoutGuard::shorten(conn, truncate_wait)?;
        wal_checkpoint(conn, "TRUNCATE")?
    };
    Ok(CheckpointReport {
        wal_frames,
        passive_checkpointed,
        truncate_busy,
        truncate_frames,
        page_size,
        duration: started.elapsed(),
    })
}

/// What a committed batch adds to its manifest's counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct EntryTally {
    total: i64,
    processed: i64,
    failed: i64,
    skipped: i64,
    /// The highest line charged so far, this batch included.
    last_line: i64,
}

impl EntryTally {
    /// Tallies the entries of `results` whose line lies beyond `counted`, the
    /// highest line an earlier walk of the same file already charged (#1127).
    /// `None` charges every entry.
    ///
    /// A line is charged once, with the outcome of the first walk that reached
    /// it, so a re-walked file adds nothing until it gets further than before:
    /// the counters count the manifest once, keep `total = processed + failed +
    /// skipped` for what the batches charged, and never move backwards (#969).
    fn beyond(results: &[BulkEntryResult], counted: Option<u64>) -> Self {
        let floor = counted.unwrap_or(0);
        let mut tally = Self {
            last_line: floor as i64,
            ..Self::default()
        };
        for result in results
            .iter()
            .filter(|r| counted.is_none_or(|c| r.line_number > c))
        {
            tally.total += 1;
            match result.outcome {
                BulkEntryOutcome::Skipped => tally.skipped += 1,
                _ if result.is_success() => tally.processed += 1,
                _ if result.is_error() => tally.failed += 1,
                _ => {}
            }
            tally.last_line = tally.last_line.max(result.line_number as i64);
        }
        tally
    }
}

/// Charges a committed batch against its input file's progress row, on the
/// batch transaction's connection, and returns what the manifest counters add
/// for it (see [`EntryTally::beyond`]). The batch transaction is
/// `BEGIN IMMEDIATE`, so this read and write cannot interleave with another
/// writer's.
fn advance_file_progress(
    conn: &rusqlite::Connection,
    tenant_id: &str,
    submission_id: &SubmissionId,
    manifest_id: &str,
    file_url: &str,
    results: &[BulkEntryResult],
) -> StorageResult<EntryTally> {
    let counted: Option<i64> = conn
        .prepare_cached(
            "SELECT max_line FROM bulk_manifest_file_progress
             WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3
               AND manifest_id = ?4 AND file_url = ?5",
        )
        .map_err(|e| internal_error(format!("prepare file progress read: {e}")))?
        .query_row(
            params![
                tenant_id,
                &submission_id.submitter,
                &submission_id.submission_id,
                manifest_id,
                file_url
            ],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| internal_error(format!("Failed to read file progress: {e}")))?;
    let add = EntryTally::beyond(results, Some(counted.unwrap_or(0).max(0) as u64));
    conn.prepare_cached(
        "INSERT INTO bulk_manifest_file_progress
            (tenant_id, submitter, submission_id, manifest_id, file_url, max_line,
             total_entries, processed_entries, failed_entries, skipped_entries, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT (tenant_id, submitter, submission_id, manifest_id, file_url) DO UPDATE SET
            max_line = MAX(max_line, excluded.max_line),
            total_entries = total_entries + excluded.total_entries,
            processed_entries = processed_entries + excluded.processed_entries,
            failed_entries = failed_entries + excluded.failed_entries,
            skipped_entries = skipped_entries + excluded.skipped_entries,
            updated_at = excluded.updated_at",
    )
    .map_err(|e| internal_error(format!("prepare file progress write: {e}")))?
    .execute(params![
        tenant_id,
        &submission_id.submitter,
        &submission_id.submission_id,
        manifest_id,
        file_url,
        add.last_line,
        add.total,
        add.processed,
        add.failed,
        add.skipped,
        Utc::now().to_rfc3339()
    ])
    .map_err(|e| internal_error(format!("Failed to write file progress: {e}")))?;
    Ok(add)
}

/// Whether `stored` and `candidate` are the same resource content once the
/// server-owned `meta.versionId` and `meta.lastUpdated` are ignored (#1127).
/// An otherwise empty `meta` counts as absent. Compares in place, without
/// cloning either document.
fn same_content_ignoring_server_meta(stored: &Value, candidate: &Value) -> bool {
    let (Value::Object(stored), Value::Object(candidate)) = (stored, candidate) else {
        return stored == candidate;
    };
    fn client_meta(meta: Option<&Value>) -> Option<Vec<(&String, &Value)>> {
        match meta {
            None => None,
            Some(Value::Object(meta)) => {
                let rest: Vec<_> = meta
                    .iter()
                    .filter(|(key, _)| key.as_str() != "versionId" && key.as_str() != "lastUpdated")
                    .collect();
                (!rest.is_empty()).then_some(rest)
            }
            Some(other) => Some(vec![(&EMPTY_KEY, other)]),
        }
    }
    static EMPTY_KEY: String = String::new();
    let members = |object: &'_ serde_json::Map<String, Value>| {
        object
            .iter()
            .filter(|(key, _)| key.as_str() != "meta")
            .count()
    };
    if members(stored) != members(candidate) {
        return false;
    }
    let (stored_meta, candidate_meta) = (
        client_meta(stored.get("meta")),
        client_meta(candidate.get("meta")),
    );
    let meta_equal = match (stored_meta, candidate_meta) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, value)| b.iter().any(|(k, v)| k == key && v == value))
        }
        _ => false,
    };
    meta_equal
        && stored
            .iter()
            .filter(|(key, _)| key.as_str() != "meta")
            .all(|(key, value)| candidate.get(key) == Some(value))
}

#[async_trait]
impl BulkSubmitProvider for SqliteBackend {
    async fn create_submission(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
        metadata: Option<Value>,
    ) -> StorageResult<SubmissionSummary> {
        let conn = self.get_connection()?;
        let tenant_id = tenant.tenant_id().as_str();

        // Check for duplicate
        let exists: bool = conn
            .query_row(
                "SELECT 1 FROM bulk_submissions
                 WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3",
                params![tenant_id, &id.submitter, &id.submission_id],
                |_| Ok(true),
            )
            .unwrap_or(false);

        if exists {
            return Err(StorageError::BulkSubmit(
                BulkSubmitError::DuplicateSubmission {
                    submitter: id.submitter.clone(),
                    submission_id: id.submission_id.clone(),
                },
            ));
        }

        let now = Utc::now();
        let now_str = now.to_rfc3339();
        let metadata_bytes = metadata.as_ref().and_then(|m| serde_json::to_vec(m).ok());

        conn.execute(
            "INSERT INTO bulk_submissions
             (tenant_id, submitter, submission_id, status, created_at, updated_at, metadata)
             VALUES (?1, ?2, ?3, 'in-progress', ?4, ?5, ?6)",
            params![
                tenant_id,
                &id.submitter,
                &id.submission_id,
                now_str,
                now_str,
                metadata_bytes
            ],
        )
        .map_err(|e| internal_error(format!("Failed to create submission: {}", e)))?;

        Ok(SubmissionSummary {
            id: id.clone(),
            status: SubmissionStatus::InProgress,
            created_at: now,
            updated_at: now,
            completed_at: None,
            manifest_count: 0,
            total_entries: 0,
            success_count: 0,
            error_count: 0,
            skipped_count: 0,
            metadata,
        })
    }

    async fn get_submission(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<Option<SubmissionSummary>> {
        // Served from the manifests' own counters, on a blocking thread
        // (#1127). It used to aggregate `bulk_entry_results` — one row per
        // ingested resource, tens of millions on a corpus-scale import — on
        // every call, and it is called on every status poll and every few
        // seconds by the lease keeper of each running manifest, competing with
        // the ingest writer for the same database file.
        //
        // The counters are what the batches committed plus what the worker
        // added for work no batch could receipt: `success_count` is resources
        // written or left unchanged, `error_count` also covers lines and files
        // that never reached a batch and entries flagged unindexed afterwards,
        // and a re-walked file counts once.
        let tenant_id = tenant.tenant_id().as_str().to_string();
        let id = id.clone();
        self.run_blocking(move |conn| {
            let row = conn
                .query_row(
                    "SELECT status, created_at, updated_at, completed_at, metadata
                     FROM bulk_submissions
                     WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3",
                    params![tenant_id, &id.submitter, &id.submission_id],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, Option<String>>(3)?,
                            row.get::<_, Option<Vec<u8>>>(4)?,
                        ))
                    },
                )
                .optional()
                .map_err(|e| internal_error(format!("Failed to get submission: {}", e)))?;
            let Some((status_str, created_at, updated_at, completed_at, metadata_bytes)) = row
            else {
                return Ok(None);
            };

            let status: SubmissionStatus = status_str
                .parse()
                .map_err(|_| internal_error(format!("Invalid status: {}", status_str)))?;

            let created_at = chrono::DateTime::parse_from_rfc3339(&created_at)
                .map_err(|e| internal_error(format!("Invalid created_at: {}", e)))?
                .with_timezone(&Utc);

            let updated_at = chrono::DateTime::parse_from_rfc3339(&updated_at)
                .map_err(|e| internal_error(format!("Invalid updated_at: {}", e)))?
                .with_timezone(&Utc);

            let completed_at = completed_at.and_then(|s| {
                chrono::DateTime::parse_from_rfc3339(&s)
                    .ok()
                    .map(|dt| dt.with_timezone(&Utc))
            });

            let metadata = metadata_bytes.and_then(|b| serde_json::from_slice(&b).ok());

            let (manifest_count, total, success, errors, skipped): (i64, i64, i64, i64, i64) = conn
                .query_row(
                    "SELECT COUNT(*),
                            COALESCE(SUM(total_entries), 0),
                            COALESCE(SUM(processed_entries), 0),
                            COALESCE(SUM(failed_entries), 0),
                            COALESCE(SUM(skipped_entries), 0)
                     FROM bulk_manifests
                     WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3",
                    params![tenant_id, &id.submitter, &id.submission_id],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    },
                )
                .map_err(|e| internal_error(format!("Failed to count submission entries: {e}")))?;
            let count = |value: i64| u64::try_from(value).unwrap_or(0);

            Ok(Some(SubmissionSummary {
                id,
                status,
                created_at,
                updated_at,
                completed_at,
                manifest_count: u32::try_from(manifest_count).unwrap_or(u32::MAX),
                total_entries: count(total),
                success_count: count(success),
                error_count: count(errors),
                skipped_count: count(skipped),
                metadata,
            }))
        })
        .await
    }

    /// Reads only the `status` column. The trait default builds the whole
    /// summary, whose `COUNT`/`SUM` over `bulk_entry_results` grows with the
    /// submission and contends with the ingest writer — for a status poll, a
    /// status-only kick-off, or the lease keeper's abort watch, all of which
    /// need one column (#998).
    async fn get_submission_status(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<Option<SubmissionStatus>> {
        let conn = self.get_connection()?;
        let tenant_id = tenant.tenant_id().as_str();
        match conn.query_row(
            "SELECT status FROM bulk_submissions
             WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3",
            params![tenant_id, &id.submitter, &id.submission_id],
            |row| row.get::<_, String>(0),
        ) {
            Ok(status) => status
                .parse()
                .map(Some)
                .map_err(|_| internal_error(format!("Invalid status: {}", status))),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(internal_error(format!(
                "Failed to get submission status: {}",
                e
            ))),
        }
    }

    async fn list_submissions(
        &self,
        tenant: &TenantContext,
        submitter: Option<&str>,
        status: Option<SubmissionStatus>,
        limit: u32,
        offset: u32,
    ) -> StorageResult<Vec<SubmissionSummary>> {
        // Collect IDs first, then drop the connection before calling async methods
        let ids: Vec<(String, String)> = {
            let conn = self.get_connection()?;
            let tenant_id = tenant.tenant_id().as_str();

            let (query, params): (String, Vec<String>) = {
                let mut query =
                    "SELECT submitter, submission_id FROM bulk_submissions WHERE tenant_id = ?1"
                        .to_string();
                let mut params = vec![tenant_id.to_string()];

                if let Some(submitter) = submitter {
                    query.push_str(" AND submitter = ?2");
                    params.push(submitter.to_string());
                }

                if let Some(status) = status {
                    let param_num = params.len() + 1;
                    query.push_str(&format!(" AND status = ?{}", param_num));
                    params.push(status.to_string());
                }

                query.push_str(" ORDER BY created_at DESC");
                query.push_str(&format!(" LIMIT {} OFFSET {}", limit, offset));

                (query, params)
            };

            let mut stmt = conn
                .prepare(&query)
                .map_err(|e| internal_error(format!("Failed to prepare list query: {}", e)))?;

            let params_refs: Vec<&dyn rusqlite::ToSql> =
                params.iter().map(|s| s as &dyn rusqlite::ToSql).collect();

            stmt.query_map(params_refs.as_slice(), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| internal_error(format!("Failed to query submissions: {}", e)))?
            .filter_map(|r| r.ok())
            .collect()
        };

        let mut results = Vec::new();
        for (submitter, submission_id) in ids {
            let sub_id = SubmissionId::new(submitter, submission_id);
            if let Some(summary) = self.get_submission(tenant, &sub_id).await? {
                results.push(summary);
            }
        }

        Ok(results)
    }

    async fn complete_submission(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<()> {
        let conn = self.get_connection()?;
        let tenant_id = tenant.tenant_id().as_str();

        // Check current status
        let current_status: String = conn
            .query_row(
                "SELECT status FROM bulk_submissions
                 WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3",
                params![tenant_id, &id.submitter, &id.submission_id],
                |row| row.get(0),
            )
            .map_err(|e| {
                if matches!(e, rusqlite::Error::QueryReturnedNoRows) {
                    StorageError::BulkSubmit(BulkSubmitError::SubmissionNotFound {
                        submitter: id.submitter.clone(),
                        submission_id: id.submission_id.clone(),
                    })
                } else {
                    internal_error(format!("Failed to get submission status: {}", e))
                }
            })?;

        if current_status != "in-progress" {
            return Err(StorageError::BulkSubmit(BulkSubmitError::AlreadyComplete {
                submission_id: id.submission_id.clone(),
            }));
        }

        let now = Utc::now().to_rfc3339();
        conn.execute(
            "UPDATE bulk_submissions SET status = 'complete', completed_at = ?1, updated_at = ?2
             WHERE tenant_id = ?3 AND submitter = ?4 AND submission_id = ?5",
            params![now, now, tenant_id, &id.submitter, &id.submission_id],
        )
        .map_err(|e| internal_error(format!("Failed to complete submission: {}", e)))?;
        Ok(())
    }

    async fn abort_submission(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
        _reason: &str,
    ) -> StorageResult<u64> {
        let conn = self.get_connection()?;
        let tenant_id = tenant.tenant_id().as_str();

        // Check current status
        let current_status: String = conn
            .query_row(
                "SELECT status FROM bulk_submissions
                 WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3",
                params![tenant_id, &id.submitter, &id.submission_id],
                |row| row.get(0),
            )
            .map_err(|e| {
                if matches!(e, rusqlite::Error::QueryReturnedNoRows) {
                    StorageError::BulkSubmit(BulkSubmitError::SubmissionNotFound {
                        submitter: id.submitter.clone(),
                        submission_id: id.submission_id.clone(),
                    })
                } else {
                    internal_error(format!("Failed to get submission status: {}", e))
                }
            })?;

        if current_status != "in-progress" {
            return Err(StorageError::BulkSubmit(BulkSubmitError::AlreadyComplete {
                submission_id: id.submission_id.clone(),
            }));
        }

        // Count pending manifests
        let pending_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM bulk_manifests
                 WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3
                 AND status IN ('pending', 'processing')",
                params![tenant_id, &id.submitter, &id.submission_id],
                |row| row.get(0),
            )
            .unwrap_or(0);

        let now = Utc::now().to_rfc3339();

        // Update submission status
        conn.execute(
            "UPDATE bulk_submissions SET status = 'aborted', completed_at = ?1, updated_at = ?2
             WHERE tenant_id = ?3 AND submitter = ?4 AND submission_id = ?5",
            params![now, now, tenant_id, &id.submitter, &id.submission_id],
        )
        .map_err(|e| internal_error(format!("Failed to abort submission: {}", e)))?;

        // Update pending manifests to failed
        conn.execute(
            "UPDATE bulk_manifests SET status = 'failed',
                 file_request_headers = NULL, file_encryption_key = NULL
             WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3
             AND status IN ('pending', 'processing')",
            params![tenant_id, &id.submitter, &id.submission_id],
        )
        .map_err(|e| internal_error(format!("Failed to update manifests: {}", e)))?;

        Ok(pending_count as u64)
    }

    async fn add_manifest(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_url: Option<&str>,
        replaces_manifest_url: Option<&str>,
    ) -> StorageResult<SubmissionManifest> {
        let conn = self.get_connection()?;
        let tenant_id = tenant.tenant_id().as_str();

        // Check submission exists and is in progress
        let status: String = conn
            .query_row(
                "SELECT status FROM bulk_submissions
                 WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3",
                params![
                    tenant_id,
                    &submission_id.submitter,
                    &submission_id.submission_id
                ],
                |row| row.get(0),
            )
            .map_err(|e| {
                if matches!(e, rusqlite::Error::QueryReturnedNoRows) {
                    StorageError::BulkSubmit(BulkSubmitError::SubmissionNotFound {
                        submitter: submission_id.submitter.clone(),
                        submission_id: submission_id.submission_id.clone(),
                    })
                } else {
                    internal_error(format!("Failed to get submission: {}", e))
                }
            })?;

        if status != "in-progress" {
            return Err(StorageError::BulkSubmit(BulkSubmitError::InvalidState {
                submission_id: submission_id.submission_id.clone(),
                expected: "in-progress".to_string(),
                actual: status,
            }));
        }

        let manifest_id = Uuid::new_v4().to_string();
        let now = Utc::now();
        let now_str = now.to_rfc3339();

        conn.execute(
            "INSERT INTO bulk_manifests
             (tenant_id, submitter, submission_id, manifest_id, manifest_url, replaces_manifest_url, status, added_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7)",
            params![
                tenant_id,
                &submission_id.submitter,
                &submission_id.submission_id,
                manifest_id,
                manifest_url,
                replaces_manifest_url,
                now_str
            ],
        )
        .map_err(|e| internal_error(format!("Failed to add manifest: {}", e)))?;

        // Update submission updated_at
        conn.execute(
            "UPDATE bulk_submissions SET updated_at = ?1
             WHERE tenant_id = ?2 AND submitter = ?3 AND submission_id = ?4",
            params![
                now_str,
                tenant_id,
                &submission_id.submitter,
                &submission_id.submission_id
            ],
        )
        .map_err(|e| internal_error(format!("Failed to update submission: {}", e)))?;

        Ok(SubmissionManifest {
            manifest_id,
            manifest_url: manifest_url.map(String::from),
            replaces_manifest_url: replaces_manifest_url.map(String::from),
            status: ManifestStatus::Pending,
            added_at: now,
            total_entries: 0,
            processed_entries: 0,
            failed_entries: 0,
            lease_expiry: None,
            bytes_processed: 0,
            bytes_total: 0,
            phase: None,
            files_done: 0,
            files_total: 0,
        })
    }

    async fn get_manifest(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_id: &str,
    ) -> StorageResult<Option<SubmissionManifest>> {
        let conn = self.get_connection()?;
        let tenant_id = tenant.tenant_id().as_str();

        let result = conn.query_row(
            "SELECT manifest_url, replaces_manifest_url, status, added_at, total_entries, processed_entries, failed_entries, lease_expiry, bytes_processed, bytes_total, phase, files_done, files_total
             FROM bulk_manifests
             WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3 AND manifest_id = ?4",
            params![tenant_id, &submission_id.submitter, &submission_id.submission_id, manifest_id],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, i64>(8)?,
                    row.get::<_, i64>(9)?,
                    row.get::<_, Option<String>>(10)?,
                    row.get::<_, i64>(11)?,
                    row.get::<_, i64>(12)?,
                ))
            },
        );

        match result {
            Ok((
                manifest_url,
                replaces_manifest_url,
                status_str,
                added_at,
                total,
                processed,
                failed,
                lease_expiry,
                bytes_processed,
                bytes_total,
                phase,
                files_done,
                files_total,
            )) => {
                let status: ManifestStatus = status_str.parse().map_err(|_| {
                    internal_error(format!("Invalid manifest status: {}", status_str))
                })?;

                let added_at = chrono::DateTime::parse_from_rfc3339(&added_at)
                    .map_err(|e| internal_error(format!("Invalid added_at: {}", e)))?
                    .with_timezone(&Utc);

                Ok(Some(SubmissionManifest {
                    manifest_id: manifest_id.to_string(),
                    manifest_url,
                    replaces_manifest_url,
                    status,
                    added_at,
                    total_entries: total as u64,
                    processed_entries: processed as u64,
                    failed_entries: failed as u64,
                    bytes_processed: bytes_processed.max(0) as u64,
                    bytes_total: bytes_total.max(0) as u64,
                    lease_expiry: lease_expiry.and_then(|s| {
                        chrono::DateTime::parse_from_rfc3339(&s)
                            .ok()
                            .map(|d| d.with_timezone(&Utc))
                    }),
                    // Cosmetic hint only: an unrecognized value (a newer worker,
                    // or a hand-edited row) degrades to "no phase", never an error.
                    phase: phase.and_then(|s| s.parse::<ManifestPhase>().ok()),
                    files_done: files_done.max(0) as u64,
                    files_total: files_total.max(0) as u64,
                }))
            }
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(internal_error(format!("Failed to get manifest: {}", e))),
        }
    }

    async fn list_manifests(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
    ) -> StorageResult<Vec<SubmissionManifest>> {
        // Collect IDs first, then drop the connection before calling async methods
        let manifest_ids: Vec<String> = {
            let conn = self.get_connection()?;
            let tenant_id = tenant.tenant_id().as_str();

            let mut stmt = conn
                .prepare(
                    "SELECT manifest_id FROM bulk_manifests
                     WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3
                     ORDER BY added_at",
                )
                .map_err(|e| internal_error(format!("Failed to prepare list query: {}", e)))?;

            stmt.query_map(
                params![
                    tenant_id,
                    &submission_id.submitter,
                    &submission_id.submission_id
                ],
                |row| row.get(0),
            )
            .map_err(|e| internal_error(format!("Failed to query manifests: {}", e)))?
            .filter_map(|r| r.ok())
            .collect()
        };

        let mut results = Vec::new();
        for manifest_id in manifest_ids {
            if let Some(manifest) = self
                .get_manifest(tenant, submission_id, &manifest_id)
                .await?
            {
                results.push(manifest);
            }
        }

        Ok(results)
    }

    async fn process_entries(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_id: &str,
        entries: Vec<NdjsonEntry>,
        options: &BulkProcessingOptions,
    ) -> StorageResult<Vec<BulkEntryResult>> {
        let tenant_id = tenant.tenant_id().as_str();
        let batch_prologue = crate::perf::span(crate::perf::Phase::BatchOverhead);

        // Verify manifest exists
        if self
            .get_manifest(tenant, submission_id, manifest_id)
            .await?
            .is_none()
        {
            return Err(StorageError::BulkSubmit(
                BulkSubmitError::ManifestNotFound {
                    submission_id: submission_id.submission_id.clone(),
                    manifest_id: manifest_id.to_string(),
                },
            ));
        }

        let mut results = Vec::new();
        let mut error_count = 0u32;
        let mut aborted_on_max_errors = false;
        let file_url = options.file_url.as_deref().unwrap_or("");

        // One IMMEDIATE transaction per batch (#813): entry rows, history,
        // search-index writes, rollback records, and per-line receipts all
        // land on a single fsync instead of four-plus autocommits per
        // resource — and because they commit together, the rollback log can
        // never diverge from what was actually written (#815 review). The
        // connection is held across sync statement runs only — batch inputs
        // arrived as a Vec — so #646/#711's held-across-awaits deadlock
        // stays out.
        let mut txn = <Self as crate::core::TransactionProvider>::begin_transaction(
            self,
            tenant,
            crate::core::TransactionOptions {
                fhir_version: Some(FhirVersion::default_enabled()),
                defer_search_indexing: options.defer_indexing,
                ..Default::default()
            },
        )
        .await?;

        // Manifest status, on the batch transaction's own connection. It used
        // to be a standalone autocommit statement before the transaction
        // opened: a second write-lock acquisition and a second fsync per
        // batch, for a flag whose only reader is a status poller. Riding the
        // batch costs neither, and cannot report "processing" for work that
        // then rolls back.
        //
        // `status IN ('pending', 'processing')` keeps it a promotion rather
        // than a reset: the statement runs on *every* batch, so without the
        // guard the batch that lands right after `abort_submission` moved the
        // manifest to `'failed'` would quietly put it back to `'processing'`
        // and the abort would read as if it had never happened (#968).
        txn.with_connection(|conn| {
            conn.prepare_cached(
                "UPDATE bulk_manifests SET status = 'processing'
                 WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3 AND manifest_id = ?4
                   AND status IN ('pending', 'processing')",
            )
            .map_err(|e| internal_error(format!("prepare manifest status update: {e}")))?
            .execute(params![
                tenant_id,
                &submission_id.submitter,
                &submission_id.submission_id,
                manifest_id
            ])
            .map_err(|e| internal_error(format!("Failed to update manifest status: {}", e)))?;
            Ok(())
        })?;
        drop(batch_prologue);

        // Search-value extraction for the whole batch, in parallel, before
        // the entry loop: it is the largest CPU cost of an indexed ingest and
        // needs no connection. Ids are fixed first so the extraction sees the
        // resource exactly as `create` will store it; an entry that turns
        // out to be an update re-extracts inline from the merged content.
        let mut entries = entries;
        let mut prepared: Vec<Option<PreparedIndex>> = Vec::new();
        if !options.defer_indexing && !self.is_search_offloaded() {
            for entry in &mut entries {
                if let Some(obj) = entry.resource.as_object_mut() {
                    let id = match entry.resource_id.clone() {
                        Some(id) => id,
                        None => {
                            let id = crate::types::new_resource_id();
                            entry.resource_id = Some(id.clone());
                            id
                        }
                    };
                    obj.insert("id".to_string(), serde_json::Value::String(id));
                    obj.insert(
                        "resourceType".to_string(),
                        serde_json::Value::String(entry.resource_type.clone()),
                    );
                }
            }
            // Extracted from the content a create writes, without its empty
            // elements (#2554); an update re-extracts from its merged content
            // anyway. Replace mode never reads the raw submission again, so
            // it is cleaned in place, without a copy of the batch; merge keeps
            // it raw for the update arm and extracts from cleaned copies.
            let candidates: Vec<serde_json::Value> = if options.import_mode == ImportMode::Replace {
                for e in &mut entries {
                    crate::core::drop_empty_elements(&mut e.resource);
                }
                Vec::new()
            } else {
                entries
                    .iter()
                    .map(|e| options.content_to_write(None, &e.resource))
                    .collect()
            };
            let items: Vec<(&str, &str, &serde_json::Value)> = entries
                .iter()
                .enumerate()
                .map(|(i, e)| {
                    (
                        e.resource_type.as_str(),
                        e.resource_id.as_deref().unwrap_or(""),
                        candidates.get(i).unwrap_or(&e.resource),
                    )
                })
                .collect();
            prepared = self
                .prepare_index_batch(tenant_id, &items)
                .into_iter()
                .map(Some)
                .collect();
        }
        let mut prepared = prepared.into_iter();
        // The committed resources, for observers that index them (#1127);
        // collected only when one asked, so counting-only runs hold nothing.
        let want_resources = options.wants_committed_resources();
        let mut committed_resources = Vec::new();

        // Which of the batch's ids already have a `resources` row, one
        // statement per resource type in the batch instead of a read probe
        // and an existence probe per entry. The transaction is IMMEDIATE and
        // the probe runs on its connection, so nothing else can add a row
        // before the entry loop writes; rows this batch adds itself are
        // tracked in `written`. An entry whose id is in neither set is a
        // fresh create and skips the per-row probes; every other entry takes
        // the unchanged read-then-update-or-create path, so soft-deleted ids
        // still surface as `AlreadyExists`, and repeats within a batch still
        // update what the batch created.
        let present = {
            let _span = crate::perf::span(crate::perf::Phase::EntryRead);
            txn.with_connection(|conn| probe_present_ids(conn, tenant_id, &entries))?
        };
        let mut written: HashMap<String, HashSet<String>> = HashMap::new();

        for entry in entries {
            let prepared = prepared.next().flatten();
            // Check if we've hit max errors
            if options.max_errors > 0 && error_count >= options.max_errors {
                if !options.continue_on_error {
                    aborted_on_max_errors = true;
                    break;
                }
                // Skip remaining entries
                let skip_result = BulkEntryResult::skipped(
                    entry.line_number,
                    &entry.resource_type,
                    "max errors exceeded",
                );
                write_entry_rows(
                    &txn,
                    submission_id,
                    manifest_id,
                    file_url,
                    &skip_result,
                    None,
                )?;
                results.push(skip_result);
                continue;
            }

            let _entry_span = crate::perf::span(crate::perf::Phase::Entry);
            let known_absent = match entry.resource_id.as_deref() {
                Some(id) => {
                    let seen = |set: &HashMap<String, HashSet<String>>| {
                        set.get(&entry.resource_type)
                            .is_some_and(|ids| ids.contains(id))
                    };
                    let absent = !seen(&present) && !seen(&written);
                    written
                        .entry(entry.resource_type.clone())
                        .or_default()
                        .insert(id.to_string());
                    absent
                }
                None => false,
            };
            // The entry is consumed by the ingest (its parsed resource moves
            // into the create instead of being cloned); the error arm below
            // only needs these two fields.
            let entry_line_number = entry.line_number;
            let entry_resource_type = entry.resource_type.clone();
            let result = self
                .ingest_entry_in_txn(
                    &mut txn,
                    manifest_id,
                    entry,
                    prepared,
                    options,
                    known_absent,
                )
                .await;

            let (entry_result, change, stored) = match result {
                Ok(outcome) => outcome,
                Err(e) => {
                    // Not counted here: the result built below is an error
                    // result, and the shared tally right after this match
                    // counts it. Counting in both places charged an ingest
                    // failure twice — invisible while the worker overwrote
                    // `failed_entries` with its own absolute total, and no
                    // longer (#969).
                    let failed = BulkEntryResult::processing_error(
                        entry_line_number,
                        &entry_resource_type,
                        serde_json::json!({
                            "resourceType": "OperationOutcome",
                            "issue": [{
                                "severity": "error",
                                "code": "exception",
                                "diagnostics": e.client_text()
                            }]
                        }),
                    );
                    (failed, None, None)
                }
            };

            if entry_result.is_error() {
                error_count += 1;
            }

            {
                let _span = crate::perf::span(crate::perf::Phase::Bookkeeping);
                write_entry_rows(
                    &txn,
                    submission_id,
                    manifest_id,
                    file_url,
                    &entry_result,
                    change.as_ref(),
                )?;
            }
            drop(_entry_span);
            results.push(entry_result);
            if want_resources && let Some(stored) = stored {
                committed_resources.push(stored);
            }
        }

        // Manifest counters and the submission's timestamp, on the batch
        // transaction. These were two autocommit statements after the commit:
        // two more write-lock acquisitions and two more fsyncs per batch, and
        // a window in which the entries were durable but the counts that
        // describe them were not. Byte progress still rides this write — the
        // reason it is here at all is that a standalone flush (the lease
        // keeper's) starves against back-to-back batch transactions on SQLite,
        // and MAX keeps a late keeper flush from regressing it.
        //
        // This batch owns the entry counters: it is the only writer that knows
        // what it committed. `processed_entries` counts resources written (or
        // left unchanged), `skipped_entries` deliberate skips, `failed_entries`
        // errors, so processed + skipped + failed is the number of entries
        // walked (#954, #969).
        //
        // A batch from a named input file first goes through that file's
        // progress row (#1127): the counters only grow by what takes the file
        // past the furthest any walk of it got. A reclaimed manifest re-walking
        // its files therefore reports each file once — the counters used to
        // add the whole file again on every pass — and still never reports
        // less than it had. Entries without a file keep plain accumulation.
        {
            let _span = crate::perf::span(crate::perf::Phase::BatchOverhead);
            let now = Utc::now().to_rfc3339();
            let (consumed, bytes_total) = options
                .byte_progress
                .as_ref()
                .map(|bp| {
                    (
                        bp.consumed.load(std::sync::atomic::Ordering::Relaxed) as i64,
                        bp.total.load(std::sync::atomic::Ordering::Relaxed) as i64,
                    )
                })
                .unwrap_or((0, 0));
            // `last_processed_line` advances by the entries this batch newly
            // charged (#969), which after #1127 is what the file's watermark
            // let through: a re-walk of lines already counted advances neither
            // the tally nor the cursor.
            txn.with_connection(|conn| {
                let add = match options.file_url.as_deref() {
                    Some(url) => advance_file_progress(
                        conn,
                        tenant_id,
                        submission_id,
                        manifest_id,
                        url,
                        &results,
                    )?,
                    None => EntryTally::beyond(&results, None),
                };
                let watermark_moved = options.file_url.is_some() && add.total > 0;
                conn.prepare_cached(
                    "UPDATE bulk_manifests SET
                        total_entries = total_entries + ?1,
                        processed_entries = processed_entries + ?2,
                        failed_entries = failed_entries + ?3,
                        last_processed_line = last_processed_line + ?1,
                        bytes_processed = MAX(bytes_processed, ?8),
                        bytes_total = MAX(bytes_total, ?9),
                        skipped_entries = skipped_entries + ?10,
                        attempts = CASE WHEN ?11 THEN 0 ELSE attempts END
                     WHERE tenant_id = ?4 AND submitter = ?5 AND submission_id = ?6 AND manifest_id = ?7",
                )
                .map_err(|e| internal_error(format!("prepare manifest counts update: {e}")))?
                .execute(params![
                    add.total,
                    add.processed,
                    add.failed,
                    tenant_id,
                    &submission_id.submitter,
                    &submission_id.submission_id,
                    manifest_id,
                    consumed,
                    bytes_total,
                    add.skipped,
                    watermark_moved
                ])
                .map_err(|e| internal_error(format!("Failed to update manifest counts: {}", e)))?;

                conn.prepare_cached(
                    "UPDATE bulk_submissions SET updated_at = ?1
                     WHERE tenant_id = ?2 AND submitter = ?3 AND submission_id = ?4",
                )
                .map_err(|e| internal_error(format!("prepare submission touch: {e}")))?
                .execute(params![
                    now,
                    tenant_id,
                    &submission_id.submitter,
                    &submission_id.submission_id
                ])
                .map_err(|e| internal_error(format!("Failed to update submission: {}", e)))?;
                Ok(())
            })?;
        }

        crate::core::Transaction::commit(Box::new(txn)).await?;
        // Durable now: report it before the max-errors return below (#1078).
        options
            .notify_batch_committed(
                tenant,
                submission_id,
                manifest_id,
                &results,
                &committed_resources,
            )
            .await;

        if aborted_on_max_errors {
            return Err(StorageError::BulkSubmit(
                BulkSubmitError::MaxErrorsExceeded {
                    submission_id: submission_id.submission_id.clone(),
                    max_errors: options.max_errors,
                },
            ));
        }

        Ok(results)
    }

    async fn get_entry_results_page(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_id: &str,
        outcome_filter: Option<BulkEntryOutcome>,
        limit: u32,
        continuation: Option<&EntryResultContinuation>,
    ) -> StorageResult<EntryResultPage> {
        if limit == 0 {
            return Err(invalid_entry_result_page(
                "Receipt page limit must be greater than zero",
            ));
        }
        let after = match continuation {
            None => None,
            Some(EntryResultContinuation::Keyset(cursor)) => Some((
                cursor.file_url.as_str(),
                i64::try_from(cursor.line_number).map_err(|_| {
                    invalid_entry_result_page("Receipt cursor line exceeds SQLite INTEGER range")
                })?,
            )),
            Some(EntryResultContinuation::Offset(_) | EntryResultContinuation::Listing(_)) => {
                return Err(invalid_entry_result_page(
                    "SQLite receipt pages require a keyset continuation",
                ));
            }
        };
        let conn = self.get_connection()?;
        let mut query = "SELECT file_url, line_number, resource_type, resource_id, created, outcome, operation_outcome
             FROM bulk_entry_results
             WHERE tenant_id = ? AND submitter = ? AND submission_id = ? AND manifest_id = ?".to_string();
        let mut params_vec: Vec<Box<dyn rusqlite::ToSql>> = vec![
            Box::new(tenant.tenant_id().as_str().to_string()),
            Box::new(submission_id.submitter.clone()),
            Box::new(submission_id.submission_id.clone()),
            Box::new(manifest_id.to_string()),
        ];
        if let Some(outcome) = outcome_filter {
            query.push_str(" AND outcome = ?");
            params_vec.push(Box::new(outcome.to_string()));
        }
        if let Some((file, line)) = after {
            query.push_str(" AND (file_url, line_number) > (?, ?)");
            params_vec.push(Box::new(file.to_string()));
            params_vec.push(Box::new(line));
        }
        query.push_str(" ORDER BY file_url, line_number LIMIT ?");
        params_vec.push(Box::new(i64::from(limit)));
        let params_slice: Vec<&dyn rusqlite::ToSql> =
            params_vec.iter().map(|p| p.as_ref()).collect();
        let mut stmt = conn.prepare(&query)?;
        let mut rows = stmt.query(params_slice.as_slice())?;
        let mut entries = Vec::new();
        while let Some(row) = rows.next()? {
            let file_url: String = row.get(0)?;
            let line: i64 = row.get(1)?;
            let line_number = u64::try_from(line)
                .map_err(|_| internal_error("Negative stored receipt line number".to_string()))?;
            let resource_type = row.get(2)?;
            let resource_id = row.get(3)?;
            let created: Option<i32> = row.get(4)?;
            let outcome_str: String = row.get(5)?;
            let operation_outcome_bytes: Option<Vec<u8>> = row.get(6)?;
            let operation_outcome = operation_outcome_bytes
                .map(|b| serde_json::from_slice(&b))
                .transpose()?;
            let outcome = outcome_str
                .parse()
                .unwrap_or(BulkEntryOutcome::ProcessingError);
            entries.push(PagedEntryResult {
                stored_identity: Some(EntryResultCursor {
                    file_url,
                    line_number,
                }),
                result: BulkEntryResult {
                    line_number,
                    resource_type,
                    resource_id,
                    created: created.is_some_and(|value| value != 0),
                    unchanged: false,
                    outcome,
                    operation_outcome,
                },
            });
        }
        let next = if entries.len() == limit as usize {
            entries
                .last()
                .and_then(|entry| entry.stored_identity.clone())
                .map(EntryResultContinuation::Keyset)
        } else {
            None
        };
        Ok(EntryResultPage { entries, next })
    }

    async fn get_entry_counts(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_id: &str,
    ) -> StorageResult<EntryCountSummary> {
        let conn = self.get_connection()?;
        let tenant_id = tenant.tenant_id().as_str();

        let (total, success, validation_error, processing_error, skipped): (i64, i64, i64, i64, i64) = conn
            .query_row(
                "SELECT
                    COUNT(*),
                    SUM(CASE WHEN outcome = 'success' THEN 1 ELSE 0 END),
                    SUM(CASE WHEN outcome = 'validation-error' THEN 1 ELSE 0 END),
                    SUM(CASE WHEN outcome = 'processing-error' THEN 1 ELSE 0 END),
                    SUM(CASE WHEN outcome = 'skipped' THEN 1 ELSE 0 END)
                 FROM bulk_entry_results
                 WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3 AND manifest_id = ?4",
                params![tenant_id, &submission_id.submitter, &submission_id.submission_id, manifest_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            )
            .unwrap_or((0, 0, 0, 0, 0));

        Ok(EntryCountSummary {
            total: total as u64,
            success: success as u64,
            validation_error: validation_error as u64,
            processing_error: processing_error as u64,
            skipped: skipped as u64,
        })
    }

    async fn mark_entries_unindexed(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_id: &str,
        entries: &[UnindexedEntry],
    ) -> StorageResult<u64> {
        if entries.is_empty() {
            return Ok(0);
        }
        let mut conn = self.get_connection()?;
        let tenant_id = tenant.tenant_id().as_str().to_string();
        let tx = conn
            .transaction()
            .map_err(|e| internal_error(format!("Failed to begin unindexed-mark txn: {}", e)))?;
        let mut affected = 0u64;
        {
            let mut stmt = tx
                .prepare(
                    "UPDATE bulk_entry_results
                     SET outcome = 'processing-error', operation_outcome = ?1
                     WHERE tenant_id = ?2 AND submitter = ?3 AND submission_id = ?4
                       AND manifest_id = ?5 AND resource_type = ?6 AND resource_id = ?7",
                )
                .map_err(|e| internal_error(format!("Failed to prepare unindexed-mark: {}", e)))?;
            for entry in entries {
                let outcome_bytes = serde_json::to_vec(&entry.operation_outcome).map_err(|e| {
                    internal_error(format!("Failed to serialize operation outcome: {}", e))
                })?;
                let n = stmt
                    .execute(params![
                        outcome_bytes,
                        tenant_id,
                        &submission_id.submitter,
                        &submission_id.submission_id,
                        manifest_id,
                        &entry.resource_type,
                        &entry.resource_id,
                    ])
                    .map_err(|e| {
                        internal_error(format!("Failed to mark entry unindexed: {}", e))
                    })?;
                affected += n as u64;
            }
        }
        tx.commit()
            .map_err(|e| internal_error(format!("Failed to commit unindexed-mark txn: {}", e)))?;
        Ok(affected)
    }
}

/// One entry's bookkeeping rows, on the batch transaction's own connection so
/// they commit (or vanish) with the resource writes they describe (#815
/// review): the rollback record when the entry mutated something, and the
/// per-line receipt keyed by the file it came from (#457 — line numbers
/// restart per file, so the file is part of the identity). OR REPLACE: the
/// worker re-fetches a whole file after a transient failure, and the retry
/// must overwrite its own earlier rows instead of colliding with them.
fn write_entry_rows(
    txn: &super::transaction::SqliteTransaction,
    submission_id: &SubmissionId,
    manifest_id: &str,
    file_url: &str,
    result: &BulkEntryResult,
    change: Option<&SubmissionChange>,
) -> StorageResult<()> {
    use crate::core::Transaction;

    let tenant_id = txn.tenant().tenant_id().as_str().to_string();
    txn.with_connection(|conn| {
        if let Some(change) = change {
            let _span = crate::perf::span(crate::perf::Phase::BookkeepingChange);
            let previous_content_bytes = change
                .previous_content
                .as_ref()
                .and_then(|c| serde_json::to_vec(c).ok());
            conn.prepare_cached(
                "INSERT INTO bulk_submission_changes
                 (tenant_id, submitter, submission_id, change_id, manifest_id, change_type, resource_type, resource_id, previous_version, new_version, previous_content, changed_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            )
            .map_err(|e| internal_error(format!("prepare change insert: {e}")))?
            .execute(params![
                tenant_id,
                &submission_id.submitter,
                &submission_id.submission_id,
                &change.change_id,
                &change.manifest_id,
                change.change_type.to_string(),
                &change.resource_type,
                &change.resource_id,
                &change.previous_version,
                &change.new_version,
                previous_content_bytes,
                change.changed_at.to_rfc3339()
            ])
            .map_err(|e| internal_error(format!("Failed to record change: {}", e)))?;
        }

        let _span = crate::perf::span(crate::perf::Phase::BookkeepingResult);
        let outcome_bytes = result
            .operation_outcome
            .as_ref()
            .and_then(|o| serde_json::to_vec(o).ok());
        let receipt = params![
            tenant_id,
            &submission_id.submitter,
            &submission_id.submission_id,
            manifest_id,
            file_url,
            result.line_number as i64,
            &result.resource_type,
            &result.resource_id,
            if result.created { Some(1) } else { Some(0) },
            result.outcome.to_string(),
            outcome_bytes
        ];
        // A plain INSERT first; the overwrite form only when the receipt
        // already exists (a re-fetched file replaying its lines). `INSERT OR
        // REPLACE` into an indexed table opens a statement journal, and the
        // statement savepoint that implies makes every FTS5 table written so
        // far in the transaction flush its pending terms to a new segment —
        // with inline indexing that was one FTS5 segment per *resource*
        // instead of per batch, 29 µs per receipt against 3.6 µs (#947). The
        // row stored is the same either way.
        let inserted = conn
            .prepare_cached(
                "INSERT INTO bulk_entry_results
             (tenant_id, submitter, submission_id, manifest_id, file_url, line_number, resource_type, resource_id, created, outcome, operation_outcome)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            )
            .map_err(|e| internal_error(format!("prepare entry-result insert: {e}")))?
            .execute(receipt);
        match inserted {
            Ok(_) => {}
            Err(e) if super::storage::is_constraint_violation(&e) => {
                conn.prepare_cached(
                    "INSERT OR REPLACE INTO bulk_entry_results
             (tenant_id, submitter, submission_id, manifest_id, file_url, line_number, resource_type, resource_id, created, outcome, operation_outcome)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                )
                .map_err(|e| internal_error(format!("prepare entry-result insert: {e}")))?
                .execute(receipt)
                .map_err(|e| internal_error(format!("Failed to store entry result: {}", e)))?;
            }
            Err(e) => {
                return Err(internal_error(format!(
                    "Failed to store entry result: {}",
                    e
                )));
            }
        }
        Ok(())
    })
}

/// The ids in `entries` that already have a `resources` row (live or
/// soft-deleted, exactly what the per-row existence probe looks at), keyed by
/// resource type: one `json_each` probe of the primary key per type present
/// in the batch. Entries without an id are not probed; the create generates
/// theirs.
fn probe_present_ids(
    conn: &rusqlite::Connection,
    tenant_id: &str,
    entries: &[NdjsonEntry],
) -> StorageResult<HashMap<String, HashSet<String>>> {
    let mut by_type: HashMap<&str, Vec<&str>> = HashMap::new();
    for entry in entries {
        if let Some(id) = entry.resource_id.as_deref() {
            by_type
                .entry(entry.resource_type.as_str())
                .or_default()
                .push(id);
        }
    }
    let mut present: HashMap<String, HashSet<String>> = HashMap::new();
    for (resource_type, ids) in by_type {
        let ids_json = serde_json::to_string(&ids)
            .map_err(|e| internal_error(format!("encode batch ids for the probe: {e}")))?;
        let mut stmt = conn
            .prepare_cached(
                "SELECT id FROM resources
                 WHERE tenant_id = ?1 AND resource_type = ?2
                   AND id IN (SELECT value FROM json_each(?3))",
            )
            .map_err(|e| internal_error(format!("prepare batch existence probe: {e}")))?;
        let found = stmt
            .query_map(params![tenant_id, resource_type, ids_json], |row| {
                row.get::<_, String>(0)
            })
            .map_err(|e| internal_error(format!("batch existence probe: {e}")))?
            .collect::<Result<HashSet<String>, _>>()
            .map_err(|e| internal_error(format!("batch existence probe: {e}")))?;
        if !found.is_empty() {
            present.insert(resource_type.to_string(), found);
        }
    }
    Ok(present)
}

impl SqliteBackend {
    /// One NDJSON entry inside the batch transaction (#813): read, then
    /// update (import-mode aware) or create. Returns the entry's receipt and
    /// the rollback record its mutation warrants; both land on the batch
    /// transaction alongside the write itself. Same outcomes as the former
    /// per-entry autocommit path, minus its per-entry fsyncs.
    ///
    /// `known_absent` says the batch probe found no `resources` row for the
    /// entry's id and nothing earlier in the batch wrote one: the entry is
    /// then a fresh create without the per-row read and existence probes
    /// (see [`super::transaction::SqliteTransaction::create_prepared`]).
    async fn ingest_entry_in_txn(
        &self,
        txn: &mut super::transaction::SqliteTransaction,
        manifest_id: &str,
        entry: NdjsonEntry,
        prepared: Option<PreparedIndex>,
        options: &BulkProcessingOptions,
        known_absent: bool,
    ) -> StorageResult<IngestedEntry> {
        use crate::core::Transaction;

        if let Some(id) = entry.resource_id.as_ref()
            && !known_absent
        {
            let existing = {
                let _span = crate::perf::span(crate::perf::Phase::EntryRead);
                txn.read(&entry.resource_type, id).await?
            };
            match existing {
                Some(current) => {
                    if !options.allow_updates {
                        return Ok((
                            BulkEntryResult::skipped(
                                entry.line_number,
                                &entry.resource_type,
                                "updates not allowed",
                            ),
                            None,
                            None,
                        ));
                    }

                    // Update the resource, honoring the submission's import mode.
                    let content =
                        options.content_to_write(Some(current.content()), &entry.resource);

                    // Opt-in (#1127): a replayed manifest used to rewrite every
                    // byte-identical resource as a new version, doubling the
                    // database and its history. Content equal to what is
                    // stored, server meta aside, is left untouched: no
                    // version, no history row, no index work, and no rollback
                    // record, since there is nothing to undo.
                    if options.skip_unchanged
                        && same_content_ignoring_server_meta(current.content(), &content)
                    {
                        return Ok((
                            BulkEntryResult::success_unchanged(
                                entry.line_number,
                                &entry.resource_type,
                                current.id(),
                            ),
                            None,
                            None,
                        ));
                    }

                    let change = SubmissionChange::update(
                        manifest_id,
                        &entry.resource_type,
                        id,
                        current.version_id(),
                        (current.version_id().parse::<i32>().unwrap_or(0) + 1).to_string(),
                        current.content().clone(),
                    );

                    let updated = txn.update(&current, content).await?;

                    Ok((
                        BulkEntryResult::success(
                            entry.line_number,
                            &entry.resource_type,
                            updated.id(),
                            false,
                        ),
                        Some(change),
                        Some(updated),
                    ))
                }
                // A soft-deleted row reads as None and then fails the create
                // with AlreadyExists — the same outcome the storage-path
                // create produced, recorded as this entry's error.
                None => {
                    let created = txn
                        .create_prepared(
                            &entry.resource_type,
                            options.content_to_write_owned(None, entry.resource),
                            prepared,
                            false,
                        )
                        .await?;
                    let change = SubmissionChange::create(
                        manifest_id,
                        &entry.resource_type,
                        created.id(),
                        created.version_id(),
                    );

                    Ok((
                        BulkEntryResult::success(
                            entry.line_number,
                            &entry.resource_type,
                            created.id(),
                            true,
                        ),
                        Some(change),
                        Some(created),
                    ))
                }
            }
        } else {
            let created = txn
                .create_prepared(
                    &entry.resource_type,
                    options.content_to_write_owned(None, entry.resource),
                    prepared,
                    known_absent,
                )
                .await?;
            let change = SubmissionChange::create(
                manifest_id,
                &entry.resource_type,
                created.id(),
                created.version_id(),
            );

            Ok((
                BulkEntryResult::success(
                    entry.line_number,
                    &entry.resource_type,
                    created.id(),
                    true,
                ),
                Some(change),
                Some(created),
            ))
        }
    }
}

#[async_trait]
impl StreamingBulkSubmitProvider for SqliteBackend {
    async fn process_ndjson_stream(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_id: &str,
        resource_type: &str,
        reader: Box<dyn AsyncBufRead + Send + Unpin>,
        options: &BulkProcessingOptions,
    ) -> StorageResult<StreamProcessingResult> {
        // The shared pipelined driver: the next batch is parsed while this
        // one writes, and — up to `max_batch_writers` — several batches of
        // the file are in flight with their charge step kept in file order.
        crate::core::bulk_submit_stream::drive_ndjson_stream(
            self.clone(),
            tenant,
            submission_id,
            manifest_id,
            resource_type,
            reader,
            options,
        )
        .await
    }
}

#[async_trait]
impl BulkSubmitRollbackProvider for SqliteBackend {
    async fn record_change(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        change: &SubmissionChange,
    ) -> StorageResult<()> {
        let conn = self.get_connection()?;
        let tenant_id = tenant.tenant_id().as_str();

        let previous_content_bytes = change
            .previous_content
            .as_ref()
            .and_then(|c| serde_json::to_vec(c).ok());

        conn.execute(
            "INSERT INTO bulk_submission_changes
             (tenant_id, submitter, submission_id, change_id, manifest_id, change_type, resource_type, resource_id, previous_version, new_version, previous_content, changed_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                tenant_id,
                &submission_id.submitter,
                &submission_id.submission_id,
                &change.change_id,
                &change.manifest_id,
                change.change_type.to_string(),
                &change.resource_type,
                &change.resource_id,
                &change.previous_version,
                &change.new_version,
                previous_content_bytes,
                change.changed_at.to_rfc3339()
            ],
        )
        .map_err(|e| internal_error(format!("Failed to record change: {}", e)))?;

        Ok(())
    }

    async fn list_changes(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        limit: u32,
        offset: u32,
    ) -> StorageResult<Vec<SubmissionChange>> {
        let conn = self.get_connection()?;
        let tenant_id = tenant.tenant_id().as_str();

        let mut stmt = conn
            .prepare(&format!(
                "SELECT change_id, manifest_id, change_type, resource_type, resource_id, previous_version, new_version, previous_content, changed_at
                 FROM bulk_submission_changes
                 WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3
                 ORDER BY changed_at DESC
                 LIMIT {} OFFSET {}",
                limit, offset
            ))
            .map_err(|e| internal_error(format!("Failed to prepare changes query: {}", e)))?;

        let changes: Vec<SubmissionChange> = stmt
            .query_map(
                params![
                    tenant_id,
                    &submission_id.submitter,
                    &submission_id.submission_id
                ],
                |row| {
                    let change_id: String = row.get(0)?;
                    let manifest_id: String = row.get(1)?;
                    let change_type_str: String = row.get(2)?;
                    let resource_type: String = row.get(3)?;
                    let resource_id: String = row.get(4)?;
                    let previous_version: Option<String> = row.get(5)?;
                    let new_version: String = row.get(6)?;
                    let previous_content_bytes: Option<Vec<u8>> = row.get(7)?;
                    let changed_at_str: String = row.get(8)?;

                    let change_type: ChangeType =
                        change_type_str.parse().unwrap_or(ChangeType::Create);
                    let previous_content =
                        previous_content_bytes.and_then(|b| serde_json::from_slice(&b).ok());
                    let changed_at = chrono::DateTime::parse_from_rfc3339(&changed_at_str)
                        .map(|dt| dt.with_timezone(&Utc))
                        .unwrap_or_else(|_| Utc::now());

                    Ok(SubmissionChange {
                        change_id,
                        manifest_id,
                        change_type,
                        resource_type,
                        resource_id,
                        previous_version,
                        new_version,
                        previous_content,
                        changed_at,
                    })
                },
            )
            .map_err(|e| internal_error(format!("Failed to query changes: {}", e)))?
            .filter_map(|r| r.ok())
            .collect();

        Ok(changes)
    }

    async fn rollback_change(
        &self,
        tenant: &TenantContext,
        _submission_id: &SubmissionId,
        change: &SubmissionChange,
    ) -> StorageResult<bool> {
        match change.change_type {
            ChangeType::Create => {
                // Delete the created resource
                match self
                    .delete(tenant, &change.resource_type, &change.resource_id)
                    .await
                {
                    Ok(()) => Ok(true),
                    Err(StorageError::Resource(crate::error::ResourceError::NotFound {
                        ..
                    })) => {
                        // Already deleted
                        Ok(true)
                    }
                    Err(e) => Err(e),
                }
            }
            ChangeType::Update => {
                // Restore the previous content
                if let Some(ref previous_content) = change.previous_content {
                    // Read current to get version for update
                    let current = self
                        .read(tenant, &change.resource_type, &change.resource_id)
                        .await?;
                    if let Some(current) = current {
                        self.update_verbatim(tenant, &current, previous_content.clone())
                            .await?;
                        Ok(true)
                    } else {
                        // Resource no longer exists
                        Ok(false)
                    }
                } else {
                    // No previous content to restore
                    Ok(false)
                }
            }
        }
    }
}

impl SqliteBackend {
    /// The claim of [`SubmitClaimStrategy::claim_next_manifest`] on one
    /// connection.
    fn claim_next_manifest_on(
        conn: &rusqlite::Connection,
        worker_id: &WorkerId,
        lease_duration: StdDuration,
    ) -> StorageResult<Option<ManifestLease>> {
        let now = Utc::now();
        let now_str = now.to_rfc3339();
        let lease_expiry = now
            + chrono::Duration::from_std(lease_duration)
                .unwrap_or_else(|_| chrono::Duration::seconds(60));
        let lease_expiry_str = lease_expiry.to_rfc3339();

        // Find one eligible manifest with a fetchable URL: pending, or processing
        // with an expired lease. Only manifests of non-terminal submissions count.
        type Candidate = (
            String,
            String,
            String,
            String,
            i64,
            String,
            Option<String>,
            Option<String>,
            i64,
        );
        let row: Option<Candidate> = conn
            .query_row(
                "SELECT m.tenant_id, m.submitter, m.submission_id, m.manifest_id, m.fencing_token,
                        m.status, m.worker_id, m.lease_expiry, m.attempts
                 FROM bulk_manifests m
                 JOIN bulk_submissions s
                   ON s.tenant_id = m.tenant_id AND s.submitter = m.submitter
                      AND s.submission_id = m.submission_id
                 -- `complete` is admitted alongside `in-progress`: it means the
                 -- submitter will send no further manifests, not that already
                 -- registered ones should be dropped. `aborted` stays excluded.
                 WHERE m.manifest_url IS NOT NULL
                   AND s.status IN ('in-progress', 'complete')
                 -- A `processing` manifest is reclaimable only once its lease
                 -- lapses. One with no lease at all is being ingested right now
                 -- by a synchronous `process_entries` caller, which promotes
                 -- `pending` without taking a lease; every worker path writes
                 -- the lease together with `processing` (#1530).
                   AND (m.status = 'pending'
                        OR (m.status = 'processing' AND m.lease_expiry < ?1))
                 -- A tenant that already holds a live lease waits behind the
                 -- tenants that hold none: one tenant's slow origins cannot take
                 -- every worker while another tenant's manifests queue.
                 ORDER BY EXISTS (SELECT 1 FROM bulk_manifests p
                                  WHERE p.tenant_id = m.tenant_id
                                    AND p.status = 'processing'
                                    AND p.lease_expiry >= ?1),
                          m.added_at
                 LIMIT 1",
                params![now_str],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, i64>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, Option<String>>(6)?,
                        row.get::<_, Option<String>>(7)?,
                        row.get::<_, i64>(8)?,
                    ))
                },
            )
            .ok();

        let Some((
            tenant_id,
            submitter,
            submission_id,
            manifest_id,
            fencing_token,
            previous_status,
            previous_worker,
            previous_expiry,
            attempts,
        )) = row
        else {
            return Ok(None);
        };
        let new_token = fencing_token + 1;
        let attempt = attempts.max(0) + 1;

        conn.execute(
            "UPDATE bulk_manifests
             SET status = 'processing', worker_id = ?1, lease_expiry = ?2, fencing_token = ?3,
                 attempts = ?8
             WHERE tenant_id = ?4 AND submitter = ?5 AND submission_id = ?6 AND manifest_id = ?7",
            params![
                worker_id.as_str(),
                lease_expiry_str,
                new_token,
                tenant_id,
                submitter,
                submission_id,
                manifest_id,
                attempt
            ],
        )
        .map_err(|e| internal_error(format!("Failed to claim manifest: {}", e)))?;

        // A manifest taken from under a worker whose lease lapsed means that
        // run's work is walked again (#1127): never silent.
        if previous_status == "processing" {
            tracing::warn!(
                submission = %submission_id,
                manifest = %manifest_id,
                previous_worker = previous_worker.as_deref().unwrap_or("<none>"),
                previous_lease_expiry = previous_expiry.as_deref().unwrap_or("<none>"),
                worker = %worker_id.as_str(),
                fencing_token = new_token,
                "bulk-submit manifest reclaimed from a worker whose lease expired; its files are walked again"
            );
        }

        Ok(Some(ManifestLease {
            tenant: TenantContext::new(TenantId::new(tenant_id), TenantPermissions::full_access()),
            submission_id: SubmissionId::new(submitter, submission_id),
            manifest_id,
            worker_id: worker_id.clone(),
            lease_expiry,
            lease_duration,
            fencing_token: new_token as u64,
            attempt: u32::try_from(attempt).unwrap_or(u32::MAX),
        }))
    }
}

#[async_trait]
impl SubmitClaimStrategy for SqliteBackend {
    async fn claim_next_manifest(
        &self,
        worker_id: &WorkerId,
        lease_duration: StdDuration,
    ) -> StorageResult<Option<ManifestLease>> {
        let _guard = SUBMIT_CLAIM_LOCK.lock().await;
        let worker_id = worker_id.clone();
        // The worker loop polls again, so a busy pool is an empty poll (#3775).
        let claimed = self
            .run_background(OnDrop::Finish, move |conn: &rusqlite::Connection| {
                SqliteBackend::claim_next_manifest_on(conn, &worker_id, lease_duration)
            })
            .await?;
        Ok(claimed.flatten())
    }

    async fn heartbeat(&self, lease: &ManifestLease) -> Result<DateTime<Utc>, LeaseError> {
        let new_expiry = lease.renewed_expiry();
        // The heartbeat competes with the ingest batches for the write lock, so
        // it is exactly the write that must not give up on the first
        // SQLITE_BUSY: dropping it is what lets the lease lapse under a healthy
        // database (#942). Absolute expiry guarded by worker_id +
        // fencing_token, so a retry is idempotent and a stale lease still
        // loses. Each attempt waits on a blocking thread, so the keeper's
        // timeout can still fire while the write lock is held elsewhere
        // (#1127).
        let expiry = new_expiry.to_rfc3339();
        let affected =
            retry_bookkeeping_on_busy_async(self, "heartbeat", lease_retry_budget(lease), || {
                let lease = lease.clone();
                let expiry = expiry.clone();
                move |conn: &rusqlite::Connection| {
                    let _short = BusyTimeoutGuard::shorten(conn, HEARTBEAT_ATTEMPT_BUSY_TIMEOUT)
                        .map_err(|e| {
                            StorageError::Backend(classify_sqlite_error("heartbeat failed", e))
                        })?;
                    conn.execute(
                        "UPDATE bulk_manifests SET lease_expiry = ?1
                         WHERE tenant_id = ?2 AND submitter = ?3 AND submission_id = ?4
                           AND manifest_id = ?5 AND status = 'processing'
                           AND worker_id = ?6 AND fencing_token = ?7",
                        params![
                            expiry,
                            lease.tenant.tenant_id().as_str(),
                            lease.submission_id.submitter,
                            lease.submission_id.submission_id,
                            lease.manifest_id,
                            lease.worker_id.as_str(),
                            lease.fencing_token as i64
                        ],
                    )
                    .map_err(|e| {
                        StorageError::Backend(classify_sqlite_error("heartbeat failed", e))
                    })
                }
            })
            .await
            .map_err(LeaseError::Storage)?;
        if affected == 0 {
            Err(lease_lost(lease))
        } else {
            Ok(new_expiry)
        }
    }

    async fn release(&self, lease: ManifestLease) -> StorageResult<bool> {
        let conn = self.get_connection()?;
        let released = conn
            .execute(
                "UPDATE bulk_manifests
                 SET status = 'pending', worker_id = NULL, lease_expiry = NULL,
                     attempts = MAX(attempts - 1, 0)
                 WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3
                   AND manifest_id = ?4 AND worker_id = ?5 AND fencing_token = ?6
                   AND status = 'processing'",
                params![
                    lease.tenant.tenant_id().as_str(),
                    lease.submission_id.submitter,
                    lease.submission_id.submission_id,
                    lease.manifest_id,
                    lease.worker_id.as_str(),
                    lease.fencing_token as i64
                ],
            )
            .map_err(|e| internal_error(format!("Failed to release manifest lease: {}", e)))?;
        Ok(released == 1)
    }
}

#[async_trait]
impl SubmitWorkerStorage for SqliteBackend {
    /// #1125: the marker that says this manifest still owes a search-index
    /// rebuild. It lives on the manifest row, so it survives a restart that
    /// loses the in-process job map. The types are not stored: the listing
    /// derives them from `bulk_entry_results`.
    ///
    /// A checkpoint that names the manifest goes in the same transaction: the
    /// manifest may have rewritten resources behind its cursor (#4342).
    async fn mark_manifest_index_pending(
        &self,
        lease: &ManifestLease,
        _resource_types: &[String],
    ) -> StorageResult<()> {
        let tenant_id = lease.tenant.tenant_id().as_str().to_string();
        let submission = lease.submission_id.clone();
        let manifest_id = lease.manifest_id.clone();
        retry_bookkeeping_on_busy_async(self, "mark index pending", MARKER_RETRY_BUDGET, || {
            let tenant_id = tenant_id.clone();
            let submission = submission.clone();
            let manifest_id = manifest_id.clone();
            move |conn: &rusqlite::Connection| {
                let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
                    .or_query_error("mark index pending begin")?;
                mark_index_pending_in_tx(&tx, &tenant_id, &submission, &manifest_id)?;
                tx.commit().or_query_error("mark index pending commit")
            }
        })
        .await
    }

    fn records_index_pending(&self) -> bool {
        true
    }

    /// Durable once it returns, unlike other writes here (see
    /// [`SynchronousGuard`]): a power failure that took the clear back would
    /// make the next start run a finished rebuild again (#4342).
    async fn clear_manifest_index_pending(
        &self,
        tenant: &TenantContext,
        manifest_id: &str,
    ) -> StorageResult<()> {
        let tenant_id = tenant.tenant_id().as_str().to_string();
        let manifest_id = manifest_id.to_string();
        retry_bookkeeping_on_busy_async(self, "clear index pending", MARKER_RETRY_BUDGET, || {
            let tenant_id = tenant_id.clone();
            let manifest_id = manifest_id.clone();
            move |conn: &rusqlite::Connection| {
                let _full = SynchronousGuard::full(conn)
                    .or_query_error("clear index pending synchronous")?;
                conn.execute(
                    "UPDATE bulk_manifests SET index_pending = 0
                     WHERE tenant_id = ?1 AND manifest_id = ?2",
                    params![tenant_id, manifest_id],
                )
                .or_query_error("clear index pending")?;
                Ok(())
            }
        })
        .await
    }

    async fn load_reindex_checkpoint(
        &self,
        tenant: &TenantContext,
    ) -> StorageResult<Option<ReindexCheckpoint>> {
        let tenant_id = tenant.tenant_id().as_str().to_string();
        retry_bookkeeping_read_on_busy_async(
            self,
            "load reindex checkpoint",
            MARKER_RETRY_BUDGET,
            || {
                let tenant_id = tenant_id.clone();
                move |conn: &rusqlite::Connection| read_reindex_checkpoint(conn, &tenant_id)
            },
        )
        .await
    }

    async fn begin_reindex_checkpoint(
        &self,
        tenant: &TenantContext,
        checkpoint: &ReindexCheckpoint,
        continues: Option<&str>,
    ) -> StorageResult<bool> {
        let tenant_id = tenant.tenant_id().as_str().to_string();
        let run_id = checkpoint.run_id.clone();
        let scope = checkpoint.encode_scope()?;
        let progress = ReindexCheckpoint::encode_progress(&checkpoint.progress)?;
        let continues = continues.map(str::to_string);
        retry_bookkeeping_on_busy_async(
            self,
            "begin reindex checkpoint",
            MARKER_RETRY_BUDGET,
            || {
                let tenant_id = tenant_id.clone();
                let run_id = run_id.clone();
                let scope = scope.clone();
                let progress = progress.clone();
                let continues = continues.clone();
                move |conn: &rusqlite::Connection| {
                    if let Some(previous) = continues {
                        let taken = conn
                            .execute(
                                "UPDATE search_reindex_checkpoints
                                 SET run_id = ?2, scope = ?3, progress = ?4
                                 WHERE tenant_id = ?1 AND run_id = ?5",
                                params![tenant_id, run_id, scope, progress, previous],
                            )
                            .or_query_error("take reindex checkpoint over")?;
                        return Ok(taken == 1);
                    }
                    conn.execute(
                        "INSERT INTO search_reindex_checkpoints
                             (tenant_id, run_id, scope, progress)
                         VALUES (?1, ?2, ?3, ?4)
                         ON CONFLICT (tenant_id) DO UPDATE SET
                             run_id = ?2, scope = ?3, progress = ?4",
                        params![tenant_id, run_id, scope, progress],
                    )
                    .or_query_error("begin reindex checkpoint")?;
                    Ok(true)
                }
            },
        )
        .await
    }

    async fn save_reindex_checkpoint(
        &self,
        tenant: &TenantContext,
        run_id: &str,
        progress: &CheckpointProgress,
    ) -> StorageResult<bool> {
        let tenant_id = tenant.tenant_id().as_str().to_string();
        let run_id = run_id.to_string();
        let progress = ReindexCheckpoint::encode_progress(progress)?;
        retry_bookkeeping_on_busy_async(
            self,
            "save reindex checkpoint",
            MARKER_RETRY_BUDGET,
            || {
                let tenant_id = tenant_id.clone();
                let run_id = run_id.clone();
                let progress = progress.clone();
                move |conn: &rusqlite::Connection| {
                    let saved = conn
                        .execute(
                            "UPDATE search_reindex_checkpoints SET progress = ?3
                             WHERE tenant_id = ?1 AND run_id = ?2",
                            params![tenant_id, run_id, progress],
                        )
                        .or_query_error("save reindex checkpoint")?;
                    Ok(saved == 1)
                }
            },
        )
        .await
    }

    async fn clear_reindex_checkpoint(
        &self,
        tenant: &TenantContext,
        run_id: &str,
    ) -> StorageResult<()> {
        let tenant_id = tenant.tenant_id().as_str().to_string();
        let run_id = run_id.to_string();
        retry_bookkeeping_on_busy_async(
            self,
            "clear reindex checkpoint",
            MARKER_RETRY_BUDGET,
            || {
                let tenant_id = tenant_id.clone();
                let run_id = run_id.clone();
                move |conn: &rusqlite::Connection| {
                    conn.execute(
                        "DELETE FROM search_reindex_checkpoints
                         WHERE tenant_id = ?1 AND run_id = ?2",
                        params![tenant_id, run_id],
                    )
                    .or_query_error("clear reindex checkpoint")?;
                    Ok(())
                }
            },
        )
        .await
    }

    async fn clear_orphaned_reindex_checkpoints(&self) -> StorageResult<u64> {
        retry_bookkeeping_on_busy_async(
            self,
            "clear orphaned reindex checkpoints",
            MARKER_RETRY_BUDGET,
            || {
                |conn: &rusqlite::Connection| {
                    let removed = conn
                        .execute(
                            "DELETE FROM search_reindex_checkpoints
                             WHERE tenant_id NOT IN
                                 (SELECT tenant_id FROM bulk_manifests WHERE index_pending = 1)",
                            [],
                        )
                        .or_query_error("clear orphaned reindex checkpoints")?;
                    Ok(removed as u64)
                }
            },
        )
        .await
    }

    /// The resource types come from what the manifest actually ingested
    /// (`bulk_entry_results`), so nothing extra has to be stored to re-fire
    /// the rebuild.
    async fn list_manifests_awaiting_reindex(
        &self,
        limit: u32,
    ) -> StorageResult<Vec<PendingReindex>> {
        let conn = self.get_connection()?;
        let mut stmt = conn
            .prepare(
                "SELECT tenant_id, submitter, submission_id, manifest_id, added_at FROM bulk_manifests
                 WHERE index_pending = 1 ORDER BY added_at LIMIT ?1",
            )
            .map_err(|e| internal_error(format!("prepare pending reindex: {e}")))?;
        let rows = stmt
            .query_map(params![limit], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            })
            .map_err(|e| internal_error(format!("query pending reindex: {e}")))?;
        let mut pending = Vec::new();
        for row in rows {
            let (tenant_id, submitter, submission_id, manifest_id, added_at) =
                row.map_err(|e| internal_error(format!("row pending reindex: {e}")))?;
            // The registration time bounds the rebuild (#945 L3); a row
            // whose stamp does not parse gets the whole-type rebuild.
            let added_at = added_at
                .as_deref()
                .and_then(|added_at| chrono::DateTime::parse_from_rfc3339(added_at).ok())
                .map(|added_at| added_at.with_timezone(&Utc));
            let mut types_stmt = conn
                .prepare(
                    "SELECT DISTINCT resource_type FROM bulk_entry_results
                     WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3
                       AND manifest_id = ?4 AND resource_type IS NOT NULL
                     ORDER BY resource_type",
                )
                .map_err(|e| internal_error(format!("prepare pending types: {e}")))?;
            let types: Vec<String> = types_stmt
                .query_map(
                    params![tenant_id, submitter, submission_id, manifest_id],
                    |r| r.get::<_, String>(0),
                )
                .and_then(Iterator::collect)
                .map_err(|e| internal_error(format!("query pending types: {e}")))?;
            pending.push(PendingReindex {
                tenant: TenantContext::new(
                    TenantId::new(tenant_id),
                    TenantPermissions::full_access(),
                ),
                submission: SubmissionId::new(submitter, submission_id),
                manifest_id,
                resource_types: types,
                added_at,
            });
        }
        Ok(pending)
    }

    async fn get_manifest_for_worker(
        &self,
        lease: &ManifestLease,
    ) -> Result<ManifestWorkerView, LeaseError> {
        let conn = self.get_connection().map_err(LeaseError::Storage)?;
        type Row = (
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            i64,
            Option<String>,
            Option<String>,
            Option<String>,
        );
        let row: Row = conn
            .query_row(
                "SELECT manifest_url, fhir_base_url, output_format, file_request_headers,
                        oauth_metadata_urls, file_encryption_key, last_processed_line,
                        import_directives, submission_metadata,
                        (SELECT s.owner_subject FROM bulk_submissions s
                         WHERE s.tenant_id = bulk_manifests.tenant_id
                           AND s.submitter = bulk_manifests.submitter
                           AND s.submission_id = bulk_manifests.submission_id)
                 FROM bulk_manifests
                 WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3
                   AND manifest_id = ?4 AND status = 'processing'
                   AND worker_id = ?5 AND fencing_token = ?6",
                params![
                    lease.tenant.tenant_id().as_str(),
                    lease.submission_id.submitter,
                    lease.submission_id.submission_id,
                    lease.manifest_id,
                    lease.worker_id.as_str(),
                    lease.fencing_token as i64
                ],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                        r.get(9)?,
                    ))
                },
            )
            .map_err(|error| {
                if matches!(error, rusqlite::Error::QueryReturnedNoRows) {
                    lease_lost(lease)
                } else {
                    LeaseError::Storage(StorageError::Backend(classify_sqlite_error(
                        "get manifest for worker",
                        error,
                    )))
                }
            })?;

        let (
            manifest_url,
            fhir_base_url,
            output_format,
            headers_json,
            oauth_json,
            encryption_json,
            last_processed_line,
            import_json,
            metadata_json,
            owner_subject,
        ) = row;

        let decode_json = |field: &str, json: Option<&str>| -> StorageResult<Value> {
            match json {
                Some(text) => serde_json::from_str(text)
                    .map_err(|error| internal_error(format!("decode manifest {field}: {error}"))),
                None => Ok(Value::Array(Vec::new())),
            }
        };
        // Sealed at rest (GHSA-g93p-8hm6-4f25); a value that does not open
        // fails the manifest rather than fetching without it.
        let secrets = bulk_submit_secrets::open_fetch_secrets(
            &fetch_secret_scope(&lease.tenant, &lease.submission_id, &lease.manifest_id),
            headers_json.as_deref(),
            encryption_json.as_deref(),
        );
        let oauth_metadata_urls: Vec<String> =
            serde_json::from_value(decode_json("oauth_metadata_urls", oauth_json.as_deref())?)
                .map_err(|error| {
                    internal_error(format!("invalid manifest oauth_metadata_urls: {error}"))
                })?;
        let import_directives: Vec<(String, String)> =
            serde_json::from_value(decode_json("import_directives", import_json.as_deref())?)
                .map_err(|error| {
                    internal_error(format!("invalid manifest import_directives: {error}"))
                })?;
        let metadata: Vec<(String, String)> = serde_json::from_value(decode_json(
            "submission_metadata",
            metadata_json.as_deref(),
        )?)
        .map_err(|error| {
            internal_error(format!("invalid manifest submission_metadata: {error}"))
        })?;
        let fhir_version = fhir_version_from_output_format(output_format.as_deref());
        let (completed_output_files, file_resume_lines) =
            split_file_progress(&file_progress_rows(&conn, lease).map_err(LeaseError::Storage)?);

        Ok(ManifestWorkerView {
            manifest_id: lease.manifest_id.clone(),
            manifest_url,
            fhir_base_url,
            output_format,
            file_request_headers: secrets.file_request_headers,
            oauth_metadata_urls,
            file_encryption_key: secrets.file_encryption_key,
            import_directives,
            metadata,
            last_processed_line: u64::try_from(last_processed_line).map_err(|_| {
                internal_error("manifest last_processed_line does not fit u64".to_string())
            })?,
            file_resume_lines,
            completed_output_files,
            fhir_version,
            owner_subject,
            fetch_secrets_error: secrets.error,
        })
    }

    async fn mark_manifest_processing(&self, lease: &ManifestLease) -> Result<(), LeaseError> {
        // Idempotent status write guarded by worker_id + fencing_token: a busy
        // retry re-applies the same value, and a stale lease still loses (#942).
        // Promotion only, same as the per-batch stamp: an abort landing in the
        // window between the claim and this call already moved the manifest to
        // `'failed'`, and re-marking it `'processing'` would strand it there
        // with nobody able to claim it again (#968). That also makes the retry
        // safe past an abort — the replay matches nothing and reads as a lost
        // lease, which is what a cancelled manifest should look like here.
        let affected = retry_bookkeeping_on_busy_async(
            self,
            "mark manifest processing",
            lease_retry_budget(lease),
            || {
                let lease = lease.clone();
                move |conn: &rusqlite::Connection| {
                    conn.execute(
                        "UPDATE bulk_manifests SET status = 'processing'
                         WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3
                           AND manifest_id = ?4 AND status = 'processing'
                           AND worker_id = ?5 AND fencing_token = ?6",
                        params![
                            lease.tenant.tenant_id().as_str(),
                            lease.submission_id.submitter,
                            lease.submission_id.submission_id,
                            lease.manifest_id,
                            lease.worker_id.as_str(),
                            lease.fencing_token as i64
                        ],
                    )
                    .map_err(|e| StorageError::Backend(classify_sqlite_error("mark processing", e)))
                }
            },
        )
        .await
        .map_err(LeaseError::Storage)?;
        if affected == 0 {
            Err(lease_lost(lease))
        } else {
            Ok(())
        }
    }

    async fn add_manifest_progress(
        &self,
        lease: &ManifestLease,
        processed_delta: u64,
        failed_delta: u64,
        lines_delta: u64,
    ) -> Result<(), LeaseError> {
        // Deltas, not absolutes: the batch bookkeeping in `process_entries`
        // accumulates into the same columns, so assigning here would stomp it
        // and walk the counters backwards on resume (#969).
        //
        // That makes this the one retried bookkeeping write that is *not*
        // idempotent, so the fencing token alone would not make a reissue safe
        // — applying the delta twice would inflate the counters even under a
        // valid lease. What keeps the retry correct is the narrower argument in
        // `retry_bookkeeping_on_busy`: only busy/locked is retried, and an
        // attempt that fails busy/locked never took the write lock, so the
        // statement rolled back and added nothing. Hence `classify_sqlite_error`
        // rather than `internal_error` — misclassify the busy and this write
        // stops being retried at all (#942).
        let affected = retry_bookkeeping_on_busy_async(
            self,
            "manifest progress update",
            lease_retry_budget(lease),
            || {
                let lease = lease.clone();
                move |conn: &rusqlite::Connection| {
                    conn.execute(
                        "UPDATE bulk_manifests
                         SET processed_entries = processed_entries + ?1,
                             failed_entries = failed_entries + ?2,
                             last_processed_line = last_processed_line + ?3
                         WHERE tenant_id = ?4 AND submitter = ?5 AND submission_id = ?6
                           AND manifest_id = ?7 AND worker_id = ?8 AND fencing_token = ?9",
                        params![
                            processed_delta as i64,
                            failed_delta as i64,
                            lines_delta as i64,
                            lease.tenant.tenant_id().as_str(),
                            lease.submission_id.submitter,
                            lease.submission_id.submission_id,
                            lease.manifest_id,
                            lease.worker_id.as_str(),
                            lease.fencing_token as i64
                        ],
                    )
                    .map_err(|e| StorageError::Backend(classify_sqlite_error("update progress", e)))
                }
            },
        )
        .await
        .map_err(LeaseError::Storage)?;
        if affected == 0 {
            Err(lease_lost(lease))
        } else {
            Ok(())
        }
    }

    async fn update_manifest_bytes(
        &self,
        lease: &ManifestLease,
        bytes_processed: u64,
        bytes_total: u64,
    ) -> Result<(), LeaseError> {
        // MAX() keeps the write monotonic, so a busy retry is idempotent and
        // the worker_id + fencing_token guard still fences stale leases (#942).
        let affected = retry_bookkeeping_on_busy_async(
            self,
            "manifest bytes update",
            lease_retry_budget(lease),
            || {
                let lease = lease.clone();
                move |conn: &rusqlite::Connection| {
                    conn.execute(
                        "UPDATE bulk_manifests
                         SET bytes_processed = MAX(bytes_processed, ?1),
                             bytes_total = MAX(bytes_total, ?2)
                         WHERE tenant_id = ?3 AND submitter = ?4 AND submission_id = ?5
                           AND manifest_id = ?6 AND worker_id = ?7 AND fencing_token = ?8",
                        params![
                            bytes_processed as i64,
                            bytes_total as i64,
                            lease.tenant.tenant_id().as_str(),
                            lease.submission_id.submitter,
                            lease.submission_id.submission_id,
                            lease.manifest_id,
                            lease.worker_id.as_str(),
                            lease.fencing_token as i64
                        ],
                    )
                    .map_err(|e| StorageError::Backend(classify_sqlite_error("update bytes", e)))
                }
            },
        )
        .await
        .map_err(LeaseError::Storage)?;
        if affected == 0 {
            Err(lease_lost(lease))
        } else {
            Ok(())
        }
    }

    async fn update_manifest_phase(
        &self,
        lease: &ManifestLease,
        phase: ManifestPhase,
        files_done: u64,
        files_total: u64,
    ) -> Result<(), LeaseError> {
        let conn = self.get_connection().map_err(LeaseError::Storage)?;
        // Plain overwrite, unlike the monotonic MAX() the byte counters need:
        // the phase walks forward and back within a run (sizing a file, then
        // downloading it), and the fence below makes the lease holder the only
        // writer.
        let affected = conn
            .execute(
                "UPDATE bulk_manifests
                 SET phase = ?1, files_done = ?2, files_total = ?3
                 WHERE tenant_id = ?4 AND submitter = ?5 AND submission_id = ?6
                   AND manifest_id = ?7 AND worker_id = ?8 AND fencing_token = ?9",
                params![
                    phase.to_string(),
                    files_done as i64,
                    files_total as i64,
                    lease.tenant.tenant_id().as_str(),
                    lease.submission_id.submitter,
                    lease.submission_id.submission_id,
                    lease.manifest_id,
                    lease.worker_id.as_str(),
                    lease.fencing_token as i64
                ],
            )
            .map_err(|e| LeaseError::Storage(internal_error(format!("update phase: {e}"))))?;
        if affected == 0 {
            Err(lease_lost(lease))
        } else {
            Ok(())
        }
    }

    async fn record_output_file_done(
        &self,
        lease: &ManifestLease,
        file_url: &str,
    ) -> Result<(), LeaseError> {
        // Idempotent, so a busy retry may reissue it freely; the fence is the
        // `SELECT` from the leased manifest row, which yields no row to insert
        // once the lease has moved on.
        let affected = retry_bookkeeping_on_busy_async(
            self,
            "record completed file",
            lease_retry_budget(lease),
            || {
                let lease = lease.clone();
                let file_url = file_url.to_string();
                move |conn: &rusqlite::Connection| {
                    let recorded = conn
                        .execute(
                            "INSERT INTO bulk_manifest_file_progress
                                (tenant_id, submitter, submission_id, manifest_id, file_url,
                                 completed, updated_at)
                             SELECT ?1, ?2, ?3, ?4, ?5, 1, ?6
                             FROM bulk_manifests
                             WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3
                               AND manifest_id = ?4 AND worker_id = ?7 AND fencing_token = ?8
                             ON CONFLICT (tenant_id, submitter, submission_id, manifest_id, file_url)
                             DO UPDATE SET completed = 1, updated_at = excluded.updated_at",
                            params![
                                lease.tenant.tenant_id().as_str(),
                                lease.submission_id.submitter,
                                lease.submission_id.submission_id,
                                lease.manifest_id,
                                file_url,
                                Utc::now().to_rfc3339(),
                                lease.worker_id.as_str(),
                                lease.fencing_token as i64
                            ],
                        )
                        .map_err(|e| {
                            StorageError::Backend(classify_sqlite_error("record completed file", e))
                        })?;
                    if recorded > 0 {
                        conn.execute(
                            "UPDATE bulk_manifests SET attempts = 0
                             WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3
                               AND manifest_id = ?4 AND worker_id = ?5 AND fencing_token = ?6",
                            params![
                                lease.tenant.tenant_id().as_str(),
                                lease.submission_id.submitter,
                                lease.submission_id.submission_id,
                                lease.manifest_id,
                                lease.worker_id.as_str(),
                                lease.fencing_token as i64
                            ],
                        )
                        .map_err(|e| {
                            StorageError::Backend(classify_sqlite_error(
                                "refund manifest attempts",
                                e,
                            ))
                        })?;
                    }
                    Ok::<usize, StorageError>(recorded)
                }
            },
        )
        .await
        .map_err(LeaseError::Storage)?;
        if affected == 0 {
            Err(lease_lost(lease))
        } else {
            Ok(())
        }
    }

    async fn record_submit_file(
        &self,
        lease: &ManifestLease,
        file: &SubmitFileRecord,
    ) -> Result<(), LeaseError> {
        let staged =
            retry_bookkeeping_on_busy("record submit file", lease_retry_budget(lease), || {
                let mut conn = self.get_connection()?;
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| {
                        StorageError::Backend(classify_sqlite_error("begin staging", e))
                    })?;
                let lease_token = i64::try_from(lease.fencing_token).map_err(|_| {
                    internal_error("lease fencing_token does not fit i64".to_string())
                })?;
                let Some(state) = manifest_publication_state(&tx, lease)? else {
                    return Ok(None);
                };
                if state.status == "replaced"
                    || state.status != "processing"
                    || state.fencing_token != lease_token
                    || state.worker_id.as_deref() != Some(lease.worker_id.as_str())
                {
                    return Ok(None);
                }
                let canonical = canonical_publication_files(std::slice::from_ref(file))?;
                validate_publication_records(&state, &canonical)?;
                let staged = read_manifest_generation_records(&tx, lease, lease_token)?;
                let identity = |record: &SubmitFileRecord| {
                    (
                        record.file_type.clone(),
                        record.resource_type.clone(),
                        record.part_index,
                    )
                };
                if let Some(existing) = staged
                    .iter()
                    .find(|record| identity(record) == identity(file))
                {
                    if existing != file {
                        return Err(publication_conflict(
                            "staged artifact identity has conflicting content",
                        ));
                    }
                    tx.commit()
                        .map_err(|e| {
                            StorageError::Backend(classify_sqlite_error("commit staged replay", e))
                        })
                        .map(|()| Some(()))?;
                    return Ok(Some(()));
                }

                let count_severity = match &file.count_severity {
                    Some(value) => Some(serde_json::to_string(value).map_err(|error| {
                        internal_error(format!("encode count_severity: {error}"))
                    })?),
                    None => None,
                };
                let line_count = i64::try_from(file.line_count).map_err(|_| {
                    internal_error(format!("line_count {} exceeds i64", file.line_count))
                })?;
                let byte_count = i64::try_from(file.byte_count).map_err(|_| {
                    internal_error(format!("byte_count {} exceeds i64", file.byte_count))
                })?;
                tx.execute(
                    "INSERT INTO bulk_submit_files
                     (tenant_id, submitter, submission_id, manifest_id, manifest_url, file_type,
                      resource_type, part_index, fencing_token, file_path, line_count,
                      byte_count, count_severity, created_at, publication_excluded_reason)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, NULL)",
                    params![
                        lease.tenant.tenant_id().as_str(),
                        lease.submission_id.submitter,
                        lease.submission_id.submission_id,
                        lease.manifest_id,
                        file.manifest_url,
                        file.file_type,
                        file.resource_type,
                        file.part_index,
                        lease_token,
                        file.file_path,
                        line_count,
                        byte_count,
                        count_severity,
                        Utc::now().to_rfc3339(),
                    ],
                )
                .map_err(|e| {
                    StorageError::Backend(classify_sqlite_error("stage submit file", e))
                })?;
                tx.commit()
                    .map_err(|e| StorageError::Backend(classify_sqlite_error("commit staging", e)))
                    .map(|()| Some(()))
            })
            .await
            .map_err(LeaseError::Storage)?;
        if staged.is_none() {
            return Err(lease_lost(lease));
        }
        Ok(())
    }

    async fn publish_manifest_artifacts(
        &self,
        lease: &ManifestLease,
        files: &[SubmitFileRecord],
        terminal: ManifestPublicationStatus,
        index_pending: Option<&[String]>,
    ) -> Result<ManifestPublicationResult, LeaseError> {
        self.publish_index_pending(lease, files, terminal, index_pending)
            .await
    }

    async fn checkpoint_after_file(&self) {
        // Fold the WAL back into the database at a file boundary (#978). The
        // passive auto-checkpoint yields to the back-to-back batch writers and
        // lets the WAL grow into the multi-gigabyte range over a long ingest,
        // which slows every read and doubles disk use.
        //
        // A bare TRUNCATE held the write lock for the whole copy, minutes at
        // corpus scale, and the lease heartbeat queued behind it until the
        // lease expired (#1127): `checkpoint_wal` copies passively first and
        // then truncates under a one-second busy timeout. A busy return (a
        // reader still in a WAL frame) is fine — the next file boundary tries
        // again — so this is best-effort and never fails the ingest. It runs
        // on a blocking thread, and what it did is logged: the WAL frames and
        // bytes, and the duration, at `warn` when writers waited long.
        if self.is_memory() {
            return;
        }
        let truncate_owed = self.purge_truncate_owed().clone();
        let outcome = self
            .run_blocking_to_completion(move |conn| {
                super::wal::settling_purges(&truncate_owed, || checkpoint_wal(conn))
                    .map_err(|e| internal_error(format!("WAL checkpoint: {e}")))
            })
            .await;
        match outcome {
            Ok(report) => report.log(),
            Err(error) => tracing::warn!(
                %error,
                "sqlite WAL checkpoint after a bulk-submit file failed; the next file boundary retries"
            ),
        }
    }

    async fn finish_manifest(&self, lease: &ManifestLease) -> Result<(), LeaseError> {
        // The helper's fence (`status = 'processing'` plus this lease's worker
        // and fencing token) is what makes a finish that lands after
        // `abort_submission` moved the manifest to `'failed'` a `LeaseLost`
        // no-op instead of a silent rewrite back to `'completed'` (#968).
        self.publish_current_manifest_generation(lease, ManifestPublicationStatus::Completed)
            .await
    }

    async fn fail_manifest(
        &self,
        lease: &ManifestLease,
        error_message: &str,
    ) -> Result<(), LeaseError> {
        // Same fence as `finish_manifest`: an aborted manifest's outcome belongs
        // to the abort, so a late worker verdict gets `LeaseLost` instead (#968).
        self.publish_current_manifest_generation(
            lease,
            ManifestPublicationStatus::Failed {
                error_message: error_message.to_string(),
            },
        )
        .await
    }

    async fn set_manifest_fetch_params(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
        manifest_id: &str,
        fetch: ManifestFetchParams<'_>,
    ) -> StorageResult<()> {
        let conn = self.get_connection()?;
        // Never stored in the clear (GHSA-g93p-8hm6-4f25).
        let sealed = bulk_submit_secrets::seal_fetch_secrets(
            &fetch_secret_scope(tenant, id, manifest_id),
            fetch.file_request_headers,
            fetch.file_encryption_key,
        )
        .map_err(|e| internal_error(format!("seal manifest fetch credentials: {e}")))?;
        let headers_json = sealed.file_request_headers;
        let oauth_json = serde_json::to_string(fetch.oauth_metadata_urls).ok();
        let encryption_json = sealed.file_encryption_key;
        let import_json = serde_json::to_string(fetch.import_directives).ok();
        let metadata_json = serde_json::to_string(fetch.metadata).ok();
        conn.execute(
            "UPDATE bulk_manifests
             SET fhir_base_url = ?1, output_format = ?2, file_request_headers = ?3,
                 oauth_metadata_urls = ?4, file_encryption_key = ?5,
                 import_directives = ?6, submission_metadata = ?7
             WHERE tenant_id = ?8 AND submitter = ?9 AND submission_id = ?10
               AND manifest_id = ?11",
            params![
                fetch.fhir_base_url,
                fetch.output_format,
                headers_json,
                oauth_json,
                encryption_json,
                import_json,
                metadata_json,
                tenant.tenant_id().as_str(),
                id.submitter,
                id.submission_id,
                manifest_id
            ],
        )
        .map_err(|e| internal_error(format!("set manifest fetch params: {e}")))?;
        Ok(())
    }

    async fn replace_manifest_by_url(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
        manifest_url: &str,
    ) -> StorageResult<Vec<String>> {
        let conn = self.get_connection()?;
        let tenant_id = tenant.tenant_id().as_str();
        let mut stmt = conn
            .prepare(
                "SELECT manifest_id FROM bulk_manifests
                 WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3
                   AND manifest_url = ?4 AND status != 'replaced'",
            )
            .map_err(|e| internal_error(format!("prepare replace lookup: {e}")))?;
        let ids: Vec<String> = stmt
            .query_map(
                params![tenant_id, id.submitter, id.submission_id, manifest_url],
                |r| r.get::<_, String>(0),
            )
            .map_err(|e| internal_error(format!("query replace lookup: {e}")))?
            .filter_map(|r| r.ok())
            .collect();
        conn.execute(
            "UPDATE bulk_manifests SET status = 'replaced',
                 file_request_headers = NULL, file_encryption_key = NULL
             WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3 AND manifest_url = ?4",
            params![tenant_id, id.submitter, id.submission_id, manifest_url],
        )
        .map_err(|e| internal_error(format!("mark replaced: {e}")))?;
        Ok(ids)
    }

    async fn set_submission_kickoff_meta(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
        owner_subject: Option<&str>,
        request_url: &str,
        requires_access_token: bool,
    ) -> StorageResult<()> {
        let conn = self.get_connection()?;
        conn.execute(
            "UPDATE bulk_submissions
             SET owner_subject = ?1, request_url = ?2, requires_access_token = ?3
             WHERE tenant_id = ?4 AND submitter = ?5 AND submission_id = ?6",
            params![
                owner_subject,
                request_url,
                requires_access_token as i64,
                tenant.tenant_id().as_str(),
                id.submitter,
                id.submission_id
            ],
        )
        .map_err(|e| internal_error(format!("set kickoff meta: {e}")))?;
        Ok(())
    }

    async fn ensure_poll_token(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<String> {
        let conn = self.get_connection()?;
        let tenant_id = tenant.tenant_id().as_str();
        let existing: Option<String> = conn
            .query_row(
                "SELECT poll_token FROM bulk_submissions
                 WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3",
                params![tenant_id, id.submitter, id.submission_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .map_err(|e| internal_error(format!("read poll token: {e}")))?;
        if let Some(token) = existing {
            return Ok(token);
        }
        let token = Uuid::new_v4().to_string();
        store_poll_token_if_unset(&conn, tenant_id, id, &token)
    }

    async fn list_expired_submissions(
        &self,
        now: DateTime<Utc>,
        ttl: StdDuration,
        limit: u32,
    ) -> StorageResult<Vec<crate::core::bulk_submit_worker::ExpiredSubmission>> {
        let conn = self.get_connection()?;
        let cutoff = (now
            - chrono::Duration::from_std(ttl).unwrap_or_else(|_| chrono::Duration::seconds(86400)))
        .to_rfc3339();
        // Aborted submissions, plus complete or in-progress ones with no
        // unfinished manifest. The worker heartbeat does not move `updated_at`,
        // so a submission with pending/processing work is never listed --
        // `complete` included: it only means no further manifests will come,
        // and the ones already registered can ingest for longer than the TTL.
        // Nor is one, aborted or not, that still owes a search-index rebuild:
        // its manifests are the only record of that (#4342).
        // Unknown statuses are excluded in SQL: one corrupt row would otherwise
        // fail the parse below and with it every sweep pass.
        let mut stmt = conn
            .prepare(
                "SELECT s.tenant_id, s.submitter, s.submission_id, s.status
                 FROM bulk_submissions s
                 WHERE s.updated_at < ?1
                   AND (s.status = 'aborted'
                        OR (s.status IN ('complete', 'in-progress', 'in_progress')
                            AND NOT EXISTS (
                                SELECT 1 FROM bulk_manifests m
                                WHERE m.tenant_id = s.tenant_id
                                  AND m.submitter = s.submitter
                                  AND m.submission_id = s.submission_id
                                  AND m.status IN ('pending', 'processing'))))
                   AND NOT EXISTS (
                       SELECT 1 FROM bulk_manifests m
                       WHERE m.tenant_id = s.tenant_id
                         AND m.submitter = s.submitter
                         AND m.submission_id = s.submission_id
                         AND m.index_pending = 1)
                 ORDER BY s.updated_at LIMIT ?2",
            )
            .map_err(|e| internal_error(format!("prepare expired: {e}")))?;
        let rows = stmt
            .query_map(params![cutoff, limit], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })
            .map_err(|e| internal_error(format!("query expired: {e}")))?;
        let mut out = Vec::new();
        for row in rows {
            let (tenant_id, submitter, submission_id, status) =
                row.map_err(|e| internal_error(format!("row expired: {e}")))?;
            let status = status
                .parse::<crate::core::bulk_submit::SubmissionStatus>()
                .map_err(|e| internal_error(format!("row expired: {e}")))?;
            out.push(crate::core::bulk_submit_worker::ExpiredSubmission {
                tenant: TenantContext::new(
                    TenantId::new(tenant_id),
                    TenantPermissions::full_access(),
                ),
                id: SubmissionId::new(submitter, submission_id),
                status,
            });
        }
        Ok(out)
    }

    async fn purge_submission(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
        cutoff: DateTime<Utc>,
    ) -> StorageResult<bool> {
        let mut conn = self.get_connection()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| StorageError::Backend(classify_sqlite_error("begin purge", e)))?;
        let tenant_id = tenant.tenant_id().as_str();
        let cutoff = cutoff.to_rfc3339();
        // Re-check under the write lock: still terminal, still old enough, and
        // no manifest of a complete submission still being ingested or of any
        // still owing its rebuild.
        let eligible: bool = tx
            .query_row(
                "SELECT 1 FROM bulk_submissions
                 WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3
                   AND status IN ('complete', 'aborted') AND updated_at < ?4
                   AND NOT (status = 'complete' AND EXISTS (
                       SELECT 1 FROM bulk_manifests m
                       WHERE m.tenant_id = bulk_submissions.tenant_id
                         AND m.submitter = bulk_submissions.submitter
                         AND m.submission_id = bulk_submissions.submission_id
                         AND m.status IN ('pending', 'processing')))
                   AND NOT EXISTS (
                       SELECT 1 FROM bulk_manifests m
                       WHERE m.tenant_id = bulk_submissions.tenant_id
                         AND m.submitter = bulk_submissions.submitter
                         AND m.submission_id = bulk_submissions.submission_id
                         AND m.index_pending = 1)",
                params![tenant_id, id.submitter, id.submission_id, cutoff],
                |_| Ok(()),
            )
            .optional()
            .map_err(|e| StorageError::Backend(classify_sqlite_error("check purge", e)))?
            .is_some();
        if !eligible {
            return Ok(false);
        }
        // Receipts first (the bulk of the rows); the rest (manifests, changes,
        // files, progress) cascades from the submission row.
        tx.execute(
            "DELETE FROM bulk_entry_results
             WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3",
            params![tenant_id, id.submitter, id.submission_id],
        )
        .map_err(|e| StorageError::Backend(classify_sqlite_error("purge receipts", e)))?;
        let deleted = tx
            .execute(
                "DELETE FROM bulk_submissions
                 WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3
                   AND status IN ('complete', 'aborted') AND updated_at < ?4",
                params![tenant_id, id.submitter, id.submission_id, cutoff],
            )
            .map_err(|e| StorageError::Backend(classify_sqlite_error("purge submission", e)))?;
        tx.commit()
            .map_err(|e| StorageError::Backend(classify_sqlite_error("commit purge", e)))?;
        Ok(deleted > 0)
    }

    async fn resolve_poll_token(&self, token: &str) -> StorageResult<Option<PollTokenTarget>> {
        let conn = self.get_connection()?;
        let row: Option<(String, String, String, Option<String>)> = conn
            .query_row(
                "SELECT tenant_id, submitter, submission_id, owner_subject
                 FROM bulk_submissions WHERE poll_token = ?1",
                params![token],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .ok();
        Ok(row.map(
            |(tenant_id, submitter, submission_id, owner_subject)| PollTokenTarget {
                tenant: TenantContext::new(
                    TenantId::new(tenant_id),
                    TenantPermissions::full_access(),
                ),
                submission_id: SubmissionId::new(submitter, submission_id),
                owner_subject,
            },
        ))
    }

    async fn clear_poll_token(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<()> {
        let conn = self.get_connection()?;
        conn.execute(
            "UPDATE bulk_submissions SET poll_token = NULL
             WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3",
            params![tenant.tenant_id().as_str(), id.submitter, id.submission_id],
        )
        .map_err(|e| internal_error(format!("clear poll token: {e}")))?;
        Ok(())
    }

    async fn list_submit_files(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<Vec<SubmitFileRow>> {
        let conn = self.get_connection()?;
        let mut stmt = conn
            .prepare(
                "SELECT f.manifest_url, f.file_type, f.resource_type, f.part_index, f.fencing_token,
                        f.file_path, f.line_count, f.byte_count, f.count_severity,
                        f.manifest_id, m.publication_worker_id
                 FROM bulk_submit_files AS f
                 INNER JOIN bulk_manifests AS m
                   ON m.tenant_id = f.tenant_id
                      AND m.submitter = f.submitter
                      AND m.submission_id = f.submission_id
                      AND m.manifest_id = f.manifest_id
                      AND m.published_token = f.fencing_token
                 WHERE f.manifest_id IS NOT NULL
                   AND f.tenant_id = ?1
                   AND f.submitter = ?2
                   AND f.submission_id = ?3
                   AND f.publication_excluded_reason IS NULL
                   AND m.published_token IS NOT NULL
                   AND m.publication_status IN ('completed', 'failed')
                 ORDER BY f.id",
            )
            .map_err(|e| internal_error(format!("prepare list files: {e}")))?;
        let rows = stmt
            .query_map(
                params![tenant.tenant_id().as_str(), id.submitter, id.submission_id],
                |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, i64>(6)?,
                        r.get::<_, i64>(7)?,
                        r.get::<_, Option<String>>(8)?,
                        r.get::<_, Option<String>>(9)?,
                        r.get::<_, Option<String>>(10)?,
                    ))
                },
            )
            .map_err(|e| internal_error(format!("query list files: {e}")))?;
        let mut out = Vec::new();
        for row in rows {
            let (
                manifest_url,
                file_type,
                resource_type,
                part_index,
                fencing_token,
                file_path,
                line_count,
                byte_count,
                count_severity,
                manifest_id,
                publication_worker_id,
            ) = row.map_err(|e| internal_error(format!("row list files: {e}")))?;
            out.push(publication_row_from_parts(
                manifest_url,
                file_type,
                resource_type,
                part_index,
                fencing_token,
                file_path,
                line_count,
                byte_count,
                count_severity,
                manifest_id,
                publication_worker_id.is_none(),
            )?);
        }
        Ok(out)
    }

    async fn delete_submission_artifacts(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<()> {
        let mut conn = self.get_connection()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| {
                StorageError::Backend(classify_sqlite_error("begin artifact cleanup", e))
            })?;
        tx.execute(
            "DELETE FROM bulk_submit_files
             WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3",
            params![tenant.tenant_id().as_str(), id.submitter, id.submission_id],
        )
        .map_err(|e| {
            StorageError::Backend(classify_sqlite_error("delete submission artifacts", e))
        })?;
        tx.execute(
            "UPDATE bulk_manifests
             SET published_token = NULL, publication_status = NULL,
                 publication_error_message = NULL, publication_worker_id = NULL
             WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3",
            params![tenant.tenant_id().as_str(), id.submitter, id.submission_id],
        )
        .map_err(|e| {
            StorageError::Backend(classify_sqlite_error("clear publication markers", e))
        })?;
        tx.commit().map_err(|e| {
            StorageError::Backend(classify_sqlite_error("commit artifact cleanup", e))
        })?;
        Ok(())
    }

    async fn count_active_submissions(&self, tenant: &TenantContext) -> StorageResult<u64> {
        // Two terms. The first is the open submissions that hold a place:
        // no manifests yet, or one still pending or processing. The second is
        // the `complete` submissions with a manifest still pending or
        // processing; it starts from those manifests, not from the
        // submissions, so that completed submissions kept until the TTL sweep
        // are not each looked up on every kick-off.
        //
        // The dashboard's background loop reads this too, so the wait for a
        // pooled connection is on a blocking thread (#3775).
        let tenant_id = tenant.tenant_id().as_str().to_string();
        self.run_read(move |conn: &rusqlite::Connection| {
            let count: i64 = conn
                .query_row(
                    "SELECT
                  (SELECT COUNT(*) FROM bulk_submissions s
                   WHERE s.tenant_id = ?1 AND s.status = 'in-progress'
                     AND (NOT EXISTS (SELECT 1 FROM bulk_manifests m
                                      WHERE m.tenant_id = s.tenant_id
                                        AND m.submitter = s.submitter
                                        AND m.submission_id = s.submission_id)
                          OR EXISTS (SELECT 1 FROM bulk_manifests m
                                     WHERE m.tenant_id = s.tenant_id
                                       AND m.submitter = s.submitter
                                       AND m.submission_id = s.submission_id
                                       AND m.status IN ('pending', 'processing'))))
                  + (SELECT COUNT(*) FROM (
                       SELECT DISTINCT m.tenant_id, m.submitter, m.submission_id
                       FROM bulk_manifests m
                       CROSS JOIN bulk_submissions s
                       WHERE m.tenant_id = ?1 AND m.status IN ('pending', 'processing')
                         AND s.tenant_id = m.tenant_id
                         AND s.submitter = m.submitter
                         AND s.submission_id = m.submission_id
                         AND s.status = 'complete') AS queued_on_complete)",
                    params![tenant_id],
                    |r| r.get(0),
                )
                .map_err(|e| internal_error(format!("count active submissions: {e}")))?;
            Ok(count.max(0) as u64)
        })
        .await
    }

    async fn count_active_submissions_all_tenants(&self) -> StorageResult<u64> {
        let conn = self.get_connection()?;
        let count: i64 = conn
            .query_row(
                "SELECT
                  (SELECT COUNT(*) FROM bulk_submissions s
                   WHERE s.status = 'in-progress'
                     AND (NOT EXISTS (SELECT 1 FROM bulk_manifests m
                                      WHERE m.tenant_id = s.tenant_id
                                        AND m.submitter = s.submitter
                                        AND m.submission_id = s.submission_id)
                          OR EXISTS (SELECT 1 FROM bulk_manifests m
                                     WHERE m.tenant_id = s.tenant_id
                                       AND m.submitter = s.submitter
                                       AND m.submission_id = s.submission_id
                                       AND m.status IN ('pending', 'processing'))))
                  + (SELECT COUNT(*) FROM (
                       SELECT DISTINCT m.tenant_id, m.submitter, m.submission_id
                       FROM bulk_manifests m
                       CROSS JOIN bulk_submissions s
                       WHERE m.status IN ('pending', 'processing')
                         AND s.tenant_id = m.tenant_id
                         AND s.submitter = m.submitter
                         AND s.submission_id = m.submission_id
                         AND s.status = 'complete') AS queued_on_complete)",
                [],
                |r| r.get(0),
            )
            .map_err(|e| internal_error(format!("count active submissions: {e}")))?;
        Ok(count.max(0) as u64)
    }

    async fn ensure_transaction_time(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<DateTime<Utc>> {
        let conn = self.get_connection()?;
        let tenant_id = tenant.tenant_id().as_str();
        let existing: Option<String> = conn
            .query_row(
                "SELECT transaction_time FROM bulk_submissions
                 WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3",
                params![tenant_id, id.submitter, id.submission_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .map_err(|e| internal_error(format!("read transaction_time: {e}")))?;
        if let Some(ts) = existing.as_deref() {
            if let Ok(dt) = DateTime::parse_from_rfc3339(ts) {
                return Ok(dt.with_timezone(&Utc));
            }
        }
        let now = Utc::now();
        conn.execute(
            "UPDATE bulk_submissions SET transaction_time = ?1
             WHERE tenant_id = ?2 AND submitter = ?3 AND submission_id = ?4",
            params![now.to_rfc3339(), tenant_id, id.submitter, id.submission_id],
        )
        .map_err(|e| internal_error(format!("set transaction_time: {e}")))?;
        Ok(now)
    }
}

impl SqliteBackend {
    /// Atomically replaces and publishes the complete artifact set for a lease.
    ///
    /// The entire attempt—state selection, staged-row replacement, and
    /// terminal fencing update—runs in one immediate transaction. A
    /// successful commit is the only point at which a new generation becomes
    /// visible to future publication queries. The manifest owes no index rebuild.
    pub async fn publish_manifest_artifacts(
        &self,
        lease: &ManifestLease,
        files: &[SubmitFileRecord],
        terminal: ManifestPublicationStatus,
    ) -> Result<ManifestPublicationResult, LeaseError> {
        self.publish_index_pending(lease, files, terminal, None)
            .await
    }

    /// [`Self::publish_manifest_artifacts`], recording in the same transaction
    /// the index rebuild the manifest owes, if any.
    pub(crate) async fn publish_index_pending(
        &self,
        lease: &ManifestLease,
        files: &[SubmitFileRecord],
        terminal: ManifestPublicationStatus,
        index_pending: Option<&[String]>,
    ) -> Result<ManifestPublicationResult, LeaseError> {
        let canonical = canonical_publication_files(files).map_err(LeaseError::Storage)?;
        let outcome = retry_bookkeeping_on_busy(
            "publish manifest artifacts",
            lease_retry_budget(lease),
            || {
                let mut conn = self.get_connection()?;
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| {
                        StorageError::Backend(classify_sqlite_error("begin publication", e))
                    })?;
                let Some(outcome) =
                    publish_manifest_artifacts_in_tx(&tx, lease, &canonical, &terminal)?
                else {
                    return Ok(None);
                };
                if index_pending.is_some() && outcome == ManifestPublicationResult::Published {
                    mark_index_pending_in_tx(
                        &tx,
                        lease.tenant.tenant_id().as_str(),
                        &lease.submission_id,
                        &lease.manifest_id,
                    )?;
                }
                tx.commit()
                    .map_err(|e| {
                        StorageError::Backend(classify_sqlite_error("commit publication", e))
                    })
                    .map(|()| Some(outcome))
            },
        )
        .await
        .map_err(LeaseError::Storage)?;
        outcome.ok_or_else(|| lease_lost(lease))
    }

    /// Publishes the generation already staged for `lease`. Terminal finish and
    /// failure read the staged set inside the publication transaction, so a
    /// concurrent staging write cannot be omitted from the atomic commit.
    async fn publish_current_manifest_generation(
        &self,
        lease: &ManifestLease,
        terminal: ManifestPublicationStatus,
    ) -> Result<(), LeaseError> {
        let outcome = retry_bookkeeping_on_busy(
            "finish manifest publication",
            lease_retry_budget(lease),
            || {
                let mut conn = self.get_connection()?;
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| {
                        StorageError::Backend(classify_sqlite_error("begin finish publication", e))
                    })?;
                let lease_token = i64::try_from(lease.fencing_token).map_err(|_| {
                    internal_error("lease fencing_token does not fit i64".to_string())
                })?;
                let Some(state) = manifest_publication_state(&tx, lease)? else {
                    return Ok(None);
                };
                if state.status == "replaced" || state.fencing_token != lease_token {
                    return Ok(None);
                }

                let staged = if state.status == "processing" {
                    if state.worker_id.as_deref() != Some(lease.worker_id.as_str()) {
                        return Ok(None);
                    }
                    read_manifest_generation_records(&tx, lease, lease_token)?
                } else {
                    let published_token_matches = state.published_token == Some(lease_token);
                    let publisher_matches =
                        state.publication_worker_id.as_deref() == Some(lease.worker_id.as_str());
                    if !published_token_matches || !publisher_matches {
                        return Ok(None);
                    }
                    let (terminal_status, terminal_error) = publication_status_parts(&terminal);
                    if state.status != terminal_status
                        || state.publication_status.as_deref() != Some(terminal_status)
                        || state.publication_error_message != terminal_error.map(str::to_string)
                    {
                        return Err(publication_conflict(
                            "terminal state changed for the same publication",
                        ));
                    }
                    read_manifest_generation_records(&tx, lease, lease_token)?
                };
                let staged = canonical_publication_files(&staged)?;
                let Some(outcome) =
                    publish_manifest_artifacts_in_tx(&tx, lease, &staged, &terminal)?
                else {
                    return Ok(None);
                };
                tx.commit()
                    .map_err(|e| {
                        StorageError::Backend(classify_sqlite_error("commit finish publication", e))
                    })
                    .map(|()| Some(outcome))
            },
        )
        .await
        .map_err(LeaseError::Storage)?;
        outcome.map(|_| ()).ok_or_else(|| lease_lost(lease))
    }
}

#[derive(Debug)]
struct ManifestPublicationState {
    manifest_url: Option<String>,
    status: String,
    fencing_token: i64,
    worker_id: Option<String>,
    published_token: Option<i64>,
    publication_status: Option<String>,
    publication_error_message: Option<String>,
    publication_worker_id: Option<String>,
}

/// Reads the full tenant/submission/manifest publication identity. A missing
/// identity is a lost lease; every SQLite failure is a storage error.
fn manifest_publication_state(
    tx: &rusqlite::Transaction<'_>,
    lease: &ManifestLease,
) -> StorageResult<Option<ManifestPublicationState>> {
    let state = match tx.query_row(
        "SELECT manifest_url, status, fencing_token, worker_id,
                published_token, publication_status, publication_error_message,
                publication_worker_id
         FROM bulk_manifests
         WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3
           AND manifest_id = ?4",
        params![
            lease.tenant.tenant_id().as_str(),
            lease.submission_id.submitter,
            lease.submission_id.submission_id,
            lease.manifest_id,
        ],
        |row| {
            Ok(ManifestPublicationState {
                manifest_url: row.get(0)?,
                status: row.get(1)?,
                fencing_token: row.get(2)?,
                worker_id: row.get(3)?,
                published_token: row.get(4)?,
                publication_status: row.get(5)?,
                publication_error_message: row.get(6)?,
                publication_worker_id: row.get(7)?,
            })
        },
    ) {
        Ok(state) => state,
        Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
        Err(error) => {
            return Err(StorageError::Backend(classify_sqlite_error(
                "read publication state",
                error,
            )));
        }
    };
    Ok(Some(state))
}

fn publication_conflict(message: impl Into<String>) -> StorageError {
    internal_error(format!("manifest publication conflict: {}", message.into()))
}

fn publication_status_parts(terminal: &ManifestPublicationStatus) -> (&'static str, Option<&str>) {
    match terminal {
        ManifestPublicationStatus::Completed => ("completed", None),
        ManifestPublicationStatus::Failed { error_message } => {
            ("failed", Some(error_message.as_str()))
        }
    }
}

/// Reads the artifact generation stored for one exact fencing token. The caller
/// supplies the marker token for replay or the lease token for staged work.
fn read_manifest_generation_records(
    conn: &rusqlite::Connection,
    lease: &ManifestLease,
    fencing_token: i64,
) -> StorageResult<Vec<SubmitFileRecord>> {
    let mut stmt = conn
        .prepare(
            "SELECT manifest_url, file_type, resource_type, part_index, file_path,
                    line_count, byte_count, count_severity
             FROM bulk_submit_files
             WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3
               AND manifest_id = ?4 AND fencing_token = ?5
               AND publication_excluded_reason IS NULL
             ORDER BY id",
        )
        .map_err(|e| StorageError::Backend(classify_sqlite_error("prepare publication rows", e)))?;
    let rows = stmt
        .query_map(
            params![
                lease.tenant.tenant_id().as_str(),
                lease.submission_id.submitter,
                lease.submission_id.submission_id,
                lease.manifest_id,
                fencing_token,
            ],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, Option<String>>(7)?,
                ))
            },
        )
        .map_err(|e| StorageError::Backend(classify_sqlite_error("query publication rows", e)))?;
    let mut records = Vec::new();
    for row in rows {
        let (
            manifest_url,
            file_type,
            resource_type,
            part_index,
            file_path,
            line_count,
            byte_count,
            count_severity,
        ) = row
            .map_err(|e| StorageError::Backend(classify_sqlite_error("read publication row", e)))?;
        records.push(publication_record_from_parts(
            manifest_url,
            file_type,
            resource_type,
            part_index,
            fencing_token,
            file_path,
            line_count,
            byte_count,
            count_severity,
        )?);
    }
    Ok(records)
}

fn validate_publication_records(
    state: &ManifestPublicationState,
    records: &[SubmitFileRecord],
) -> StorageResult<()> {
    for file in records {
        if !matches!(file.file_type.as_str(), "output" | "error" | "deleted") {
            return Err(publication_conflict(format!(
                "invalid file_type: {}",
                file.file_type
            )));
        }
        match (&file.manifest_url, &state.manifest_url) {
            (Some(file_url), Some(manifest_url)) if file_url == manifest_url => {}
            _ => {
                return Err(publication_conflict(
                    "artifact manifest_url does not match the leased manifest",
                ));
            }
        }
    }
    Ok(())
}

/// Converts a persisted publication row to the shared semantic value. Corrupt
/// numeric columns and JSON are storage errors, never silently filtered rows.
#[allow(clippy::too_many_arguments)]
fn publication_record_from_parts(
    manifest_url: Option<String>,
    file_type: String,
    resource_type: Option<String>,
    part_index: i64,
    fencing_token: i64,
    file_path: String,
    line_count: i64,
    byte_count: i64,
    count_severity: Option<String>,
) -> StorageResult<SubmitFileRecord> {
    let count_severity = match count_severity {
        Some(text) => Some(serde_json::from_str::<Value>(&text).map_err(|error| {
            internal_error(format!("decode published count_severity: {error}"))
        })?),
        None => None,
    };
    let part_index = u32::try_from(part_index)
        .map_err(|_| internal_error("published part_index does not fit u32".to_string()))?;
    if fencing_token < 0 {
        return Err(internal_error(
            "published fencing_token is negative".to_string(),
        ));
    }
    let line_count = u64::try_from(line_count)
        .map_err(|_| internal_error("published line_count does not fit u64".to_string()))?;
    let byte_count = u64::try_from(byte_count)
        .map_err(|_| internal_error("published byte_count does not fit u64".to_string()))?;
    Ok(SubmitFileRecord {
        manifest_url,
        file_type,
        resource_type,
        part_index,
        file_path,
        line_count,
        byte_count,
        count_severity,
    })
}

/// Converts a visible artifact row to the shared consumer value. All semantic
/// decoding and range checks are shared with the publication reader.
#[allow(clippy::too_many_arguments)]
fn publication_row_from_parts(
    manifest_url: Option<String>,
    file_type: String,
    resource_type: Option<String>,
    part_index: i64,
    fencing_token: i64,
    file_path: String,
    line_count: i64,
    byte_count: i64,
    count_severity: Option<String>,
    manifest_id: Option<String>,
    legacy_locator: bool,
) -> StorageResult<SubmitFileRow> {
    let record = publication_record_from_parts(
        manifest_url,
        file_type,
        resource_type,
        part_index,
        fencing_token,
        file_path,
        line_count,
        byte_count,
        count_severity,
    )?;
    Ok(SubmitFileRow {
        manifest_url: record.manifest_url,
        file_type: record.file_type,
        resource_type: record.resource_type,
        part_index: record.part_index,
        fencing_token: fencing_token as u64,
        manifest_id,
        legacy_locator,
        file_path: record.file_path,
        line_count: record.line_count,
        byte_count: record.byte_count,
        count_severity: record.count_severity,
    })
}

/// Sets the #1125 marker of a manifest and drops a rebuild checkpoint that
/// names it. The types are not stored: the listing derives them.
fn mark_index_pending_in_tx(
    tx: &rusqlite::Transaction<'_>,
    tenant_id: &str,
    submission: &SubmissionId,
    manifest_id: &str,
) -> StorageResult<()> {
    tx.execute(
        "UPDATE bulk_manifests SET index_pending = 1
         WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3
           AND manifest_id = ?4",
        params![
            tenant_id,
            submission.submitter,
            submission.submission_id,
            manifest_id,
        ],
    )
    .or_query_error("mark index pending")?;
    if read_reindex_checkpoint(tx, tenant_id)?
        .is_some_and(|checkpoint| checkpoint.names_manifest(manifest_id))
    {
        delete_reindex_checkpoint(tx, tenant_id)?;
    }
    Ok(())
}

/// Returns `None` for lease loss and `Some` for a committed publication. All
/// writes remain protected by the transaction's rollback-on-drop behavior.
fn publish_manifest_artifacts_in_tx(
    tx: &rusqlite::Transaction<'_>,
    lease: &ManifestLease,
    canonical: &[SubmitFileRecord],
    terminal: &ManifestPublicationStatus,
) -> StorageResult<Option<ManifestPublicationResult>> {
    let lease_token = i64::try_from(lease.fencing_token)
        .map_err(|_| internal_error("lease fencing_token does not fit i64".to_string()))?;
    let Some(state) = manifest_publication_state(tx, lease)? else {
        return Ok(None);
    };
    if state.status == "replaced" || state.fencing_token != lease_token {
        return Ok(None);
    }

    let published_token_matches = state.published_token == Some(lease_token);
    let publisher_matches =
        state.publication_worker_id.as_deref() == Some(lease.worker_id.as_str());
    if published_token_matches {
        if !publisher_matches {
            return Ok(None);
        }
        let (terminal_status, terminal_error) = publication_status_parts(terminal);
        if state.publication_status.as_deref() != Some(terminal_status)
            || state.status != terminal_status
            || state.publication_error_message != terminal_error.map(str::to_string)
        {
            return Err(publication_conflict(
                "terminal state changed for the same publication",
            ));
        }

        let persisted = read_manifest_generation_records(tx, lease, lease_token)?;
        let persisted = canonical_publication_files(&persisted)?;
        if persisted != canonical {
            return Err(publication_conflict(
                "artifact payload changed for the same publication",
            ));
        }
        return Ok(Some(ManifestPublicationResult::AlreadyPublished));
    }

    // Fresh work must still be owned by this exact lease. An older publication
    // marker is allowed and remains selected until this transaction replaces it.
    if state.status != "processing" || state.worker_id.as_deref() != Some(lease.worker_id.as_str())
    {
        return Ok(None);
    }

    validate_publication_records(&state, canonical)?;

    tx.execute(
        "DELETE FROM bulk_submit_files
         WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3
           AND manifest_id = ?4 AND fencing_token = ?5",
        params![
            lease.tenant.tenant_id().as_str(),
            lease.submission_id.submitter,
            lease.submission_id.submission_id,
            lease.manifest_id,
            lease_token,
        ],
    )
    .map_err(|e| StorageError::Backend(classify_sqlite_error("delete staged files", e)))?;

    for file in canonical {
        let count_severity = match &file.count_severity {
            Some(value) => Some(
                serde_json::to_string(value)
                    .map_err(|error| internal_error(format!("encode count_severity: {error}")))?,
            ),
            None => None,
        };
        let line_count = i64::try_from(file.line_count)
            .map_err(|_| internal_error(format!("line_count {} exceeds i64", file.line_count)))?;
        let byte_count = i64::try_from(file.byte_count)
            .map_err(|_| internal_error(format!("byte_count {} exceeds i64", file.byte_count)))?;
        tx.execute(
            "INSERT INTO bulk_submit_files
             (tenant_id, submitter, submission_id, manifest_id, manifest_url, file_type,
              resource_type, part_index, fencing_token, file_path, line_count, byte_count,
              count_severity, created_at, publication_excluded_reason)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, NULL)",
            params![
                lease.tenant.tenant_id().as_str(),
                lease.submission_id.submitter,
                lease.submission_id.submission_id,
                lease.manifest_id,
                file.manifest_url,
                file.file_type,
                file.resource_type,
                file.part_index,
                lease_token,
                file.file_path,
                line_count,
                byte_count,
                count_severity,
                Utc::now().to_rfc3339(),
            ],
        )
        .map_err(|e| StorageError::Backend(classify_sqlite_error("insert publication file", e)))?;
    }

    let (terminal_status, terminal_error) = publication_status_parts(terminal);
    let affected = tx
        .execute(
            "UPDATE bulk_manifests
             SET status = ?5, published_token = ?6, publication_status = ?7,
                 publication_error_message = ?8, publication_worker_id = ?9,
                 worker_id = NULL, lease_expiry = NULL,
                 file_request_headers = NULL, file_encryption_key = NULL
             WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3
               AND manifest_id = ?4 AND status = 'processing'
               AND worker_id = ?10 AND fencing_token = ?11",
            params![
                lease.tenant.tenant_id().as_str(),
                lease.submission_id.submitter,
                lease.submission_id.submission_id,
                lease.manifest_id,
                terminal_status,
                lease_token,
                terminal_status,
                terminal_error,
                lease.worker_id.as_str(),
                lease.worker_id.as_str(),
                lease_token,
            ],
        )
        .map_err(|e| StorageError::Backend(classify_sqlite_error("publish manifest", e)))?;
    if affected != 1 {
        return Ok(None);
    }
    Ok(Some(ManifestPublicationResult::Published))
}

/// Stores `minted` as the submission's poll token unless one is already set,
/// and returns the stored token. Two first calls can both read no token; the
/// one whose write lands second keeps the first one's token instead of
/// overwriting it, so every caller returns the same status URL.
fn store_poll_token_if_unset(
    conn: &rusqlite::Connection,
    tenant_id: &str,
    id: &SubmissionId,
    minted: &str,
) -> StorageResult<String> {
    conn.execute(
        "UPDATE bulk_submissions SET poll_token = ?1
         WHERE tenant_id = ?2 AND submitter = ?3 AND submission_id = ?4
           AND poll_token IS NULL",
        params![minted, tenant_id, id.submitter, id.submission_id],
    )
    .map_err(|e| internal_error(format!("set poll token: {e}")))?;
    let stored: Option<String> = conn
        .query_row(
            "SELECT poll_token FROM bulk_submissions
             WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3",
            params![tenant_id, id.submitter, id.submission_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .map_err(|e| internal_error(format!("read poll token: {e}")))?;
    Ok(stored.unwrap_or_else(|| minted.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::bulk_submit::CancelToken;
    use crate::tenant::{TenantId, TenantPermissions};
    use serde_json::json;

    mod paging_contract {
        use crate as persistence;
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/bulk_submit/paging_contract.rs"
        ));
    }

    mod consumer_contract {
        use crate as persistence;
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/bulk_submit/consumer_contract.rs"
        ));
    }

    mod claim_contract {
        use crate as persistence;
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/bulk_submit/claim_contract.rs"
        ));
    }

    /// A caller that read no token before another one stored its token keeps
    /// the stored one rather than overwriting it (#2702).
    #[tokio::test]
    async fn a_stored_poll_token_wins_over_a_concurrent_mint() {
        let backend = SqliteBackend::in_memory().unwrap();
        backend.init_schema().unwrap();
        let tenant = TenantContext::new(TenantId::new("t"), TenantPermissions::full_access());
        let id = SubmissionId::generate("sys");
        backend.create_submission(&tenant, &id, None).await.unwrap();

        let first = backend.ensure_poll_token(&tenant, &id).await.unwrap();
        let conn = backend.get_connection().unwrap();
        let raced =
            store_poll_token_if_unset(&conn, tenant.tenant_id().as_str(), &id, "late-minted")
                .unwrap();
        assert_eq!(raced, first);
        drop(conn);
        assert_eq!(
            backend.ensure_poll_token(&tenant, &id).await.unwrap(),
            first
        );
    }

    mod publication {
        use super::*;
        use crate::core::bulk_submit_publication::ManifestPublicationResult;
        use crate::core::bulk_submit_publication::ManifestPublicationStatus;

        fn publication_file(
            manifest_url: &str,
            file_type: &str,
            resource_type: Option<&str>,
            part_index: u32,
            file_path: &str,
            count_severity: Option<Value>,
        ) -> SubmitFileRecord {
            SubmitFileRecord {
                manifest_url: Some(manifest_url.to_string()),
                file_type: file_type.to_string(),
                resource_type: resource_type.map(str::to_string),
                part_index,
                file_path: file_path.to_string(),
                line_count: 1,
                byte_count: 16,
                count_severity,
            }
        }

        async fn claim(
            backend: &SqliteBackend,
            manifest_url: &str,
        ) -> (TenantContext, SubmissionId, ManifestLease) {
            let tenant = create_test_tenant();
            let submission = SubmissionId::generate("publication");
            backend
                .create_submission(&tenant, &submission, None)
                .await
                .unwrap();
            backend
                .add_manifest(&tenant, &submission, Some(manifest_url), None)
                .await
                .unwrap();
            let lease = backend
                .claim_next_manifest(&WorkerId::new("publisher"), StdDuration::from_secs(60))
                .await
                .unwrap()
                .unwrap();
            (tenant, submission, lease)
        }

        pub(super) fn publication_row_count(
            backend: &SqliteBackend,
            tenant: &TenantContext,
            submission: &SubmissionId,
            manifest_id: &str,
        ) -> i64 {
            backend
                .get_connection()
                .unwrap()
                .query_row(
                    "SELECT COUNT(*) FROM bulk_submit_files
                     WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3
                       AND manifest_id = ?4",
                    params![
                        tenant.tenant_id().as_str(),
                        submission.submitter,
                        submission.submission_id,
                        manifest_id,
                    ],
                    |row| row.get(0),
                )
                .unwrap()
        }

        #[allow(clippy::type_complexity)] // Exact persisted columns for rollback assertions.
        pub(super) fn publication_marker(
            backend: &SqliteBackend,
            tenant: &TenantContext,
            submission: &SubmissionId,
            manifest_id: &str,
        ) -> (
            String,
            Option<i64>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        ) {
            backend
                .get_connection()
                .unwrap()
                .query_row(
                    "SELECT status, published_token, publication_status,
                            publication_error_message, publication_worker_id, worker_id
                     FROM bulk_manifests
                     WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3
                       AND manifest_id = ?4",
                    params![
                        tenant.tenant_id().as_str(),
                        submission.submitter,
                        submission.submission_id,
                        manifest_id,
                    ],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                        ))
                    },
                )
                .unwrap()
        }

        #[tokio::test]
        async fn complete_publication_replays_exactly_and_rejects_changes() {
            let backend = create_test_backend();
            let manifest_url = "http://provider/complete.json";
            let (tenant, submission, lease) = claim(&backend, manifest_url).await;
            let output = publication_file(
                manifest_url,
                "output",
                Some("Patient"),
                0,
                "output/patient-0.ndjson",
                None,
            );
            let error = publication_file(
                manifest_url,
                "error",
                Some("OperationOutcome"),
                0,
                "error/outcome-0.ndjson",
                Some(json!({"error": 1})),
            );

            assert_eq!(
                backend
                    .publish_manifest_artifacts(
                        &lease,
                        &[output.clone(), error.clone()],
                        ManifestPublicationStatus::Completed,
                    )
                    .await
                    .unwrap(),
                ManifestPublicationResult::Published
            );
            let (
                status,
                published_token,
                publication_status,
                publication_error,
                publication_worker,
                worker,
            ) = publication_marker(&backend, &tenant, &submission, &lease.manifest_id);
            assert_eq!(status, "completed");
            assert_eq!(published_token, Some(lease.fencing_token as i64));
            assert_eq!(publication_status.as_deref(), Some("completed"));
            assert_eq!(publication_error, None);
            assert_eq!(
                publication_worker.as_deref(),
                Some(lease.worker_id.as_str())
            );
            assert_eq!(worker, None);
            assert_eq!(
                publication_row_count(&backend, &tenant, &submission, &lease.manifest_id),
                2
            );

            assert_eq!(
                backend
                    .publish_manifest_artifacts(
                        &lease,
                        &[error.clone(), output.clone()],
                        ManifestPublicationStatus::Completed,
                    )
                    .await
                    .unwrap(),
                ManifestPublicationResult::AlreadyPublished
            );

            let mut changed_payload = output.clone();
            changed_payload.file_path = "output/patient-changed.ndjson".to_string();
            assert!(matches!(
                backend
                    .publish_manifest_artifacts(
                        &lease,
                        &[changed_payload, error.clone()],
                        ManifestPublicationStatus::Completed,
                    )
                    .await,
                Err(LeaseError::Storage(_))
            ));
            let mut changed_status = error.clone();
            changed_status.count_severity = Some(json!({"error": 2}));
            assert!(matches!(
                backend
                    .publish_manifest_artifacts(
                        &lease,
                        &[output.clone(), changed_status],
                        ManifestPublicationStatus::Failed {
                            error_message: "changed".to_string(),
                        },
                    )
                    .await,
                Err(LeaseError::Storage(_))
            ));
            assert_eq!(
                publication_row_count(&backend, &tenant, &submission, &lease.manifest_id),
                2
            );
            let (status, _, publication_status, _, _, _) =
                publication_marker(&backend, &tenant, &submission, &lease.manifest_id);
            assert_eq!(status, "completed");
            assert_eq!(publication_status.as_deref(), Some("completed"));
        }

        #[tokio::test]
        async fn replaced_manifest_process_entries_does_not_revive_publication() {
            let backend = create_test_backend();
            let tenant = create_test_tenant();
            let submission = SubmissionId::generate("replacement-guard");
            let manifest_url = "http://provider/replacement-guard.json";
            backend
                .create_submission(&tenant, &submission, None)
                .await
                .unwrap();
            let manifest = backend
                .add_manifest(&tenant, &submission, Some(manifest_url), None)
                .await
                .unwrap();
            let lease = backend
                .claim_next_manifest(&WorkerId::new("publisher"), StdDuration::from_secs(60))
                .await
                .unwrap()
                .unwrap();
            backend
                .replace_manifest_by_url(&tenant, &submission, manifest_url)
                .await
                .unwrap();

            backend
                .process_entries(
                    &tenant,
                    &submission,
                    &manifest.manifest_id,
                    Vec::new(),
                    &BulkProcessingOptions::new(),
                )
                .await
                .unwrap();
            let manifest = backend
                .get_manifest(&tenant, &submission, &manifest.manifest_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                manifest.status,
                ManifestStatus::Replaced,
                "an empty ingest must not revive a replaced manifest"
            );
            assert!(
                matches!(
                    backend
                        .publish_manifest_artifacts(
                            &lease,
                            &[],
                            ManifestPublicationStatus::Completed,
                        )
                        .await,
                    Err(LeaseError::LeaseLost { .. })
                ),
                "the old lease must lose publication after replacement"
            );
        }

        #[tokio::test]
        async fn empty_failed_publication_replays_exactly_and_rejects_new_message() {
            let backend = create_test_backend();
            let manifest_url = "http://provider/empty.json";
            let (tenant, submission, lease) = claim(&backend, manifest_url).await;
            assert_eq!(
                backend
                    .publish_manifest_artifacts(
                        &lease,
                        &[],
                        ManifestPublicationStatus::Failed {
                            error_message: "remote manifest unavailable".to_string(),
                        },
                    )
                    .await
                    .unwrap(),
                ManifestPublicationResult::Published
            );
            let (
                status,
                published_token,
                publication_status,
                publication_error,
                publication_worker,
                _,
            ) = publication_marker(&backend, &tenant, &submission, &lease.manifest_id);
            assert_eq!(status, "failed");
            assert_eq!(published_token, Some(lease.fencing_token as i64));
            assert_eq!(publication_status.as_deref(), Some("failed"));
            assert_eq!(
                publication_error.as_deref(),
                Some("remote manifest unavailable")
            );
            assert_eq!(
                publication_worker.as_deref(),
                Some(lease.worker_id.as_str())
            );
            assert_eq!(
                publication_row_count(&backend, &tenant, &submission, &lease.manifest_id),
                0
            );

            assert_eq!(
                backend
                    .publish_manifest_artifacts(
                        &lease,
                        &[],
                        ManifestPublicationStatus::Failed {
                            error_message: "remote manifest unavailable".to_string(),
                        },
                    )
                    .await
                    .unwrap(),
                ManifestPublicationResult::AlreadyPublished
            );
            assert!(matches!(
                backend
                    .publish_manifest_artifacts(
                        &lease,
                        &[],
                        ManifestPublicationStatus::Failed {
                            error_message: "changed".to_string(),
                        },
                    )
                    .await,
                Err(LeaseError::Storage(_))
            ));
            let (status, _, publication_status, publication_error, _, _) =
                publication_marker(&backend, &tenant, &submission, &lease.manifest_id);
            assert_eq!(status, "failed");
            assert_eq!(publication_status.as_deref(), Some("failed"));
            assert_eq!(
                publication_error.as_deref(),
                Some("remote manifest unavailable")
            );
        }

        #[tokio::test]
        async fn stale_wrong_worker_and_replaced_leases_are_lost() {
            let backend = create_test_backend();
            let terminal = ManifestPublicationStatus::Completed;

            let stale_url = "http://provider/stale.json";
            let (_, _, stale) = claim(&backend, stale_url).await;
            backend
                .get_connection()
                .unwrap()
                .execute(
                    "UPDATE bulk_manifests SET lease_expiry = '1970-01-01T00:00:00Z'
                     WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3
                       AND manifest_id = ?4",
                    params![
                        create_test_tenant().tenant_id().as_str(),
                        stale.submission_id.submitter,
                        stale.submission_id.submission_id,
                        stale.manifest_id,
                    ],
                )
                .unwrap();
            let _fresh = backend
                .claim_next_manifest(&WorkerId::new("takeover"), StdDuration::from_secs(60))
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(
                backend
                    .publish_manifest_artifacts(&stale, &[], terminal.clone())
                    .await,
                Err(LeaseError::LeaseLost { .. })
            ));

            let wrong_url = "http://provider/wrong-worker.json";
            let (tenant, submission, lease) = claim(&backend, wrong_url).await;
            backend
                .get_connection()
                .unwrap()
                .execute(
                    "UPDATE bulk_manifests SET worker_id = 'interloper'
                     WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3
                       AND manifest_id = ?4",
                    params![
                        tenant.tenant_id().as_str(),
                        submission.submitter,
                        submission.submission_id,
                        lease.manifest_id,
                    ],
                )
                .unwrap();
            assert!(matches!(
                backend
                    .publish_manifest_artifacts(&lease, &[], terminal.clone())
                    .await,
                Err(LeaseError::LeaseLost { .. })
            ));

            let replaced_url = "http://provider/replaced.json";
            let (tenant, submission, lease) = claim(&backend, replaced_url).await;
            backend
                .get_connection()
                .unwrap()
                .execute(
                    "UPDATE bulk_manifests SET status = 'replaced'
                     WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3
                       AND manifest_id = ?4",
                    params![
                        tenant.tenant_id().as_str(),
                        submission.submitter,
                        submission.submission_id,
                        lease.manifest_id,
                    ],
                )
                .unwrap();
            assert!(matches!(
                backend
                    .publish_manifest_artifacts(&lease, &[], terminal)
                    .await,
                Err(LeaseError::LeaseLost { .. })
            ));
            assert_eq!(
                publication_row_count(&backend, &tenant, &submission, &lease.manifest_id),
                0
            );
        }

        #[tokio::test]
        async fn guard_change_after_insert_rolls_back_artifacts_and_marker() {
            let backend = create_test_backend();
            let manifest_url = "http://provider/injected.json";
            let (tenant, submission, lease) = claim(&backend, manifest_url).await;
            let file = publication_file(
                manifest_url,
                "output",
                Some("Patient"),
                0,
                "output/patient-0.ndjson",
                None,
            );
            backend
                .get_connection()
                .unwrap()
                .execute(
                    "CREATE TRIGGER publication_guard_change
                     AFTER INSERT ON bulk_submit_files
                     BEGIN
                       UPDATE bulk_manifests
                       SET worker_id = 'interloper', fencing_token = 999
                       WHERE tenant_id = NEW.tenant_id
                         AND submitter = NEW.submitter
                         AND submission_id = NEW.submission_id
                         AND manifest_id = NEW.manifest_id;
                     END",
                    [],
                )
                .unwrap();

            assert!(matches!(
                backend
                    .publish_manifest_artifacts(
                        &lease,
                        &[file],
                        ManifestPublicationStatus::Completed,
                    )
                    .await,
                Err(LeaseError::LeaseLost { .. })
            ));
            assert_eq!(
                publication_row_count(&backend, &tenant, &submission, &lease.manifest_id),
                0
            );
            let (
                status,
                published_token,
                publication_status,
                publication_error,
                publication_worker,
                worker,
            ) = publication_marker(&backend, &tenant, &submission, &lease.manifest_id);
            assert_eq!(status, "processing");
            assert_eq!(published_token, None);
            assert_eq!(publication_status, None);
            assert_eq!(publication_error, None);
            assert_eq!(publication_worker, None);
            assert_eq!(worker.as_deref(), Some(lease.worker_id.as_str()));
        }

        async fn stage_output(
            backend: &SqliteBackend,
            lease: &ManifestLease,
            manifest_url: &str,
            file_path: &str,
        ) {
            backend
                .record_submit_file(
                    lease,
                    &publication_file(manifest_url, "output", Some("Patient"), 0, file_path, None),
                )
                .await
                .unwrap();
        }

        fn visible_paths(rows: &[SubmitFileRow]) -> Vec<String> {
            rows.iter().map(|row| row.file_path.clone()).collect()
        }

        #[tokio::test]
        async fn visible_artifacts_are_scoped_by_manifest_tenant_and_marker() {
            let backend = create_test_backend();
            let first_tenant = TenantContext::new(
                TenantId::new("scope-tenant-one"),
                TenantPermissions::full_access(),
            );
            let second_tenant = TenantContext::new(
                TenantId::new("scope-tenant-two"),
                TenantPermissions::full_access(),
            );
            let submission = SubmissionId::new("scope-submitter", "shared-submission");
            let manifest_id = "shared-manifest-id";

            for tenant in [&first_tenant, &second_tenant] {
                backend
                    .create_submission(tenant, &submission, None)
                    .await
                    .unwrap();
                let manifest = backend
                    .add_manifest(
                        tenant,
                        &submission,
                        Some("http://provider/shared.json"),
                        None,
                    )
                    .await
                    .unwrap();
                backend
                    .get_connection()
                    .unwrap()
                    .execute(
                        "UPDATE bulk_manifests SET manifest_id = ?1, added_at = ?5
                         WHERE tenant_id = ?2 AND submitter = ?3 AND submission_id = ?4",
                        params![
                            manifest_id,
                            tenant.tenant_id().as_str(),
                            submission.submitter,
                            submission.submission_id,
                            if tenant.tenant_id() == first_tenant.tenant_id() {
                                "1970-01-01T00:00:00Z"
                            } else {
                                "2000-01-01T00:00:00Z"
                            }
                        ],
                    )
                    .unwrap();
                if tenant.tenant_id() == second_tenant.tenant_id() {
                    backend
                        .get_connection()
                        .unwrap()
                        .execute(
                            "UPDATE bulk_manifests SET added_at = '2000-01-01T00:00:00Z'
                             WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3",
                            params![
                                tenant.tenant_id().as_str(),
                                submission.submitter,
                                submission.submission_id
                            ],
                        )
                        .unwrap();
                }
                let _ = manifest;
            }

            let first = backend
                .claim_next_manifest(&WorkerId::new("scope-first"), StdDuration::from_secs(60))
                .await
                .unwrap()
                .unwrap();
            let second = backend
                .claim_next_manifest(&WorkerId::new("scope-second"), StdDuration::from_secs(60))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(first.manifest_id, manifest_id);
            assert_eq!(second.manifest_id, manifest_id);
            assert_eq!(first.fencing_token, second.fencing_token);

            stage_output(
                &backend,
                &first,
                "http://provider/shared.json",
                "tenant-one/output.ndjson",
            )
            .await;
            assert!(
                backend
                    .list_submit_files(&first_tenant, &first.submission_id)
                    .await
                    .unwrap()
                    .is_empty()
            );
            assert!(
                backend
                    .list_submit_files(&second_tenant, &second.submission_id)
                    .await
                    .unwrap()
                    .is_empty()
            );

            // A token without a complete publication marker is still invisible,
            // even when the row itself has the expected manifest and fence.
            stage_output(
                &backend,
                &second,
                "http://provider/shared.json",
                "tenant-two/output.ndjson",
            )
            .await;
            backend
                .get_connection()
                .unwrap()
                .execute(
                    "UPDATE bulk_manifests SET published_token = 1
                     WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3
                       AND manifest_id = ?4",
                    params![
                        second_tenant.tenant_id().as_str(),
                        second.submission_id.submitter,
                        second.submission_id.submission_id,
                        manifest_id
                    ],
                )
                .unwrap();
            assert!(
                backend
                    .list_submit_files(&second_tenant, &second.submission_id)
                    .await
                    .unwrap()
                    .is_empty()
            );
            backend
                .get_connection()
                .unwrap()
                .execute(
                    "UPDATE bulk_manifests SET published_token = NULL
                     WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3
                       AND manifest_id = ?4",
                    params![
                        second_tenant.tenant_id().as_str(),
                        second.submission_id.submitter,
                        second.submission_id.submission_id,
                        manifest_id
                    ],
                )
                .unwrap();

            assert_eq!(
                backend
                    .publish_manifest_artifacts(
                        &first,
                        &[publication_file(
                            "http://provider/shared.json",
                            "output",
                            Some("Patient"),
                            0,
                            "tenant-one/output.ndjson",
                            None,
                        )],
                        ManifestPublicationStatus::Completed,
                    )
                    .await
                    .unwrap(),
                ManifestPublicationResult::Published
            );
            assert_eq!(
                visible_paths(
                    &backend
                        .list_submit_files(&first_tenant, &first.submission_id)
                        .await
                        .unwrap()
                ),
                ["tenant-one/output.ndjson"]
            );
            assert!(
                backend
                    .list_submit_files(&second_tenant, &second.submission_id)
                    .await
                    .unwrap()
                    .is_empty()
            );

            assert_eq!(
                backend
                    .publish_manifest_artifacts(
                        &second,
                        &[publication_file(
                            "http://provider/shared.json",
                            "output",
                            Some("Patient"),
                            0,
                            "tenant-two/output.ndjson",
                            None,
                        )],
                        ManifestPublicationStatus::Completed,
                    )
                    .await
                    .unwrap(),
                ManifestPublicationResult::Published
            );
            assert_eq!(
                visible_paths(
                    &backend
                        .list_submit_files(&second_tenant, &second.submission_id)
                        .await
                        .unwrap()
                ),
                ["tenant-two/output.ndjson"]
            );
            assert_eq!(
                visible_paths(
                    &backend
                        .list_submit_files(&first_tenant, &first.submission_id)
                        .await
                        .unwrap()
                ),
                ["tenant-one/output.ndjson"]
            );
        }

        #[tokio::test]
        async fn new_same_manifest_generation_hides_old_but_preserves_rows() {
            let backend = create_test_backend();
            let tenant = create_test_tenant();
            let submission = SubmissionId::generate("generations");
            backend
                .create_submission(&tenant, &submission, None)
                .await
                .unwrap();
            let manifest_url = "http://provider/generation.json";
            backend
                .add_manifest(&tenant, &submission, Some(manifest_url), None)
                .await
                .unwrap();

            let old = backend
                .claim_next_manifest(&WorkerId::new("generation-old"), StdDuration::from_secs(60))
                .await
                .unwrap()
                .unwrap();
            stage_output(&backend, &old, manifest_url, "generation/old.ndjson").await;
            backend.finish_manifest(&old).await.unwrap();
            assert_eq!(
                visible_paths(
                    &backend
                        .list_submit_files(&tenant, &submission)
                        .await
                        .unwrap()
                ),
                ["generation/old.ndjson"]
            );

            // Simulate the same manifest becoming reclaimable while retaining
            // the token-one publication marker. The marker continues to select
            // generation one until generation two commits.
            backend
                .get_connection()
                .unwrap()
                .execute(
                    "UPDATE bulk_manifests SET status = 'pending', worker_id = NULL,
                            lease_expiry = NULL
                     WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3
                       AND manifest_id = ?4",
                    params![
                        tenant.tenant_id().as_str(),
                        submission.submitter,
                        submission.submission_id,
                        old.manifest_id
                    ],
                )
                .unwrap();
            let new = backend
                .claim_next_manifest(&WorkerId::new("generation-new"), StdDuration::from_secs(60))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(new.manifest_id, old.manifest_id);
            assert!(new.fencing_token > old.fencing_token);
            stage_output(&backend, &new, manifest_url, "generation/new.ndjson").await;
            assert_eq!(
                visible_paths(
                    &backend
                        .list_submit_files(&tenant, &submission)
                        .await
                        .unwrap()
                ),
                ["generation/old.ndjson"]
            );

            backend.finish_manifest(&new).await.unwrap();
            let rows = backend
                .list_submit_files(&tenant, &submission)
                .await
                .unwrap();
            assert_eq!(visible_paths(&rows), ["generation/new.ndjson"]);
            assert_eq!(
                publication_row_count(&backend, &tenant, &submission, &new.manifest_id),
                2
            );
        }

        #[tokio::test]
        async fn same_token_and_artifact_identity_are_independent_by_manifest() {
            let backend = create_test_backend();
            let tenant = create_test_tenant();
            let submission = SubmissionId::generate("independent");
            backend
                .create_submission(&tenant, &submission, None)
                .await
                .unwrap();
            let first_url = "http://provider/independent-one.json";
            let second_url = "http://provider/independent-two.json";
            backend
                .add_manifest(&tenant, &submission, Some(first_url), None)
                .await
                .unwrap();
            backend
                .add_manifest(&tenant, &submission, Some(second_url), None)
                .await
                .unwrap();

            let first = backend
                .claim_next_manifest(
                    &WorkerId::new("independent-one"),
                    StdDuration::from_secs(60),
                )
                .await
                .unwrap()
                .unwrap();
            stage_output(&backend, &first, first_url, "independent/first.ndjson").await;
            backend.finish_manifest(&first).await.unwrap();

            let second = backend
                .claim_next_manifest(
                    &WorkerId::new("independent-two"),
                    StdDuration::from_secs(60),
                )
                .await
                .unwrap()
                .unwrap();
            stage_output(&backend, &second, second_url, "independent/second.ndjson").await;
            assert_eq!(
                visible_paths(
                    &backend
                        .list_submit_files(&tenant, &submission)
                        .await
                        .unwrap()
                ),
                ["independent/first.ndjson"]
            );

            backend.finish_manifest(&second).await.unwrap();
            let rows = backend
                .list_submit_files(&tenant, &submission)
                .await
                .unwrap();
            assert_eq!(
                visible_paths(&rows),
                ["independent/first.ndjson", "independent/second.ndjson"]
            );
            // Publication is per manifest. The same lease identity is valid
            // independently under each manifest, and both published sets stay
            // visible to the consumer.
            assert_eq!(
                publication_row_count(&backend, &tenant, &submission, &first.manifest_id),
                1
            );
            assert_eq!(
                publication_row_count(&backend, &tenant, &submission, &second.manifest_id),
                1
            );
            assert!(rows.iter().all(|row| row.fencing_token == 1));
            assert!(
                rows.iter()
                    .all(|row| row.resource_type.as_deref() == Some("Patient")
                        && row.part_index == 0)
            );
        }

        #[tokio::test]
        async fn expired_lease_can_publish_when_not_reclaimed() {
            let backend = create_test_backend();
            let manifest_url = "http://provider/expired.json";
            let (tenant, submission, lease) = claim(&backend, manifest_url).await;
            stage_output(&backend, &lease, manifest_url, "expired/output.ndjson").await;
            backend
                .get_connection()
                .unwrap()
                .execute(
                    "UPDATE bulk_manifests SET lease_expiry = '1970-01-01T00:00:00Z'
                     WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3
                       AND manifest_id = ?4",
                    params![
                        tenant.tenant_id().as_str(),
                        submission.submitter,
                        submission.submission_id,
                        lease.manifest_id
                    ],
                )
                .unwrap();

            backend.finish_manifest(&lease).await.unwrap();
            assert_eq!(
                visible_paths(
                    &backend
                        .list_submit_files(&tenant, &submission)
                        .await
                        .unwrap()
                ),
                ["expired/output.ndjson"]
            );
        }

        #[tokio::test]
        async fn cleanup_blocks_exact_publication_replay() {
            let backend = create_test_backend();
            let manifest_url = "http://provider/cleanup-replay.json";
            let (tenant, submission, lease) = claim(&backend, manifest_url).await;
            stage_output(&backend, &lease, manifest_url, "cleanup/output.ndjson").await;
            backend.finish_manifest(&lease).await.unwrap();
            assert_eq!(
                publication_row_count(&backend, &tenant, &submission, &lease.manifest_id),
                1
            );

            backend
                .delete_submission_artifacts(&tenant, &submission)
                .await
                .unwrap();
            assert!(
                backend
                    .list_submit_files(&tenant, &submission)
                    .await
                    .unwrap()
                    .is_empty()
            );
            let (
                status,
                published_token,
                publication_status,
                publication_error,
                publication_worker,
                _,
            ) = publication_marker(&backend, &tenant, &submission, &lease.manifest_id);
            assert_eq!(status, "completed");
            assert_eq!(published_token, None);
            assert_eq!(publication_status, None);
            assert_eq!(publication_error, None);
            assert_eq!(publication_worker, None);

            assert!(matches!(
                backend.finish_manifest(&lease).await,
                Err(LeaseError::LeaseLost { .. })
            ));
            assert!(
                backend
                    .list_submit_files(&tenant, &submission)
                    .await
                    .unwrap()
                    .is_empty()
            );
        }

        #[tokio::test]
        async fn publication_busy_timeout_retry_and_concurrent_replay() {
            use rusqlite::Connection;
            use std::sync::mpsc::channel;

            use crate::backends::sqlite::SqliteBackendConfig;

            let dir = tempfile::tempdir().unwrap();
            let config = SqliteBackendConfig {
                max_connections: 2,
                busy_timeout_ms: 20,
                ..Default::default()
            };
            let backend =
                SqliteBackend::with_config(dir.path().join("publication-busy.db"), config).unwrap();
            backend.init_schema().unwrap();
            let manifest_url = "http://provider/busy-publication.json";
            let (tenant, submission, lease) = claim(&backend, manifest_url).await;
            let output = publication_file(
                manifest_url,
                "output",
                Some("Patient"),
                0,
                "output/patient-0.ndjson",
                None,
            );
            let error = publication_file(
                manifest_url,
                "error",
                Some("OperationOutcome"),
                0,
                "error/outcome-0.ndjson",
                Some(json!({"error": 1})),
            );
            let set = [output.clone(), error.clone()];

            let (held_tx, held_rx) = channel();
            let lock_path = dir.path().join("publication-busy.db");
            let lock = std::thread::spawn(move || {
                let conn = Connection::open(lock_path).unwrap();
                conn.execute_batch("BEGIN IMMEDIATE").unwrap();
                held_tx.send(()).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(150));
                conn.execute_batch("COMMIT").unwrap();
            });
            held_rx.recv().unwrap();

            let started = std::time::Instant::now();
            let (first, second) = tokio::join!(
                backend.publish_manifest_artifacts(
                    &lease,
                    &set,
                    ManifestPublicationStatus::Completed,
                ),
                backend.publish_manifest_artifacts(
                    &lease,
                    &set,
                    ManifestPublicationStatus::Completed,
                ),
            );
            let results = [first.unwrap(), second.unwrap()];
            assert!(started.elapsed() >= std::time::Duration::from_millis(50));
            assert_eq!(
                results
                    .iter()
                    .filter(|result| **result == ManifestPublicationResult::Published)
                    .count(),
                1
            );
            assert_eq!(
                results
                    .iter()
                    .filter(|result| **result == ManifestPublicationResult::AlreadyPublished)
                    .count(),
                1
            );
            lock.join().unwrap();
            let (
                status,
                published_token,
                publication_status,
                publication_error,
                publication_worker,
                _,
            ) = publication_marker(&backend, &tenant, &submission, &lease.manifest_id);
            assert_eq!(status, "completed");
            assert_eq!(published_token, Some(lease.fencing_token as i64));
            assert_eq!(publication_status.as_deref(), Some("completed"));
            assert_eq!(publication_error, None);
            assert_eq!(
                publication_worker.as_deref(),
                Some(lease.worker_id.as_str())
            );
            assert_eq!(
                publication_row_count(&backend, &tenant, &submission, &lease.manifest_id),
                2
            );
            assert_eq!(
                visible_paths(
                    &backend
                        .list_submit_files(&tenant, &submission)
                        .await
                        .unwrap()
                ),
                ["error/outcome-0.ndjson", "output/patient-0.ndjson"]
            );
        }

        #[tokio::test]
        async fn publication_cleanup_marker_fault_rolls_back_after_delete() {
            let backend = create_test_backend();
            let manifest_url = "http://provider/cleanup-fault.json";
            let (tenant, submission, lease) = claim(&backend, manifest_url).await;
            let output = publication_file(
                manifest_url,
                "output",
                Some("Patient"),
                0,
                "output/patient-0.ndjson",
                None,
            );
            let error = publication_file(
                manifest_url,
                "error",
                Some("OperationOutcome"),
                0,
                "error/outcome-0.ndjson",
                Some(json!({"error": 1})),
            );
            assert_eq!(
                backend
                    .publish_manifest_artifacts(
                        &lease,
                        &[output.clone(), error.clone()],
                        ManifestPublicationStatus::Completed,
                    )
                    .await
                    .unwrap(),
                ManifestPublicationResult::Published
            );
            let marker_before =
                publication_marker(&backend, &tenant, &submission, &lease.manifest_id);
            backend
                .get_connection()
                .unwrap()
                .execute(
                    "CREATE TRIGGER publication_cleanup_marker_fault
                     BEFORE UPDATE OF published_token ON bulk_manifests
                     WHEN (OLD.published_token IS NOT NULL AND NEW.published_token IS NULL)
                     BEGIN
                       SELECT RAISE(ABORT, 'cleanup marker fault');
                     END",
                    [],
                )
                .unwrap();

            let cleanup_error = backend
                .delete_submission_artifacts(&tenant, &submission)
                .await
                .unwrap_err();
            assert!(
                cleanup_error
                    .to_string()
                    .contains("clear publication markers"),
                "cleanup must fail while clearing the marker, got {cleanup_error}"
            );
            assert_eq!(
                publication_row_count(&backend, &tenant, &submission, &lease.manifest_id),
                2
            );
            let marker_after =
                publication_marker(&backend, &tenant, &submission, &lease.manifest_id);
            assert_eq!(marker_before, marker_after);
            assert_eq!(
                visible_paths(
                    &backend
                        .list_submit_files(&tenant, &submission)
                        .await
                        .unwrap()
                ),
                ["error/outcome-0.ndjson", "output/patient-0.ndjson"]
            );

            backend
                .get_connection()
                .unwrap()
                .execute("DROP TRIGGER publication_cleanup_marker_fault", [])
                .unwrap();
            backend
                .delete_submission_artifacts(&tenant, &submission)
                .await
                .unwrap();
            assert_eq!(
                publication_row_count(&backend, &tenant, &submission, &lease.manifest_id),
                0
            );
            assert!(
                backend
                    .list_submit_files(&tenant, &submission)
                    .await
                    .unwrap()
                    .is_empty()
            );
            assert!(matches!(
                backend
                    .publish_manifest_artifacts(
                        &lease,
                        &[output, error],
                        ManifestPublicationStatus::Completed,
                    )
                    .await,
                Err(LeaseError::LeaseLost { .. })
            ));
        }

        #[tokio::test]
        async fn replaced_manifest_cannot_preflight_or_revive_processing() {
            let backend = create_test_backend();
            let manifest_url = "http://provider/replaced-guard.json";
            let (tenant, submission, lease) = claim(&backend, manifest_url).await;
            backend
                .get_connection()
                .unwrap()
                .execute(
                    "UPDATE bulk_manifests SET status = 'replaced'
                     WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3
                       AND manifest_id = ?4",
                    params![
                        tenant.tenant_id().as_str(),
                        submission.submitter,
                        submission.submission_id,
                        lease.manifest_id
                    ],
                )
                .unwrap();

            assert!(matches!(
                backend.heartbeat(&lease).await,
                Err(LeaseError::LeaseLost { .. })
            ));
            assert!(matches!(
                backend.get_manifest_for_worker(&lease).await,
                Err(LeaseError::LeaseLost { .. })
            ));
            assert!(matches!(
                backend.mark_manifest_processing(&lease).await,
                Err(LeaseError::LeaseLost { .. })
            ));
            let (status, _, _, _, _, worker) =
                publication_marker(&backend, &tenant, &submission, &lease.manifest_id);
            assert_eq!(status, "replaced");
            assert_eq!(worker.as_deref(), Some(lease.worker_id.as_str()));
        }
    }

    /// See `claim_contract::unleased_processing_is_not_claimable` (#1530).
    #[tokio::test]
    async fn test_unleased_processing_manifest_is_not_claimable() {
        claim_contract::unleased_processing_is_not_claimable(
            &create_test_backend(),
            &create_test_tenant(),
        )
        .await;
    }

    /// See `claim_contract::a_tenant_with_work_in_flight_waits_behind_the_others`
    /// (#2760).
    #[tokio::test]
    async fn test_a_tenant_with_work_in_flight_waits_behind_the_others() {
        claim_contract::a_tenant_with_work_in_flight_waits_behind_the_others(
            &create_test_backend(),
            &create_test_tenant(),
            &TenantContext::new(
                TenantId::new("claim-fairness-other"),
                TenantPermissions::full_access(),
            ),
        )
        .await;
    }

    #[tokio::test]
    async fn bulk_submit_worker_exact_artifacts_across_pages() {
        consumer_contract::worker_receipts(
            std::sync::Arc::new(create_test_backend()),
            &create_test_tenant(),
        )
        .await;
    }

    #[tokio::test]
    async fn bulk_submit_composite_deduplicates_all_pages_on_finish_and_failure() {
        for (fail, secondary_failure) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            consumer_contract::composite_receipts(
                std::sync::Arc::new(create_test_backend()),
                &create_test_tenant(),
                crate::core::BackendKind::Sqlite,
                fail,
                secondary_failure,
            )
            .await;
        }
    }

    #[async_trait]
    impl paging_contract::ReceiptFixture for SqliteBackend {
        async fn seed_receipts(
            &self,
            tenant: &TenantContext,
            submission: &SubmissionId,
            manifest: &str,
            rows: &[paging_contract::ReceiptRow],
        ) {
            let conn = self.get_connection().unwrap();
            let tid = tenant.tenant_id().as_str();
            conn.execute("INSERT OR IGNORE INTO bulk_submissions (tenant_id,submitter,submission_id,status,created_at,updated_at) VALUES (?1,?2,?3,'complete',datetime('now'),datetime('now'))", params![tid, submission.submitter, submission.submission_id]).unwrap();
            conn.execute("INSERT OR IGNORE INTO bulk_manifests (tenant_id,submitter,submission_id,manifest_id,status,added_at) VALUES (?1,?2,?3,?4,'completed',datetime('now'))", params![tid, submission.submitter, submission.submission_id, manifest]).unwrap();
            for row in rows {
                conn.execute("INSERT INTO bulk_entry_results (tenant_id,submitter,submission_id,manifest_id,file_url,line_number,resource_type,resource_id,outcome) VALUES (?1,?2,?3,?4,?5,?6,'Patient',?7,?8)", params![tid, submission.submitter, submission.submission_id, manifest, row.file, row.line, row.id, row.outcome]).unwrap();
            }
        }
    }

    #[tokio::test]
    async fn bulk_submit_exact_keyset_pages() {
        paging_contract::exact_keyset_pages(
            &create_test_backend(),
            &create_test_tenant(),
            i64::MAX,
        )
        .await;
    }

    #[tokio::test]
    async fn bulk_submit_corrupt_receipt_is_an_error_not_a_short_page() {
        use paging_contract::ReceiptFixture;
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        let sub = SubmissionId::generate("corrupt-receipt");
        backend
            .seed_receipts(
                &tenant,
                &sub,
                "manifest",
                &[paging_contract::ReceiptRow {
                    file: String::new(),
                    line: 0,
                    id: "p".to_string(),
                    outcome: "processing-error",
                }],
            )
            .await;
        backend
            .get_connection()
            .unwrap()
            .execute(
                "UPDATE bulk_entry_results SET operation_outcome = ?1",
                params![b"not-json".to_vec()],
            )
            .unwrap();
        assert!(
            backend
                .get_entry_results_page(&tenant, &sub, "manifest", None, 10, None)
                .await
                .is_err()
        );
        backend.get_connection().unwrap().execute("UPDATE bulk_entry_results SET operation_outcome = NULL, line_number = 'not-a-number'", []).unwrap();
        assert!(
            backend
                .get_entry_results_page(&tenant, &sub, "manifest", None, 10, None)
                .await
                .is_err()
        );
    }

    fn create_test_backend() -> SqliteBackend {
        let backend = SqliteBackend::in_memory().unwrap();
        backend.init_schema().unwrap();
        backend
    }

    fn create_test_tenant() -> TenantContext {
        TenantContext::new(
            TenantId::new("test-tenant"),
            TenantPermissions::full_access(),
        )
    }

    /// #815 review: the batch-transaction write path must index exactly like
    /// the direct path — FTS content for `_text`/`_content`, contained
    /// resources for `_contained` — and the rollback record plus per-line
    /// receipt must be committed by the same transaction as the resource.
    #[tokio::test]
    async fn ingested_entries_index_like_direct_writes_and_commit_their_bookkeeping() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        let sub_id = SubmissionId::generate("test-system");
        backend
            .create_submission(&tenant, &sub_id, None)
            .await
            .unwrap();
        let manifest = backend
            .add_manifest(&tenant, &sub_id, Some("https://x/manifest.json"), None)
            .await
            .unwrap();

        let entry = NdjsonEntry::parse(
            1,
            r#"{"resourceType":"Patient","id":"fts-1","name":[{"family":"Ftsable","given":["Search"]}],"contained":[{"resourceType":"Organization","id":"org1","name":"Contained Org"}]}"#,
        )
        .unwrap();
        let results = backend
            .process_entries(
                &tenant,
                &sub_id,
                &manifest.manifest_id,
                vec![entry],
                &BulkProcessingOptions::new().with_file_url("https://x/f.ndjson"),
            )
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert!(results[0].is_success());

        let conn = backend.get_connection().unwrap();
        let fts_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM resource_fts WHERE tenant_id = ?1 AND resource_id = 'fts-1'",
                [tenant.tenant_id().as_str()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(fts_rows, 1, "_text/_content index row written");

        let contained_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM search_index
                 WHERE tenant_id = ?1 AND resource_id = 'fts-1' AND is_contained = 1",
                [tenant.tenant_id().as_str()],
                |row| row.get(0),
            )
            .unwrap();
        assert!(contained_rows > 0, "_contained index rows written");

        let change_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM bulk_submission_changes WHERE tenant_id = ?1",
                [tenant.tenant_id().as_str()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(change_rows, 1, "rollback record committed with the write");

        let receipt_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM bulk_entry_results WHERE tenant_id = ?1",
                [tenant.tenant_id().as_str()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(receipt_rows, 1, "per-line receipt committed with the write");
    }

    #[tokio::test]
    async fn test_create_submission() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        let sub_id = SubmissionId::generate("test-system");
        let summary = backend
            .create_submission(&tenant, &sub_id, None)
            .await
            .unwrap();

        assert_eq!(summary.status, SubmissionStatus::InProgress);
        assert_eq!(summary.manifest_count, 0);
    }

    /// The status-only read (an override since #998, a trait default before)
    /// reports found, missing and corrupt rows exactly as the full getter does.
    #[tokio::test]
    async fn test_get_submission_status_preserves_results() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        let present = SubmissionId::generate("status-default");

        backend
            .create_submission(&tenant, &present, None)
            .await
            .unwrap();
        assert_eq!(
            backend
                .get_submission_status(&tenant, &present)
                .await
                .unwrap(),
            Some(SubmissionStatus::InProgress)
        );

        let missing = SubmissionId::generate("status-default");
        assert_eq!(
            backend
                .get_submission_status(&tenant, &missing)
                .await
                .unwrap(),
            None
        );

        backend
            .get_connection()
            .unwrap()
            .execute(
                "UPDATE bulk_submissions SET status = 'invalid-status'
                 WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3",
                params![
                    tenant.tenant_id().as_str(),
                    &present.submitter,
                    &present.submission_id
                ],
            )
            .unwrap();
        let error = backend
            .get_submission_status(&tenant, &present)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("Invalid status: invalid-status"),
            "the status read must report a corrupt row the way get_submission does: {error}"
        );
    }

    #[tokio::test]
    async fn test_duplicate_submission() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        let sub_id = SubmissionId::new("test-system", "sub-123");
        backend
            .create_submission(&tenant, &sub_id, None)
            .await
            .unwrap();

        let result = backend.create_submission(&tenant, &sub_id, None).await;
        assert!(matches!(
            result,
            Err(StorageError::BulkSubmit(
                BulkSubmitError::DuplicateSubmission { .. }
            ))
        ));
    }

    #[tokio::test]
    async fn test_add_manifest() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        let sub_id = SubmissionId::generate("test-system");
        backend
            .create_submission(&tenant, &sub_id, None)
            .await
            .unwrap();

        let manifest = backend
            .add_manifest(
                &tenant,
                &sub_id,
                Some("http://example.com/data.ndjson"),
                None,
            )
            .await
            .unwrap();

        assert_eq!(manifest.status, ManifestStatus::Pending);
        assert_eq!(
            manifest.manifest_url,
            Some("http://example.com/data.ndjson".to_string())
        );
    }

    #[tokio::test]
    async fn test_process_entries() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        let sub_id = SubmissionId::generate("test-system");
        backend
            .create_submission(&tenant, &sub_id, None)
            .await
            .unwrap();

        let manifest = backend
            .add_manifest(&tenant, &sub_id, None, None)
            .await
            .unwrap();

        let entries = vec![
            NdjsonEntry::new(
                1,
                "Patient",
                json!({"resourceType": "Patient", "name": [{"family": "Test1"}]}),
            ),
            NdjsonEntry::new(
                2,
                "Patient",
                json!({"resourceType": "Patient", "name": [{"family": "Test2"}]}),
            ),
        ];

        let options = BulkProcessingOptions::new();
        let results = backend
            .process_entries(&tenant, &sub_id, &manifest.manifest_id, entries, &options)
            .await
            .unwrap();

        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|r| r.is_success()));
        assert!(results.iter().all(|r| r.created));
    }

    /// The per-line receipt is written with a plain INSERT and falls back to
    /// `INSERT OR REPLACE` only when the row already exists (the conflict
    /// form made FTS5 flush a segment per resource, #947). A re-fetched file
    /// replaying its lines must still overwrite its own earlier receipts
    /// instead of colliding with or duplicating them (#457).
    #[tokio::test]
    async fn replayed_lines_overwrite_their_own_receipts() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        let sub_id = SubmissionId::generate("test-system");
        backend
            .create_submission(&tenant, &sub_id, None)
            .await
            .unwrap();
        let manifest = backend
            .add_manifest(&tenant, &sub_id, None, None)
            .await
            .unwrap();
        let entries = || -> Vec<NdjsonEntry> {
            (1..=3)
                .map(|i| {
                    NdjsonEntry::new(
                        i,
                        "Patient",
                        json!({"resourceType": "Patient", "id": format!("p{i}")}),
                    )
                })
                .collect()
        };
        let options = BulkProcessingOptions::new()
            .with_file_url("file:///a.ndjson")
            .with_allow_updates(false);
        let first = backend
            .process_entries(&tenant, &sub_id, &manifest.manifest_id, entries(), &options)
            .await
            .unwrap();
        assert!(
            first.iter().all(|r| r.is_success() && r.created),
            "{first:?}"
        );

        // The replay: the same file, the same line numbers, another outcome.
        let second = backend
            .process_entries(&tenant, &sub_id, &manifest.manifest_id, entries(), &options)
            .await
            .unwrap();
        assert!(
            second
                .iter()
                .all(|r| r.outcome == crate::core::BulkEntryOutcome::Skipped),
            "{second:?}"
        );

        let conn = backend.get_connection().unwrap();
        let receipts: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM bulk_entry_results WHERE tenant_id = ?1",
                [tenant.tenant_id().as_str()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            receipts, 3,
            "a replayed line overwrites its receipt, it does not add one"
        );
        let outcomes: Vec<String> = conn
            .prepare(
                "SELECT outcome FROM bulk_entry_results WHERE tenant_id = ?1 ORDER BY line_number",
            )
            .unwrap()
            .query_map([tenant.tenant_id().as_str()], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            outcomes,
            vec!["skipped"; 3],
            "the replay's receipt is the one stored"
        );
    }

    /// One existence probe per batch instead of two per entry: the ids the
    /// probe finds, and the ids the batch itself writes, take the unchanged
    /// read-then-update-or-create path; everything else is a fresh create
    /// with the per-row probes skipped. Every observable outcome — receipts,
    /// stored versions, rollback records — must be what the per-entry probes
    /// produced.
    #[tokio::test]
    async fn batch_existence_probe_keeps_the_per_entry_outcomes() {
        use crate::core::ResourceStorage;

        let backend = create_test_backend();
        let tenant = create_test_tenant();
        let sub_id = SubmissionId::generate("test-system");
        backend
            .create_submission(&tenant, &sub_id, None)
            .await
            .unwrap();
        let manifest = backend
            .add_manifest(&tenant, &sub_id, None, None)
            .await
            .unwrap();

        // Stored before the batch: `live` as-is, `gone` soft-deleted.
        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": "live", "active": false}),
                FhirVersion::default_enabled(),
            )
            .await
            .unwrap();
        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": "gone"}),
                FhirVersion::default_enabled(),
            )
            .await
            .unwrap();
        backend.delete(&tenant, "Patient", "gone").await.unwrap();

        let entries = vec![
            // 1-2: a fresh id twice in one batch — a create, then an update.
            NdjsonEntry::new(
                1,
                "Patient",
                json!({"resourceType": "Patient", "id": "twice", "active": true}),
            ),
            NdjsonEntry::new(
                2,
                "Patient",
                json!({"resourceType": "Patient", "id": "twice", "active": false}),
            ),
            // 3: a stored id — an update.
            NdjsonEntry::new(
                3,
                "Patient",
                json!({"resourceType": "Patient", "id": "live", "active": true}),
            ),
            // 4: a soft-deleted id — the create collides, as it always has.
            NdjsonEntry::new(
                4,
                "Patient",
                json!({"resourceType": "Patient", "id": "gone"}),
            ),
            // 5: the same id value under another type — its own fresh create.
            NdjsonEntry::new(
                5,
                "Observation",
                json!({"resourceType": "Observation", "id": "live", "status": "final"}),
            ),
            // 6: no id — the create generates one.
            NdjsonEntry::new(6, "Patient", json!({"resourceType": "Patient"})),
        ];
        let options = BulkProcessingOptions::new()
            .with_allow_updates(true)
            .with_continue_on_error(true);
        let results = backend
            .process_entries(&tenant, &sub_id, &manifest.manifest_id, entries, &options)
            .await
            .unwrap();
        assert_eq!(results.len(), 6);
        assert!(
            results[0].is_success() && results[0].created,
            "{:?}",
            results[0]
        );
        assert!(
            results[1].is_success() && !results[1].created,
            "{:?}",
            results[1]
        );
        assert!(
            results[2].is_success() && !results[2].created,
            "{:?}",
            results[2]
        );
        assert!(results[3].is_error(), "{:?}", results[3]);
        let diagnostics = results[3]
            .operation_outcome
            .as_ref()
            .map(|o| o.to_string())
            .unwrap_or_default();
        assert!(diagnostics.contains("already exists"), "{diagnostics}");
        assert!(
            results[4].is_success() && results[4].created,
            "{:?}",
            results[4]
        );
        assert!(
            results[5].is_success() && results[5].created,
            "{:?}",
            results[5]
        );

        let twice = backend
            .read(&tenant, "Patient", "twice")
            .await
            .unwrap()
            .expect("created in the batch");
        assert_eq!(twice.version_id(), "2");
        assert_eq!(twice.content()["active"], json!(false));
        let live = backend
            .read(&tenant, "Patient", "live")
            .await
            .unwrap()
            .expect("updated in the batch");
        assert_eq!(live.version_id(), "2");
        assert_eq!(live.content()["active"], json!(true));
        // The soft-deleted id stays deleted: the batch's create was refused.
        assert!(matches!(
            backend.read(&tenant, "Patient", "gone").await,
            Err(StorageError::Resource(
                crate::error::ResourceError::Gone { .. }
            ))
        ));
        assert!(
            backend
                .read(&tenant, "Observation", "live")
                .await
                .unwrap()
                .is_some()
        );

        // Rollback records: one per mutation; the updates name the version
        // they replaced.
        let conn = backend.get_connection().unwrap();
        let count = |sql: &str| -> i64 {
            conn.query_row(sql, [tenant.tenant_id().as_str()], |row| row.get(0))
                .unwrap()
        };
        assert_eq!(
            count("SELECT COUNT(*) FROM bulk_submission_changes WHERE tenant_id = ?1"),
            5
        );
        assert_eq!(
            count(
                "SELECT COUNT(*) FROM bulk_submission_changes
                 WHERE tenant_id = ?1 AND change_type = 'create' AND previous_version IS NULL"
            ),
            3
        );
        assert_eq!(
            count(
                "SELECT COUNT(*) FROM bulk_submission_changes
                 WHERE tenant_id = ?1 AND change_type = 'update'
                   AND previous_version = '1' AND new_version = '2'"
            ),
            2
        );
        assert_eq!(
            count("SELECT COUNT(*) FROM bulk_entry_results WHERE tenant_id = ?1"),
            6
        );

        // With updates disallowed a stored id is skipped and a fresh one
        // still created — the probe only decides which path runs.
        let results = backend
            .process_entries(
                &tenant,
                &sub_id,
                &manifest.manifest_id,
                vec![
                    NdjsonEntry::new(
                        7,
                        "Patient",
                        json!({"resourceType": "Patient", "id": "live", "active": false}),
                    ),
                    NdjsonEntry::new(
                        8,
                        "Patient",
                        json!({"resourceType": "Patient", "id": "new"}),
                    ),
                ],
                &BulkProcessingOptions::new().with_allow_updates(false),
            )
            .await
            .unwrap();
        assert_eq!(results[0].outcome, crate::core::BulkEntryOutcome::Skipped);
        assert!(results[1].is_success() && results[1].created);
        assert_eq!(
            backend
                .read(&tenant, "Patient", "live")
                .await
                .unwrap()
                .unwrap()
                .version_id(),
            "2",
            "a skipped entry writes nothing"
        );
    }

    /// #457: a manifest with several output files restarts line numbers in
    /// each file, so the stored entry-result key must include the file — the
    /// old key collided on every file after the first.
    /// #947: the manifest's status, its entry counters and the submission's
    /// timestamp used to be three autocommit statements around the batch —
    /// three extra write-lock acquisitions and fsyncs per batch, and a window
    /// where the entries were durable but the counts describing them were not.
    /// They now ride the batch transaction, and must still land.
    #[tokio::test]
    async fn batch_bookkeeping_lands_with_the_entries_it_describes() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        let sub_id = SubmissionId::generate("test-system");
        backend
            .create_submission(&tenant, &sub_id, None)
            .await
            .unwrap();
        let manifest = backend
            .add_manifest(&tenant, &sub_id, None, None)
            .await
            .unwrap();

        let entries = (1..=3)
            .map(|i| {
                NdjsonEntry::new(
                    i,
                    "Patient",
                    json!({"resourceType": "Patient", "id": format!("p{i}")}),
                )
            })
            .collect();
        backend
            .process_entries(
                &tenant,
                &sub_id,
                &manifest.manifest_id,
                entries,
                &BulkProcessingOptions::new(),
            )
            .await
            .unwrap();

        let stored = backend
            .get_manifest(&tenant, &sub_id, &manifest.manifest_id)
            .await
            .unwrap()
            .expect("manifest");
        assert_eq!(stored.status, ManifestStatus::Processing);
        assert_eq!(stored.total_entries, 3);
        assert_eq!(stored.processed_entries, 3);
        assert_eq!(stored.failed_entries, 0);

        // And the resources really are there — the counters describe committed work.
        let counts = backend
            .get_entry_counts(&tenant, &sub_id, &manifest.manifest_id)
            .await
            .unwrap();
        assert_eq!(counts.total, 3);
        assert_eq!(counts.success, 3);
    }

    #[tokio::test]
    async fn test_process_entries_from_multiple_files_do_not_collide() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        let sub_id = SubmissionId::generate("test-system");
        backend
            .create_submission(&tenant, &sub_id, None)
            .await
            .unwrap();
        let manifest = backend
            .add_manifest(&tenant, &sub_id, None, None)
            .await
            .unwrap();

        for (file, family) in [
            ("http://provider/Patient.ndjson", "FromPatients"),
            ("http://provider/Practitioner.ndjson", "FromPractitioners"),
        ] {
            // Both files start at line 1 — the collision of the old key.
            let entries = vec![NdjsonEntry::new(
                1,
                "Patient",
                json!({"resourceType": "Patient", "name": [{"family": family}]}),
            )];
            let options = BulkProcessingOptions::new().with_file_url(file);
            let results = backend
                .process_entries(&tenant, &sub_id, &manifest.manifest_id, entries, &options)
                .await
                .unwrap_or_else(|e| panic!("file {file} must ingest: {e}"));
            assert!(results.iter().all(|r| r.is_success()), "{file}");
        }

        let counts = backend
            .get_entry_counts(&tenant, &sub_id, &manifest.manifest_id)
            .await
            .unwrap();
        assert_eq!(counts.success, 2, "one stored entry result per file");
    }

    #[tokio::test]
    async fn test_complete_submission() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        let sub_id = SubmissionId::generate("test-system");
        backend
            .create_submission(&tenant, &sub_id, None)
            .await
            .unwrap();

        backend.complete_submission(&tenant, &sub_id).await.unwrap();
        let summary = backend
            .get_submission(&tenant, &sub_id)
            .await
            .unwrap()
            .expect("the completed submission still exists");
        assert_eq!(summary.status, SubmissionStatus::Complete);
        assert!(summary.completed_at.is_some());
    }

    #[tokio::test]
    async fn test_abort_submission() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        let sub_id = SubmissionId::generate("test-system");
        backend
            .create_submission(&tenant, &sub_id, None)
            .await
            .unwrap();

        backend
            .add_manifest(&tenant, &sub_id, None, None)
            .await
            .unwrap();

        let cancelled = backend
            .abort_submission(&tenant, &sub_id, "test abort")
            .await
            .unwrap();
        assert_eq!(cancelled, 1);

        let summary = backend
            .get_submission(&tenant, &sub_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(summary.status, SubmissionStatus::Aborted);
    }

    #[tokio::test]
    async fn test_rollback_create() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        let sub_id = SubmissionId::generate("test-system");
        backend
            .create_submission(&tenant, &sub_id, None)
            .await
            .unwrap();

        let manifest = backend
            .add_manifest(&tenant, &sub_id, None, None)
            .await
            .unwrap();

        let entries = vec![NdjsonEntry::new(
            1,
            "Patient",
            json!({"resourceType": "Patient", "id": "rollback-test", "name": [{"family": "Test"}]}),
        )];

        let options = BulkProcessingOptions::new();
        let _results = backend
            .process_entries(&tenant, &sub_id, &manifest.manifest_id, entries, &options)
            .await
            .unwrap();

        // Verify resource was created
        let patient = backend
            .read(&tenant, "Patient", "rollback-test")
            .await
            .unwrap();
        assert!(patient.is_some());

        // Rollback
        let changes = backend.list_changes(&tenant, &sub_id, 10, 0).await.unwrap();
        assert_eq!(changes.len(), 1);

        let rolled_back = backend
            .rollback_change(&tenant, &sub_id, &changes[0])
            .await
            .unwrap();
        assert!(rolled_back);

        // Verify resource was deleted
        let patient = backend.read(&tenant, "Patient", "rollback-test").await;
        assert!(patient.is_err()); // Should be Gone
    }

    #[tokio::test]
    async fn test_entry_counts() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        let sub_id = SubmissionId::generate("test-system");
        backend
            .create_submission(&tenant, &sub_id, None)
            .await
            .unwrap();

        let manifest = backend
            .add_manifest(&tenant, &sub_id, None, None)
            .await
            .unwrap();

        let entries = vec![
            NdjsonEntry::new(
                1,
                "Patient",
                json!({"resourceType": "Patient", "name": [{"family": "Test1"}]}),
            ),
            NdjsonEntry::new(
                2,
                "Patient",
                json!({"resourceType": "Patient", "name": [{"family": "Test2"}]}),
            ),
        ];

        let options = BulkProcessingOptions::new();
        backend
            .process_entries(&tenant, &sub_id, &manifest.manifest_id, entries, &options)
            .await
            .unwrap();

        let counts = backend
            .get_entry_counts(&tenant, &sub_id, &manifest.manifest_id)
            .await
            .unwrap();

        assert_eq!(counts.total, 2);
        assert_eq!(counts.success, 2);
        assert_eq!(counts.error_count(), 0);
    }

    async fn seed_claimable(backend: &SqliteBackend, tenant: &TenantContext) -> SubmissionId {
        let sub_id = SubmissionId::generate("worker-system");
        backend
            .create_submission(tenant, &sub_id, None)
            .await
            .unwrap();
        backend
            .add_manifest(
                tenant,
                &sub_id,
                Some("http://example.com/manifest.json"),
                None,
            )
            .await
            .unwrap();
        sub_id
    }

    /// #1125: the marker that says a manifest still owes a search-index
    /// rebuild lives on the manifest row, so a restart can find the work the
    /// in-process job map lost. It is set while the rebuild is outstanding,
    /// listed with the types the manifest actually ingested, and cleared when
    /// the rebuild has run.
    #[tokio::test]
    async fn manifest_index_pending_survives_and_lists_the_ingested_types() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        let sub_id = seed_claimable(&backend, &tenant).await;
        let lease = backend
            .claim_next_manifest(&WorkerId::new("w1"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .expect("a manifest should be claimable");

        assert!(
            backend
                .list_manifests_awaiting_reindex(10)
                .await
                .unwrap()
                .is_empty(),
            "nothing owes a rebuild before one is deferred"
        );

        {
            let conn = backend.get_connection().unwrap();
            for (line, resource_type, id) in [
                (1, "Patient", "p1"),
                (2, "Provenance", "v1"),
                (3, "Patient", "p2"),
            ] {
                conn.execute(
                    "INSERT INTO bulk_entry_results (tenant_id,submitter,submission_id,manifest_id,file_url,line_number,resource_type,resource_id,outcome)
                     VALUES (?1,?2,?3,?4,'http://example.com/a.ndjson',?5,?6,?7,'created')",
                    params![
                        tenant.tenant_id().as_str(),
                        sub_id.submitter,
                        sub_id.submission_id,
                        lease.manifest_id,
                        line,
                        resource_type,
                        id
                    ],
                )
                .unwrap();
            }
        }
        backend
            .mark_manifest_index_pending(&lease, &[])
            .await
            .unwrap();

        let pending = backend.list_manifests_awaiting_reindex(10).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].manifest_id, lease.manifest_id);
        assert_eq!(pending[0].submission, sub_id);
        assert_eq!(pending[0].tenant.tenant_id(), tenant.tenant_id());
        assert_eq!(
            pending[0].resource_types,
            vec!["Patient".to_string(), "Provenance".to_string()],
            "the types come from what the manifest ingested"
        );
        // The resume scopes its rebuild by the manifest's registration time
        // (#945 L3), so the listing carries it.
        let manifest = backend
            .get_manifest(&tenant, &sub_id, &lease.manifest_id)
            .await
            .unwrap()
            .expect("the manifest row");
        assert_eq!(pending[0].added_at, Some(manifest.added_at));

        // A receipt that cannot be read is an error, not a manifest without types,
        // whose marker the next start would clear (#4342).
        let set_type = |value: &str| {
            backend
                .get_connection()
                .unwrap()
                .execute(
                    &format!(
                        "UPDATE bulk_entry_results SET resource_type = {value} WHERE line_number = 2"
                    ),
                    [],
                )
                .unwrap();
        };
        set_type("x'ff'");
        assert!(backend.list_manifests_awaiting_reindex(10).await.is_err());
        set_type("'Provenance'");

        backend
            .clear_manifest_index_pending(&tenant, &lease.manifest_id)
            .await
            .unwrap();
        assert!(
            backend
                .list_manifests_awaiting_reindex(10)
                .await
                .unwrap()
                .is_empty(),
            "a finished rebuild leaves nothing to resume"
        );
    }

    fn synchronous(conn: &rusqlite::Connection) -> i64 {
        conn.query_row("PRAGMA synchronous", [], |row| row.get(0))
            .unwrap()
    }

    /// #4342: on a WAL database the marker is cleared at `synchronous = FULL`,
    /// so a power failure cannot take the clear back, and the pooled
    /// connection returns to `NORMAL`.
    #[tokio::test]
    async fn the_marker_is_cleared_at_full_and_the_connection_returns_to_normal() {
        let dir = tempfile::tempdir().unwrap();
        let backend = SqliteBackend::with_config(
            dir.path().join("marker.db"),
            // One connection, so the check below sees the one the clear used.
            crate::backends::sqlite::SqliteBackendConfig {
                max_connections: 1,
                min_connections: 1,
                ..Default::default()
            },
        )
        .unwrap();
        backend.init_schema().unwrap();
        let tenant = create_test_tenant();
        seed_claimable(&backend, &tenant).await;
        let lease = backend
            .claim_next_manifest(&WorkerId::new("w1"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .expect("a manifest should be claimable");
        backend
            .mark_manifest_index_pending(&lease, &[])
            .await
            .unwrap();
        // Records the level in force while the clear runs.
        backend
            .get_connection()
            .unwrap()
            .execute_batch(
                "CREATE TABLE seen (level INTEGER);
                 CREATE TRIGGER see_level AFTER UPDATE OF index_pending ON bulk_manifests
                 BEGIN
                     INSERT INTO seen SELECT synchronous FROM pragma_synchronous;
                 END;",
            )
            .unwrap();

        backend
            .clear_manifest_index_pending(&tenant, &lease.manifest_id)
            .await
            .unwrap();

        let conn = backend.get_connection().unwrap();
        let seen: i64 = conn
            .query_row("SELECT level FROM seen", [], |row| row.get(0))
            .unwrap();
        assert_eq!(seen, SYNCHRONOUS_FULL);
        assert_eq!(synchronous(&conn), 1, "the pooled connection is at NORMAL");
    }

    #[test]
    fn the_synchronous_guard_restores_the_level_it_found() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        for (level, raised) in [(0, 2), (1, 2), (2, 2), (3, 3)] {
            conn.execute_batch(&format!("PRAGMA synchronous = {level};"))
                .unwrap();
            let guard = SynchronousGuard::full(&conn).unwrap();
            assert_eq!(synchronous(&conn), raised);
            drop(guard);
            assert_eq!(synchronous(&conn), level);
        }
    }

    fn checkpoint(run_id: &str, manifest_id: &str) -> ReindexCheckpoint {
        use crate::search::reindex_checkpoint::CheckpointScope;
        ReindexCheckpoint {
            run_id: run_id.to_string(),
            scope: CheckpointScope::new(
                ["Patient".to_string()],
                Some(Utc::now()),
                [manifest_id.to_string()].into(),
                "fingerprint".to_string(),
                vec![vec![1, 2]],
            ),
            progress: progress("c|0", 0),
        }
    }

    fn progress(cursor: &str, processed: u64) -> CheckpointProgress {
        use crate::search::reindex_checkpoint::{CheckpointWalk, StreamCheckpoint};
        CheckpointProgress {
            streams: vec![StreamCheckpoint {
                cursor: Some(cursor.to_string()),
                processed,
                ..StreamCheckpoint::new("Patient", 0, CheckpointWalk::Whole)
            }],
            ..Default::default()
        }
    }

    /// #4342: a checkpoint comes back as stored, and only the run that owns it
    /// can move or delete it. A save never brings a deleted one back.
    #[tokio::test]
    async fn a_reindex_checkpoint_round_trips_and_is_fenced_by_its_run() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        let other = TenantContext::new(TenantId::new("other"), TenantPermissions::full_access());
        let later = progress("c|9", 9);

        assert_eq!(
            backend.load_reindex_checkpoint(&tenant).await.unwrap(),
            None
        );
        assert!(
            !backend
                .save_reindex_checkpoint(&tenant, "run-1", &later)
                .await
                .unwrap(),
            "a save must not insert"
        );
        assert_eq!(
            backend.load_reindex_checkpoint(&tenant).await.unwrap(),
            None
        );

        let mut stored = checkpoint("run-1", "m-1");
        assert!(
            backend
                .begin_reindex_checkpoint(&tenant, &stored, None)
                .await
                .unwrap()
        );
        assert!(
            backend
                .save_reindex_checkpoint(&tenant, "run-1", &later)
                .await
                .unwrap()
        );
        stored.progress = later.clone();
        assert_eq!(
            backend.load_reindex_checkpoint(&tenant).await.unwrap(),
            Some(stored)
        );
        assert_eq!(backend.load_reindex_checkpoint(&other).await.unwrap(), None);

        // Another run takes it over.
        let taken = checkpoint("run-2", "m-1");
        backend
            .begin_reindex_checkpoint(&tenant, &taken, None)
            .await
            .unwrap();
        assert!(
            !backend
                .save_reindex_checkpoint(&tenant, "run-1", &later)
                .await
                .unwrap()
        );
        backend
            .clear_reindex_checkpoint(&tenant, "run-1")
            .await
            .unwrap();
        assert_eq!(
            backend.load_reindex_checkpoint(&tenant).await.unwrap(),
            Some(taken)
        );
        backend
            .clear_reindex_checkpoint(&tenant, "run-2")
            .await
            .unwrap();
        assert_eq!(
            backend.load_reindex_checkpoint(&tenant).await.unwrap(),
            None
        );
    }

    /// #4342: marking a manifest again drops the checkpoint that names it and
    /// no other, and startup drops those of tenants that owe no rebuild.
    #[tokio::test]
    async fn marking_a_manifest_and_startup_drop_the_checkpoints_they_invalidate() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        let other = TenantContext::new(TenantId::new("other"), TenantPermissions::full_access());
        seed_claimable(&backend, &tenant).await;
        let lease = backend
            .claim_next_manifest(&WorkerId::new("w1"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .expect("a manifest should be claimable");

        for (named, kept) in [("another-manifest", true), (&*lease.manifest_id, false)] {
            backend
                .begin_reindex_checkpoint(&tenant, &checkpoint("run", named), None)
                .await
                .unwrap();
            backend
                .mark_manifest_index_pending(&lease, &[])
                .await
                .unwrap();
            let stored = backend.load_reindex_checkpoint(&tenant).await.unwrap();
            assert_eq!(stored.is_some(), kept, "checkpoint naming {named}");
        }

        for owner in [&tenant, &other] {
            backend
                .begin_reindex_checkpoint(owner, &checkpoint("run", "m"), None)
                .await
                .unwrap();
        }
        assert_eq!(
            backend.clear_orphaned_reindex_checkpoints().await.unwrap(),
            1
        );
        assert!(
            backend
                .load_reindex_checkpoint(&tenant)
                .await
                .unwrap()
                .is_some(),
            "this tenant still owes its rebuild"
        );
        assert_eq!(backend.load_reindex_checkpoint(&other).await.unwrap(), None);
    }

    /// A tenant holding a live lease waits behind tenants holding none,
    /// whatever the arrival order; within a tenant the order stays FIFO.
    #[tokio::test]
    async fn a_tenant_with_a_live_lease_waits_behind_the_others() {
        let backend = create_test_backend();
        let busy = create_test_tenant();
        let other = TenantContext::new(
            TenantId::new("other-tenant"),
            TenantPermissions::full_access(),
        );
        let busy_first = seed_claimable(&backend, &busy).await;
        tokio::time::sleep(StdDuration::from_millis(5)).await;
        let busy_second = seed_claimable(&backend, &busy).await;
        tokio::time::sleep(StdDuration::from_millis(5)).await;
        let other_sub = seed_claimable(&backend, &other).await;

        let backend = &backend;
        let claim = |worker: &str| {
            let worker = WorkerId::new(worker);
            async move {
                backend
                    .claim_next_manifest(&worker, StdDuration::from_secs(60))
                    .await
            }
        };
        assert_eq!(
            claim("w1").await.unwrap().unwrap().submission_id,
            busy_first
        );
        assert_eq!(
            claim("w2").await.unwrap().unwrap().submission_id,
            other_sub,
            "the other tenant goes before the busy tenant's second manifest"
        );
        assert_eq!(
            claim("w3").await.unwrap().unwrap().submission_id,
            busy_second
        );
        assert!(claim("w4").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_claim_heartbeat_finish() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        let sub_id = seed_claimable(&backend, &tenant).await;
        let worker = WorkerId::new("w1");

        let lease = backend
            .claim_next_manifest(&worker, StdDuration::from_secs(60))
            .await
            .unwrap()
            .expect("a manifest should be claimable");
        assert_eq!(lease.submission_id, sub_id);
        assert_eq!(lease.fencing_token, 1);

        // A second claim finds nothing (the only manifest is now processing w/ fresh lease).
        assert!(
            backend
                .claim_next_manifest(&WorkerId::new("w2"), StdDuration::from_secs(60))
                .await
                .unwrap()
                .is_none()
        );

        backend.heartbeat(&lease).await.unwrap();
        backend.mark_manifest_processing(&lease).await.unwrap();
        backend
            .add_manifest_progress(&lease, 5, 1, 6)
            .await
            .unwrap();
        backend.finish_manifest(&lease).await.unwrap();

        // After completion nothing is claimable.
        assert!(
            backend
                .claim_next_manifest(&worker, StdDuration::from_secs(60))
                .await
                .unwrap()
                .is_none()
        );
    }

    const SECRET_HEADER_VALUE: &str = "Bearer provider-s3cret-token";
    const SECRET_CEK: &str = "c2VjcmV0LWNlay1ieXRlcw";

    /// Stores a kick-off's fetch credentials on the seeded manifest.
    async fn set_secret_fetch_params(
        backend: &SqliteBackend,
        tenant: &TenantContext,
        sub_id: &SubmissionId,
    ) -> String {
        let manifest_id = backend.list_manifests(tenant, sub_id).await.unwrap()[0]
            .manifest_id
            .clone();
        let headers = vec![("Authorization".to_string(), SECRET_HEADER_VALUE.to_string())];
        let key = json!({"kty": "oct", "k": SECRET_CEK});
        backend
            .set_manifest_fetch_params(
                tenant,
                sub_id,
                &manifest_id,
                ManifestFetchParams {
                    file_request_headers: &headers,
                    file_encryption_key: Some(&key),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        manifest_id
    }

    /// The two credential columns exactly as the database holds them.
    fn stored_fetch_secrets(
        backend: &SqliteBackend,
        sub_id: &SubmissionId,
    ) -> (Option<String>, Option<String>) {
        backend
            .get_connection()
            .unwrap()
            .query_row(
                "SELECT file_request_headers, file_encryption_key FROM bulk_manifests
                 WHERE submission_id = ?1",
                params![sub_id.submission_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
    }

    /// GHSA-g93p-8hm6-4f25: the kick-off's `fileRequestHeader` values and
    /// `fileEncryptionKey` are not readable from the table, and the worker
    /// still gets them back.
    #[tokio::test]
    async fn fetch_credentials_are_sealed_at_rest_and_round_trip() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        let sub_id = seed_claimable(&backend, &tenant).await;
        set_secret_fetch_params(&backend, &tenant, &sub_id).await;

        let (headers, key) = stored_fetch_secrets(&backend, &sub_id);
        let (headers, key) = (headers.unwrap(), key.unwrap());
        for stored in [&headers, &key] {
            assert!(bulk_submit_secrets::is_sealed(stored), "{stored}");
            assert!(!stored.contains("s3cret"));
            assert!(!stored.contains("Authorization"));
            assert!(!stored.contains(SECRET_CEK));
        }

        let lease = backend
            .claim_next_manifest(&WorkerId::new("w1"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .unwrap();
        let view = backend.get_manifest_for_worker(&lease).await.unwrap();
        assert_eq!(view.fetch_secrets_error, None);
        assert_eq!(
            view.file_request_headers,
            vec![("Authorization".to_string(), SECRET_HEADER_VALUE.to_string())]
        );
        assert_eq!(
            view.file_encryption_key,
            Some(json!({"kty": "oct", "k": SECRET_CEK}))
        );
    }

    /// GHSA-g93p-8hm6-4f25: a value sealed for one manifest does not open on
    /// another row, and the view says so instead of returning it or nothing.
    #[tokio::test]
    async fn fetch_credentials_copied_from_another_manifest_do_not_open() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        let donor = seed_claimable(&backend, &tenant).await;
        set_secret_fetch_params(&backend, &tenant, &donor).await;
        let (donor_headers, _) = stored_fetch_secrets(&backend, &donor);
        backend
            .abort_submission(&tenant, &donor, "done")
            .await
            .unwrap();

        let sub_id = seed_claimable(&backend, &tenant).await;
        backend
            .get_connection()
            .unwrap()
            .execute(
                "UPDATE bulk_manifests SET file_request_headers = ?1 WHERE submission_id = ?2",
                params![donor_headers, sub_id.submission_id],
            )
            .unwrap();
        let lease = backend
            .claim_next_manifest(&WorkerId::new("w1"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .unwrap();
        let view = backend.get_manifest_for_worker(&lease).await.unwrap();
        assert_eq!(
            view.fetch_secrets_error.as_deref(),
            Some(bulk_submit_secrets::FETCH_SECRETS_UNREADABLE)
        );
        assert!(view.file_request_headers.is_empty());
    }

    /// GHSA-g93p-8hm6-4f25: every way a manifest settles drops its fetch
    /// credentials, since nothing fetches for it again.
    #[tokio::test]
    async fn fetch_credentials_are_cleared_when_a_manifest_settles() {
        for how in ["finish", "fail", "abort", "replace"] {
            let backend = create_test_backend();
            let tenant = create_test_tenant();
            let sub_id = seed_claimable(&backend, &tenant).await;
            set_secret_fetch_params(&backend, &tenant, &sub_id).await;
            assert!(stored_fetch_secrets(&backend, &sub_id).0.is_some());

            match how {
                "finish" | "fail" => {
                    let lease = backend
                        .claim_next_manifest(&WorkerId::new("w1"), StdDuration::from_secs(60))
                        .await
                        .unwrap()
                        .unwrap();
                    backend.mark_manifest_processing(&lease).await.unwrap();
                    // Still needed while the manifest is being fetched.
                    assert!(stored_fetch_secrets(&backend, &sub_id).0.is_some());
                    if how == "finish" {
                        backend.finish_manifest(&lease).await.unwrap();
                    } else {
                        backend.fail_manifest(&lease, "gave up").await.unwrap();
                    }
                }
                "abort" => {
                    backend
                        .abort_submission(&tenant, &sub_id, "cancelled")
                        .await
                        .unwrap();
                }
                _ => {
                    backend
                        .replace_manifest_by_url(
                            &tenant,
                            &sub_id,
                            "http://example.com/manifest.json",
                        )
                        .await
                        .unwrap();
                }
            }
            assert_eq!(
                stored_fetch_secrets(&backend, &sub_id),
                (None, None),
                "{how}"
            );
        }
    }

    /// GHSA-g93p-8hm6-4f25: startup removes the plain-JSON credentials an
    /// earlier build left on finished manifests, and leaves an unfinished
    /// manifest's alone so it can still be fetched.
    #[tokio::test]
    async fn startup_scrubs_plaintext_credentials_of_finished_manifests_only() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        let finished = seed_claimable(&backend, &tenant).await;
        let lease = backend
            .claim_next_manifest(&WorkerId::new("w1"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .unwrap();
        backend.finish_manifest(&lease).await.unwrap();
        let in_flight = seed_claimable(&backend, &tenant).await;
        // As a build before the fix wrote them.
        backend
            .get_connection()
            .unwrap()
            .execute(
                "UPDATE bulk_manifests
                 SET file_request_headers = '[[\"Authorization\",\"Bearer old\"]]',
                     file_encryption_key = '{\"kty\":\"oct\",\"k\":\"b2xk\"}'",
                [],
            )
            .unwrap();

        backend.init_schema().unwrap();

        assert_eq!(stored_fetch_secrets(&backend, &finished), (None, None));
        assert!(stored_fetch_secrets(&backend, &in_flight).0.is_some());
        let lease = backend
            .claim_next_manifest(&WorkerId::new("w1"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .unwrap();
        let view = backend.get_manifest_for_worker(&lease).await.unwrap();
        assert_eq!(view.fetch_secrets_error, None);
        assert_eq!(
            view.file_request_headers,
            vec![("Authorization".to_string(), "Bearer old".to_string())]
        );
        assert_eq!(
            view.file_encryption_key,
            Some(json!({"kty": "oct", "k": "b2xk"}))
        );
        backend.finish_manifest(&lease).await.unwrap();
        assert_eq!(stored_fetch_secrets(&backend, &in_flight), (None, None));
    }

    /// Both writers into a manifest's progress columns add rather than assign,
    /// so a reclaimed manifest never reports less progress than it had (#969).
    #[tokio::test]
    async fn test_progress_counters_only_move_forward() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        let sub_id = seed_claimable(&backend, &tenant).await;

        let lease = backend
            .claim_next_manifest(&WorkerId::new("w1"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .unwrap();

        // The worker's own contributions accumulate across calls...
        backend
            .add_manifest_progress(&lease, 5, 1, 6)
            .await
            .unwrap();
        backend
            .add_manifest_progress(&lease, 2, 0, 2)
            .await
            .unwrap();
        assert_eq!(
            backend
                .get_manifest_for_worker(&lease)
                .await
                .unwrap()
                .last_processed_line,
            8
        );

        // ...and the ingestion engine's per-batch bookkeeping adds on top of
        // them instead of replacing them.
        backend
            .process_entries(
                &tenant,
                &sub_id,
                &lease.manifest_id,
                vec![
                    NdjsonEntry::new(1, "Patient", json!({"resourceType": "Patient"})),
                    NdjsonEntry::new(2, "Patient", json!({"resourceType": "Patient"})),
                ],
                &BulkProcessingOptions::new(),
            )
            .await
            .unwrap();

        let manifests = backend.list_manifests(&tenant, &sub_id).await.unwrap();
        assert_eq!(manifests[0].processed_entries, 9);
        assert_eq!(manifests[0].failed_entries, 1);
        assert_eq!(manifests[0].total_entries, 2);
        assert_eq!(
            backend
                .get_manifest_for_worker(&lease)
                .await
                .unwrap()
                .last_processed_line,
            10
        );
    }

    /// Lines the stream rejects never reach a batch, so the manifest's
    /// counters do not move for them — they are reported back for the worker
    /// to add instead (#969).
    #[tokio::test]
    async fn test_stream_reports_the_errors_no_batch_counted() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        let sub_id = seed_claimable(&backend, &tenant).await;
        let manifests = backend.list_manifests(&tenant, &sub_id).await.unwrap();
        let manifest_id = manifests[0].manifest_id.clone();

        // One ingestable Patient, one unparseable line, one resource of the
        // wrong type for this file.
        let ndjson = concat!(
            "{\"resourceType\":\"Patient\"}\n",
            "not-json\n",
            "{\"resourceType\":\"Observation\"}\n"
        );
        let result = backend
            .process_ndjson_stream(
                &tenant,
                &sub_id,
                &manifest_id,
                "Patient",
                Box::new(tokio::io::BufReader::new(std::io::Cursor::new(
                    ndjson.as_bytes().to_vec(),
                ))),
                &BulkProcessingOptions::new(),
            )
            .await
            .unwrap();
        assert_eq!(result.counts.error_count(), 2);
        assert_eq!(result.unbatched_errors, 2);

        let manifests = backend.list_manifests(&tenant, &sub_id).await.unwrap();
        assert_eq!(manifests[0].total_entries, 1);
        assert_eq!(manifests[0].processed_entries, 1);
        assert_eq!(
            manifests[0].failed_entries, 0,
            "a batch only ever counts what it committed"
        );
    }

    #[tokio::test]
    async fn test_fencing_blocks_zombie_writer() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        seed_claimable(&backend, &tenant).await;

        // Claim with a zero-duration lease so it is immediately reclaimable.
        let stale = backend
            .claim_next_manifest(&WorkerId::new("old"), StdDuration::from_secs(0))
            .await
            .unwrap()
            .unwrap();
        // A new worker reclaims it (bumps the fencing token).
        let fresh = backend
            .claim_next_manifest(&WorkerId::new("new"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .unwrap();
        assert!(fresh.fencing_token > stale.fencing_token);

        // The stale lease can no longer mutate the manifest.
        assert!(matches!(
            backend.heartbeat(&stale).await,
            Err(LeaseError::LeaseLost { .. })
        ));
        assert!(matches!(
            backend.finish_manifest(&stale).await,
            Err(LeaseError::LeaseLost { .. })
        ));
        // The fresh lease still works.
        backend.finish_manifest(&fresh).await.unwrap();
    }

    #[tokio::test]
    async fn test_poll_token_lifecycle() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        let sub_id = SubmissionId::generate("poll-system");
        backend
            .create_submission(&tenant, &sub_id, None)
            .await
            .unwrap();

        let token = backend.ensure_poll_token(&tenant, &sub_id).await.unwrap();
        // Idempotent: same token returned.
        assert_eq!(
            token,
            backend.ensure_poll_token(&tenant, &sub_id).await.unwrap()
        );

        let resolved = backend.resolve_poll_token(&token).await.unwrap().unwrap();
        assert_eq!(resolved.submission_id, sub_id);

        backend.clear_poll_token(&tenant, &sub_id).await.unwrap();
        assert!(backend.resolve_poll_token(&token).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_record_and_delete_artifacts() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        seed_claimable(&backend, &tenant).await;
        let lease = backend
            .claim_next_manifest(&WorkerId::new("w1"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .unwrap();

        let file = SubmitFileRecord {
            manifest_url: Some("http://example.com/manifest.json".to_string()),
            file_type: "error".to_string(),
            resource_type: None,
            part_index: 0,
            file_path: "tenant/sub/error-0.ndjson".to_string(),
            line_count: 3,
            byte_count: 120,
            count_severity: Some(json!({"error": 3})),
        };
        backend.record_submit_file(&lease, &file).await.unwrap();
        backend.record_submit_file(&lease, &file).await.unwrap();

        // Staged work is publication-private: only the generation marker selects it.
        let files = backend
            .list_submit_files(&tenant, &lease.submission_id)
            .await
            .unwrap();
        assert!(files.is_empty());
        let staged_count: i64 = backend
            .get_connection()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM bulk_submit_files
                 WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3",
                params![
                    tenant.tenant_id().as_str(),
                    lease.submission_id.submitter,
                    lease.submission_id.submission_id
                ],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(staged_count, 1);

        backend.finish_manifest(&lease).await.unwrap();
        let files = backend
            .list_submit_files(&tenant, &lease.submission_id)
            .await
            .unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].file_type, "error");
        assert_eq!(files[0].line_count, 3);
        assert_eq!(files[0].count_severity, Some(json!({"error": 3})));

        backend
            .delete_submission_artifacts(&tenant, &lease.submission_id)
            .await
            .unwrap();
        assert!(
            backend
                .list_submit_files(&tenant, &lease.submission_id)
                .await
                .unwrap()
                .is_empty()
        );
        let (status, published_token, publication_status, publication_error, publication_worker, _) =
            publication::publication_marker(
                &backend,
                &tenant,
                &lease.submission_id,
                &lease.manifest_id,
            );
        assert_eq!(status, "completed");
        assert_eq!(published_token, None);
        assert_eq!(publication_status, None);
        assert_eq!(publication_error, None);
        assert_eq!(publication_worker, None);
    }

    /// Wraps a reader so that `token` is tripped the first time the ingest
    /// actually reads from the stream.
    ///
    /// That makes "cancelled mid-manifest" deterministic: the pre-loop check
    /// still sees an un-cancelled token, the first batch is read and committed,
    /// and the between-batches check then sees the cancellation — no sleeps and
    /// no cross-task race.
    struct CancelOnFirstRead<R> {
        inner: R,
        token: CancelToken,
        tripped: bool,
    }

    impl<R: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for CancelOnFirstRead<R> {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let this = self.get_mut();
            if !this.tripped {
                this.tripped = true;
                this.token.cancel();
            }
            std::pin::Pin::new(&mut this.inner).poll_read(cx, buf)
        }
    }

    /// Six one-per-line Patients, enough for three batches of two.
    fn six_patient_lines() -> Vec<u8> {
        (1..=6)
            .map(|i| format!("{{\"resourceType\":\"Patient\",\"id\":\"cancel-{i}\"}}\n"))
            .collect::<String>()
            .into_bytes()
    }

    /// #1078: the batch observer hears every committed batch, with only that
    /// batch's results, and each result's `created` comes from the committing
    /// write — so ingesting the same ids again reads as updates.
    #[tokio::test]
    async fn batch_observer_hears_each_committed_batch_with_its_created_flags() {
        use crate::core::bulk_submit::{BatchCommitObserver, BatchCommitted};
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct Recording(Mutex<Vec<Vec<(String, bool)>>>);
        #[async_trait]
        impl BatchCommitObserver for Recording {
            async fn batch_committed(&self, batch: &BatchCommitted<'_>) {
                assert_eq!(batch.tenant.tenant_id().as_str(), "test-tenant");
                assert!(
                    batch.resources.is_empty(),
                    "a counting observer is not handed the resources"
                );
                self.0.lock().unwrap().push(
                    batch
                        .results
                        .iter()
                        .map(|r| {
                            assert!(r.is_success());
                            (r.resource_id.clone().unwrap(), r.created)
                        })
                        .collect(),
                );
            }
        }

        let backend = create_test_backend();
        let tenant = create_test_tenant();
        let sub_id = SubmissionId::generate("test-system");
        backend
            .create_submission(&tenant, &sub_id, None)
            .await
            .unwrap();
        let manifest = backend
            .add_manifest(&tenant, &sub_id, None, None)
            .await
            .unwrap();

        let lines: Vec<u8> = (1..=5)
            .map(|i| format!("{{\"resourceType\":\"Patient\",\"id\":\"obs-{i}\"}}\n"))
            .collect::<String>()
            .into_bytes();
        let mut runs = Vec::new();
        for _ in 0..2 {
            let recording = Arc::new(Recording::default());
            let options = BulkProcessingOptions::new()
                .with_batch_size(2)
                .with_file_url("http://provider/patient.ndjson")
                .with_batch_observer(recording.clone());
            let reader = Box::new(tokio::io::BufReader::new(std::io::Cursor::new(
                lines.clone(),
            )));
            backend
                .process_ndjson_stream(
                    &tenant,
                    &sub_id,
                    &manifest.manifest_id,
                    "Patient",
                    reader,
                    &options,
                )
                .await
                .unwrap();
            runs.push(recording.0.lock().unwrap().clone());
        }

        let batch = |ids: &[u32], created: bool| -> Vec<(String, bool)> {
            ids.iter().map(|i| (format!("obs-{i}"), created)).collect()
        };
        assert_eq!(
            runs[0],
            vec![
                batch(&[1, 2], true),
                batch(&[3, 4], true),
                batch(&[5], true)
            ],
            "one notification per committed batch, all creates"
        );
        assert_eq!(
            runs[1],
            vec![
                batch(&[1, 2], false),
                batch(&[3, 4], false),
                batch(&[5], false)
            ],
            "re-ingested ids are reported as updates"
        );
    }

    /// #1127: an observer that asks for the resources gets each committed
    /// batch's resources as written — the stored version, not the submitted
    /// JSON — so an index-during-ingest sink indexes what the primary holds.
    #[tokio::test]
    async fn batch_observer_that_wants_resources_gets_them_as_committed() {
        use crate::core::bulk_submit::{BatchCommitObserver, BatchCommitted};
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct Indexing(Mutex<Vec<Vec<(String, String)>>>);
        #[async_trait]
        impl BatchCommitObserver for Indexing {
            async fn batch_committed(&self, batch: &BatchCommitted<'_>) {
                assert_eq!(batch.resources.len(), batch.results.len());
                self.0.lock().unwrap().push(
                    batch
                        .resources
                        .iter()
                        .map(|r| (r.id().to_string(), r.version_id().to_string()))
                        .collect(),
                );
            }
            fn wants_resources(&self) -> bool {
                true
            }
        }

        let backend = create_test_backend();
        let tenant = create_test_tenant();
        let sub_id = SubmissionId::generate("test-system");
        backend
            .create_submission(&tenant, &sub_id, None)
            .await
            .unwrap();
        let manifest = backend
            .add_manifest(&tenant, &sub_id, None, None)
            .await
            .unwrap();

        let lines: Vec<u8> = (1..=3)
            .map(|i| format!("{{\"resourceType\":\"Patient\",\"id\":\"idx-{i}\"}}\n"))
            .collect::<String>()
            .into_bytes();
        let mut runs = Vec::new();
        for _ in 0..2 {
            let indexing = Arc::new(Indexing::default());
            let options = BulkProcessingOptions::new()
                .with_batch_size(2)
                .with_file_url("http://provider/patient.ndjson")
                .with_batch_observer(indexing.clone());
            let reader = Box::new(tokio::io::BufReader::new(std::io::Cursor::new(
                lines.clone(),
            )));
            backend
                .process_ndjson_stream(
                    &tenant,
                    &sub_id,
                    &manifest.manifest_id,
                    "Patient",
                    reader,
                    &options,
                )
                .await
                .unwrap();
            runs.push(indexing.0.lock().unwrap().clone());
        }

        let batch = |ids: &[u32], version: &str| -> Vec<(String, String)> {
            ids.iter()
                .map(|i| (format!("idx-{i}"), version.to_string()))
                .collect()
        };
        assert_eq!(runs[0], vec![batch(&[1, 2], "1"), batch(&[3], "1")]);
        assert_eq!(
            runs[1],
            vec![batch(&[1, 2], "2"), batch(&[3], "2")],
            "a re-ingest hands over the new version it committed"
        );
    }

    /// #968: a token already tripped when the ingest starts stops it before it
    /// reads or writes anything.
    #[tokio::test]
    async fn cancelled_before_start_persists_nothing() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        let sub_id = SubmissionId::generate("test-system");
        backend
            .create_submission(&tenant, &sub_id, None)
            .await
            .unwrap();
        let manifest = backend
            .add_manifest(&tenant, &sub_id, None, None)
            .await
            .unwrap();

        let cancel = CancelToken::new();
        cancel.cancel();
        let options = BulkProcessingOptions::new()
            .with_batch_size(2)
            .with_cancel(cancel);

        let reader = Box::new(tokio::io::BufReader::new(std::io::Cursor::new(
            six_patient_lines(),
        )));
        let result = backend
            .process_ndjson_stream(
                &tenant,
                &sub_id,
                &manifest.manifest_id,
                "Patient",
                reader,
                &options,
            )
            .await
            .unwrap();

        assert!(result.aborted, "a cancelled ingest reports itself aborted");
        assert_eq!(
            result.abort_reason.as_deref(),
            Some(crate::core::bulk_submit::CANCELLED_ABORT_REASON),
            "the abort reason distinguishes cancellation from an error budget"
        );
        assert_eq!(result.lines_processed, 0, "no line was even read");
        assert_eq!(result.counts.total, 0);

        // Nothing was written: neither resources nor per-line receipts.
        let counts = backend
            .get_entry_counts(&tenant, &sub_id, &manifest.manifest_id)
            .await
            .unwrap();
        assert_eq!(counts.total, 0, "no entry result was persisted");
        assert!(
            backend
                .read(&tenant, "Patient", "cancel-1")
                .await
                .unwrap()
                .is_none(),
            "no resource was ingested"
        );
    }

    /// #968: cancelling mid-manifest stops at the next batch boundary, keeping
    /// the batches already committed and skipping the rest.
    #[tokio::test]
    async fn cancelled_mid_stream_keeps_committed_batches_and_stops() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        let sub_id = SubmissionId::generate("test-system");
        backend
            .create_submission(&tenant, &sub_id, None)
            .await
            .unwrap();
        let manifest = backend
            .add_manifest(&tenant, &sub_id, None, None)
            .await
            .unwrap();

        let cancel = CancelToken::new();
        let options = BulkProcessingOptions::new()
            .with_batch_size(2)
            .with_cancel(cancel.clone());

        let reader = Box::new(tokio::io::BufReader::new(CancelOnFirstRead {
            inner: std::io::Cursor::new(six_patient_lines()),
            token: cancel,
            tripped: false,
        }));
        let result = backend
            .process_ndjson_stream(
                &tenant,
                &sub_id,
                &manifest.manifest_id,
                "Patient",
                reader,
                &options,
            )
            .await
            .unwrap();

        assert!(result.aborted);
        assert_eq!(
            result.abort_reason.as_deref(),
            Some(crate::core::bulk_submit::CANCELLED_ABORT_REASON)
        );
        assert_eq!(
            result.counts.success, 2,
            "the batch already committed when the token tripped is kept"
        );
        assert_eq!(
            result.lines_processed, 2,
            "the remaining four lines were never read"
        );

        let counts = backend
            .get_entry_counts(&tenant, &sub_id, &manifest.manifest_id)
            .await
            .unwrap();
        assert_eq!(counts.total, 2, "the partial counts are durable");
        assert!(
            backend
                .read(&tenant, "Patient", "cancel-2")
                .await
                .unwrap()
                .is_some(),
            "the first batch really landed"
        );
        assert!(
            backend
                .read(&tenant, "Patient", "cancel-3")
                .await
                .unwrap()
                .is_none(),
            "nothing after the cancellation point was ingested"
        );
    }

    /// #968: `abort_submission` fails in-flight manifests without clearing the
    /// lease, so the worker's late verdict must lose rather than resurrect the
    /// manifest as `completed`.
    #[tokio::test]
    async fn abort_beats_a_late_finish_manifest() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        let sub_id = seed_claimable(&backend, &tenant).await;

        let lease = backend
            .claim_next_manifest(&WorkerId::new("w1"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .expect("a manifest should be claimable");
        backend.mark_manifest_processing(&lease).await.unwrap();

        // The submitter aborts while the worker still holds a valid lease.
        backend
            .abort_submission(&tenant, &sub_id, "user cancelled")
            .await
            .unwrap();

        // The worker's verdicts arrive too late and change nothing.
        assert!(
            matches!(
                backend.finish_manifest(&lease).await,
                Err(LeaseError::LeaseLost { .. })
            ),
            "a finish after an abort must not win"
        );
        let stored = backend
            .get_manifest(&tenant, &sub_id, &lease.manifest_id)
            .await
            .unwrap()
            .expect("manifest");
        assert_eq!(
            stored.status,
            ManifestStatus::Failed,
            "the abort's verdict stands"
        );

        assert!(
            matches!(
                backend.fail_manifest(&lease, "worker gave up").await,
                Err(LeaseError::LeaseLost { .. })
            ),
            "a late failure verdict is equally a no-op"
        );
        let stored = backend
            .get_manifest(&tenant, &sub_id, &lease.manifest_id)
            .await
            .unwrap()
            .expect("manifest");
        assert_eq!(stored.status, ManifestStatus::Failed);
    }

    fn sqlite_busy() -> StorageError {
        StorageError::Backend(BackendError::Unavailable {
            backend_name: "sqlite".to_string(),
            message: "database is locked".to_string(),
        })
    }

    /// #942: a bookkeeping write that hits SQLITE_BUSY (classified as
    /// `Unavailable`) is retried and succeeds once the contention clears,
    /// instead of aborting the manifest. `start_paused` auto-advances the
    /// backoff sleeps.
    #[tokio::test(start_paused = true)]
    async fn busy_bookkeeping_write_is_retried_until_it_succeeds() {
        let attempts = std::sync::atomic::AtomicU32::new(0);
        let result = retry_bookkeeping_on_busy("test write", StdDuration::from_secs(30), || {
            let n = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n < 2 {
                Err(sqlite_busy())
            } else {
                Ok(7usize)
            }
        })
        .await;
        assert_eq!(result.unwrap(), 7);
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    /// #942: sustained contention is still surfaced — the retry loop is
    /// bounded, and the final error is the classified busy error.
    #[tokio::test(start_paused = true)]
    async fn busy_bookkeeping_write_gives_up_when_the_budget_runs_out() {
        let attempts = std::sync::atomic::AtomicU32::new(0);
        let started = tokio::time::Instant::now();
        // 50 + 100 + 200 ms of backoff fit; the next 400 ms would not.
        let result: StorageResult<()> =
            retry_bookkeeping_on_busy("test write", StdDuration::from_millis(500), || {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Err(sqlite_busy())
            })
            .await;
        assert!(matches!(
            result,
            Err(StorageError::Backend(BackendError::Unavailable { .. }))
        ));
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 4);
        // The point of the budget: it never overruns what the caller allowed.
        assert!(started.elapsed() < StdDuration::from_millis(500));
    }

    /// #942: the budget is wall-clock, not a number of attempts, so a caller
    /// with no time to spare still issues the write exactly once rather than
    /// skipping it.
    #[tokio::test(start_paused = true)]
    async fn a_zero_budget_still_attempts_the_write_once() {
        let attempts = std::sync::atomic::AtomicU32::new(0);
        let result: StorageResult<()> =
            retry_bookkeeping_on_busy("test write", StdDuration::ZERO, || {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Err(sqlite_busy())
            })
            .await;
        assert!(result.is_err());
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// #942: the reason the budget exists — a lease-guarded write must finish
    /// retrying well inside the lease, so another worker cannot claim the
    /// manifest while we are still backing off.
    #[test]
    fn lease_retry_budget_is_half_the_lease() {
        let lease = ManifestLease {
            tenant: create_test_tenant(),
            submission_id: SubmissionId::new("s", "m"),
            manifest_id: "manifest-1".to_string(),
            worker_id: WorkerId::new("w1"),
            lease_expiry: Utc::now(),
            lease_duration: StdDuration::from_secs(60),
            fencing_token: 1,
            attempt: 1,
        };
        assert_eq!(lease_retry_budget(&lease), StdDuration::from_secs(30));
        assert!(lease_retry_budget(&lease) < lease.lease_duration);
    }

    /// #942: only busy/locked retries — any other error surfaces on the
    /// first attempt, exactly as before.
    #[tokio::test]
    async fn non_busy_bookkeeping_error_is_not_retried() {
        let attempts = std::sync::atomic::AtomicU32::new(0);
        let result: StorageResult<()> =
            retry_bookkeeping_on_busy("test write", StdDuration::from_secs(30), || {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Err(internal_error("constraint violation".to_string()))
            })
            .await;
        assert!(matches!(
            result,
            Err(StorageError::Backend(BackendError::Internal { .. }))
        ));
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// #978: `checkpoint_after_file` truncates the WAL back into the database.
    /// A file-backed WAL grows with each write until a checkpoint folds it in;
    /// after the call the `-wal` file is reclaimed (0 bytes on TRUNCATE).
    #[tokio::test]
    async fn checkpoint_after_file_truncates_the_wal() {
        use crate::core::bulk_submit_worker::SubmitWorkerStorage;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("wal-test.db");
        let backend = SqliteBackend::open(&db_path).unwrap();
        backend.init_schema().unwrap();
        let tenant = create_test_tenant();

        // Write enough resources to grow the WAL past its initial size.
        for i in 0..500 {
            backend
                .create(
                    &tenant,
                    "Patient",
                    json!({"resourceType": "Patient", "id": format!("wal-{i}")}),
                    FhirVersion::default_enabled(),
                )
                .await
                .unwrap();
        }

        let wal_path = db_path.with_extension("db-wal");
        let before = std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
        assert!(
            before > 0,
            "the WAL should have grown before the checkpoint"
        );

        backend.checkpoint_after_file().await;

        let after = std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
        assert!(
            after < before,
            "TRUNCATE checkpoint should reclaim the WAL: before={before} after={after}"
        );
    }

    /// #1127: a heartbeat attempt waiting on SQLite's write lock no longer
    /// blocks the runtime thread, so the lease keeper's `tokio::time::timeout`
    /// fires on time. Before, each attempt ran inline and parked the (here
    /// single) runtime thread for up to `busy_timeout`, and the timeout could
    /// not fire until the write had already landed — after the lease expired.
    #[tokio::test]
    async fn heartbeat_under_a_held_write_lock_stays_cancellable() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("heartbeat-lock.db");
        let backend = SqliteBackend::open(&db_path).unwrap();
        backend.init_schema().unwrap();
        let tenant = create_test_tenant();
        seed_claimable(&backend, &tenant).await;
        let lease = backend
            .claim_next_manifest(&WorkerId::new("w1"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .unwrap();

        let holder = rusqlite::Connection::open(&db_path).unwrap();
        holder.execute_batch("BEGIN IMMEDIATE;").unwrap();

        let started = std::time::Instant::now();
        let outcome =
            tokio::time::timeout(StdDuration::from_millis(300), backend.heartbeat(&lease)).await;
        let waited = started.elapsed();
        holder.execute_batch("ROLLBACK;").unwrap();

        assert!(
            outcome.is_err(),
            "the heartbeat cannot land while another connection holds the write lock"
        );
        assert!(
            waited < StdDuration::from_secs(5),
            "the keeper's timeout must fire on time, not after busy_timeout: waited {waited:?}"
        );
        // With the lock released the lease is still ours and renews.
        backend.heartbeat(&lease).await.unwrap();
    }

    /// #1127: the async retry helper keeps the synchronous one's policy —
    /// busy/locked is retried until it succeeds, anything else surfaces.
    #[tokio::test]
    async fn async_bookkeeping_retry_retries_busy_and_surfaces_the_rest() {
        let backend = create_test_backend();
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let result = retry_bookkeeping_on_busy_async(
            &backend,
            "test write",
            StdDuration::from_secs(30),
            || {
                let attempts = attempts.clone();
                move |_conn: &rusqlite::Connection| {
                    if attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2 {
                        Err(sqlite_busy())
                    } else {
                        Ok(7usize)
                    }
                }
            },
        )
        .await;
        assert_eq!(result.unwrap(), 7);
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 3);

        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let result: StorageResult<()> = retry_bookkeeping_on_busy_async(
            &backend,
            "test write",
            StdDuration::from_secs(30),
            || {
                let attempts = attempts.clone();
                move |_conn: &rusqlite::Connection| {
                    attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Err(internal_error("constraint violation".to_string()))
                }
            },
        )
        .await;
        assert!(matches!(
            result,
            Err(StorageError::Backend(BackendError::Internal { .. }))
        ));
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// #1127: the file-boundary checkpoint logs what it folded — WAL frames,
    /// bytes and duration — and still reclaims the WAL.
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn checkpoint_after_file_logs_what_it_folded() {
        use crate::core::bulk_submit_worker::SubmitWorkerStorage;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("checkpoint-log.db");
        let backend = SqliteBackend::open(&db_path).unwrap();
        backend.init_schema().unwrap();
        let tenant = create_test_tenant();
        for i in 0..200 {
            backend
                .create(
                    &tenant,
                    "Patient",
                    json!({"resourceType": "Patient", "id": format!("ck-{i}")}),
                    FhirVersion::default_enabled(),
                )
                .await
                .unwrap();
        }
        let wal_path = db_path.with_extension("db-wal");
        let before = std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);

        backend.checkpoint_after_file().await;

        assert!(logs_contain(
            "sqlite WAL checkpoint after a bulk-submit file"
        ));
        assert!(logs_contain("wal_frames"));
        assert!(logs_contain("duration_ms"));
        let after = std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
        assert!(after < before, "before={before} after={after}");
    }

    /// #1127: the checkpoint copies passively, truncates under a short busy
    /// timeout, reports the frames it found, and gives the connection back
    /// with the `busy_timeout` it had — pooled connections are reused as is.
    #[test]
    fn checkpoint_wal_restores_the_busy_timeout_it_shortened() {
        let dir = tempfile::tempdir().unwrap();
        let conn = rusqlite::Connection::open(dir.path().join("guard.db")).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE t (x BLOB);",
        )
        .unwrap();
        conn.busy_timeout(StdDuration::from_millis(30_000)).unwrap();
        for _ in 0..50 {
            conn.execute("INSERT INTO t VALUES (randomblob(4096))", [])
                .unwrap();
        }

        let report = checkpoint_wal(&conn).unwrap();

        assert!(report.wal_frames > 0, "{report:?}");
        assert!(report.wal_bytes() > 0, "{report:?}");
        assert!(!report.truncate_busy, "{report:?}");
        assert_eq!(report.truncate_frames, 0, "{report:?}");
        let busy: i64 = conn
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .unwrap();
        assert_eq!(busy, 30_000, "the short checkpoint timeout must not leak");
    }

    /// #1127: taking a manifest from a worker whose lease lapsed is logged at
    /// `warn`; a first claim of a pending manifest is not.
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn reclaiming_an_expired_lease_is_logged_at_warn() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        seed_claimable(&backend, &tenant).await;

        backend
            .claim_next_manifest(&WorkerId::new("first-worker"), StdDuration::ZERO)
            .await
            .unwrap()
            .unwrap();
        assert!(!logs_contain("reclaimed from a worker whose lease expired"));

        tokio::time::sleep(StdDuration::from_millis(20)).await;
        let lease = backend
            .claim_next_manifest(&WorkerId::new("second-worker"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .expect("an expired lease is reclaimable");
        assert_eq!(lease.fencing_token, 2);
        assert!(logs_contain("reclaimed from a worker whose lease expired"));
        assert!(logs_contain("first-worker"));
    }

    fn ndjson_reader(lines: &[String]) -> Box<dyn AsyncBufRead + Send + Unpin> {
        let body: String = lines.iter().map(|line| format!("{line}\n")).collect();
        Box::new(tokio::io::BufReader::new(std::io::Cursor::new(
            body.into_bytes(),
        )))
    }

    fn patient_lines(prefix: &str, n: usize) -> Vec<String> {
        (1..=n)
            .map(|i| format!("{{\"resourceType\":\"Patient\",\"id\":\"{prefix}-{i}\"}}"))
            .collect()
    }

    /// #1127: re-walking a file — what a reclaimed manifest does — counts it
    /// once. The counters used to add the whole file on every pass (37.9M
    /// entries reported for 19M receipts); a partial walk followed by a full
    /// one still ends at the file's real size and never reports less.
    #[tokio::test]
    async fn rewalking_a_file_does_not_multiply_the_manifest_counters() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        let sub_id = seed_claimable(&backend, &tenant).await;
        let manifest_id = backend.list_manifests(&tenant, &sub_id).await.unwrap()[0]
            .manifest_id
            .clone();
        let ingest = |url: &'static str, lines: Vec<String>, allow_updates: bool| {
            let backend = backend.clone();
            let tenant = tenant.clone();
            let sub_id = sub_id.clone();
            let manifest_id = manifest_id.clone();
            async move {
                let mut options = BulkProcessingOptions::new()
                    .with_batch_size(2)
                    .with_file_url(url);
                options.allow_updates = allow_updates;
                backend
                    .process_ndjson_stream(
                        &tenant,
                        &sub_id,
                        &manifest_id,
                        "Patient",
                        ndjson_reader(&lines),
                        &options,
                    )
                    .await
                    .unwrap();
                backend.list_manifests(&tenant, &sub_id).await.unwrap()[0].clone()
            }
        };

        let a = patient_lines("a", 3);
        let first = ingest("http://provider/a.ndjson", a.clone(), true).await;
        assert_eq!((first.total_entries, first.processed_entries), (3, 3));
        let again = ingest("http://provider/a.ndjson", a.clone(), true).await;
        assert_eq!((again.total_entries, again.processed_entries), (3, 3));
        // A re-walk whose lines now come back skipped (updates disallowed)
        // keeps each line's first outcome instead of counting it twice.
        let skipped_again = ingest("http://provider/a.ndjson", a, false).await;
        assert_eq!(
            (
                skipped_again.total_entries,
                skipped_again.processed_entries,
                skipped_again.failed_entries
            ),
            (3, 3, 0)
        );
        let line_cursor: i64 = backend
            .get_connection()
            .unwrap()
            .query_row(
                "SELECT last_processed_line FROM bulk_manifests WHERE manifest_id = ?1",
                params![manifest_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(line_cursor, 3);

        // A walk cut short, then the full file: the file ends counted once.
        let b = patient_lines("b", 5);
        let partial = ingest("http://provider/b.ndjson", b[..2].to_vec(), true).await;
        assert_eq!(partial.total_entries, 5);
        let full = ingest("http://provider/b.ndjson", b, true).await;
        assert_eq!((full.total_entries, full.processed_entries), (8, 8));

        // Skips are counted apart from written resources.
        let skipped = ingest("http://provider/c.ndjson", patient_lines("a", 1), false).await;
        assert_eq!((skipped.total_entries, skipped.processed_entries), (9, 8));

        let summary = backend
            .get_submission(&tenant, &sub_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (
                summary.total_entries,
                summary.success_count,
                summary.error_count,
                summary.skipped_count,
                summary.manifest_count
            ),
            (9, 8, 0, 1, 1)
        );
    }

    /// #1127: the submission summary comes from the manifest counters, not
    /// from an aggregate over one receipt row per ingested resource.
    #[tokio::test]
    async fn get_submission_does_not_read_entry_results() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        let sub_id = seed_claimable(&backend, &tenant).await;
        let manifest_id = backend.list_manifests(&tenant, &sub_id).await.unwrap()[0]
            .manifest_id
            .clone();
        backend
            .process_ndjson_stream(
                &tenant,
                &sub_id,
                &manifest_id,
                "Patient",
                ndjson_reader(&[
                    patient_lines("s", 3).join("\n"),
                    "{\"resourceType\":\"Patient\",\"id\":\"s-4\",\"gender\":42}".to_string(),
                ]),
                &BulkProcessingOptions::new().with_file_url("http://provider/s.ndjson"),
            )
            .await
            .unwrap();
        let counted = backend
            .get_submission(&tenant, &sub_id)
            .await
            .unwrap()
            .unwrap();

        backend
            .get_connection()
            .unwrap()
            .execute("DELETE FROM bulk_entry_results", [])
            .unwrap();
        let after = backend
            .get_submission(&tenant, &sub_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(counted.total_entries, 4);
        assert_eq!(
            (
                after.total_entries,
                after.success_count,
                after.error_count,
                after.skipped_count
            ),
            (
                counted.total_entries,
                counted.success_count,
                counted.error_count,
                counted.skipped_count
            ),
            "receipts gone, summary unchanged"
        );
        assert!(
            backend
                .get_submission(&tenant, &SubmissionId::new("nobody", "missing"))
                .await
                .unwrap()
                .is_none()
        );
    }

    /// #1127: a batch charges only the lines beyond the furthest any walk of
    /// its file got, each with the outcome it first had.
    #[test]
    fn file_progress_charges_each_line_once() {
        let written: Vec<_> = (1..=4)
            .map(|line| BulkEntryResult::success(line, "Patient", format!("p{line}"), true))
            .collect();
        let first = EntryTally::beyond(&written, Some(0));
        assert_eq!(
            (first.total, first.processed, first.failed, first.skipped),
            (4, 4, 0, 0)
        );
        assert_eq!(first.last_line, 4);
        // A re-walk that now skips those lines charges only the ones past the
        // mark, so no line counts under two outcomes.
        let skipped: Vec<_> = (1..=6)
            .map(|line| BulkEntryResult::skipped(line, "Patient", "updates not allowed"))
            .collect();
        let again = EntryTally::beyond(&skipped, Some(first.last_line as u64));
        assert_eq!(
            (again.total, again.processed, again.failed, again.skipped),
            (2, 0, 0, 2)
        );
        assert_eq!(again.last_line, 6);
        // Without a file there is no line identity: every entry is charged.
        assert_eq!(EntryTally::beyond(&skipped, None).total, 6);
    }

    /// #1127: comparing stored and submitted content ignores only the
    /// server-owned meta members.
    #[test]
    fn unchanged_content_ignores_only_server_meta() {
        let stored = json!({"resourceType": "Patient", "id": "p", "meta": {"versionId": "3", "lastUpdated": "2026-01-01T00:00:00Z", "profile": ["x"]}, "gender": "female"});
        let same = json!({"gender": "female", "id": "p", "resourceType": "Patient", "meta": {"profile": ["x"], "versionId": "1"}});
        assert!(same_content_ignoring_server_meta(&stored, &same));
        let bare = json!({"resourceType": "Patient", "id": "p", "meta": {"versionId": "3"}});
        assert!(same_content_ignoring_server_meta(
            &bare,
            &json!({"resourceType": "Patient", "id": "p"})
        ));
        let other_profile = json!({"resourceType": "Patient", "id": "p", "meta": {"profile": ["y"]}, "gender": "female"});
        assert!(!same_content_ignoring_server_meta(&stored, &other_profile));
        let extra = json!({"resourceType": "Patient", "id": "p", "meta": {"profile": ["x"]}, "gender": "female", "active": true});
        assert!(!same_content_ignoring_server_meta(&stored, &extra));
    }

    /// #1127: with `skip_unchanged`, replaying identical resources writes no
    /// new version, no history row and no rollback record, and reports them
    /// as unchanged successes; a real change still updates. Without it a
    /// replay keeps producing new versions.
    #[tokio::test]
    async fn skip_unchanged_leaves_identical_resources_untouched() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        let sub_id = seed_claimable(&backend, &tenant).await;
        let manifest_id = backend.list_manifests(&tenant, &sub_id).await.unwrap()[0]
            .manifest_id
            .clone();
        let count = |table: &str| -> i64 {
            backend
                .get_connection()
                .unwrap()
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap()
        };
        let run = |resource: Value, skip: bool| {
            let backend = backend.clone();
            let tenant = tenant.clone();
            let sub_id = sub_id.clone();
            let manifest_id = manifest_id.clone();
            async move {
                backend
                    .process_entries(
                        &tenant,
                        &sub_id,
                        &manifest_id,
                        vec![NdjsonEntry::new(1, "Patient", resource)],
                        &BulkProcessingOptions::new()
                            .with_file_url("http://provider/replay.ndjson")
                            .with_skip_unchanged(skip),
                    )
                    .await
                    .unwrap()
                    .remove(0)
            }
        };
        let version = || async {
            backend
                .read(&tenant, "Patient", "replay")
                .await
                .unwrap()
                .unwrap()
                .version_id()
                .to_string()
        };
        let patient = json!({"resourceType": "Patient", "id": "replay", "gender": "male"});

        let created = run(patient.clone(), true).await;
        assert!(created.created && !created.unchanged);
        let (history, changes) = (count("resource_history"), count("bulk_submission_changes"));

        let mut replayed = patient.clone();
        replayed["meta"] = json!({"versionId": "7", "lastUpdated": "2020-01-01T00:00:00Z"});
        let replay = run(replayed, true).await;
        assert!(replay.is_success() && replay.unchanged && !replay.created);
        assert_eq!(version().await, "1");
        assert_eq!(count("resource_history"), history);
        assert_eq!(count("bulk_submission_changes"), changes);

        let changed = run(
            json!({"resourceType": "Patient", "id": "replay", "gender": "female"}),
            true,
        )
        .await;
        assert!(changed.is_success() && !changed.unchanged);
        assert_eq!(version().await, "2");

        let default_replay = run(
            json!({"resourceType": "Patient", "id": "replay", "gender": "female"}),
            false,
        )
        .await;
        assert!(!default_replay.unchanged);
        assert_eq!(
            version().await,
            "3",
            "off by default: a replay still versions"
        );
    }

    /// #1007: `mark_entries_unindexed` flips only the named `(type, id)`
    /// entry results to `processing-error`, leaving the rest untouched, and
    /// is a no-op on an empty entry list.
    #[tokio::test]
    async fn mark_entries_unindexed_flips_only_the_named_resources() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        let sub_id = SubmissionId::generate("test-system");
        backend
            .create_submission(&tenant, &sub_id, None)
            .await
            .unwrap();
        let manifest = backend
            .add_manifest(&tenant, &sub_id, None, None)
            .await
            .unwrap();

        let entries: Vec<NdjsonEntry> = ["sqlite-unidx-1", "sqlite-unidx-2", "sqlite-unidx-3"]
            .iter()
            .enumerate()
            .map(|(i, id)| {
                NdjsonEntry::new(
                    (i + 1) as u64,
                    "Patient",
                    json!({"resourceType": "Patient", "id": id}),
                )
            })
            .collect();
        let results = backend
            .process_entries(
                &tenant,
                &sub_id,
                &manifest.manifest_id,
                entries,
                &BulkProcessingOptions::new(),
            )
            .await
            .unwrap();
        assert!(results.iter().all(|r| r.is_success()));

        // An empty entry list touches nothing.
        assert_eq!(
            backend
                .mark_entries_unindexed(&tenant, &sub_id, &manifest.manifest_id, &[])
                .await
                .unwrap(),
            0
        );

        let oo = json!({
            "resourceType": "OperationOutcome",
            "issue": [{
                "severity": "error",
                "code": "incomplete",
                "diagnostics": "Patient/sqlite-unidx-2 was stored but could not be indexed for \
                                search on es: timeout. Run POST /Patient/$reindex to repair."
            }]
        });
        let changed = backend
            .mark_entries_unindexed(
                &tenant,
                &sub_id,
                &manifest.manifest_id,
                &[UnindexedEntry {
                    resource_type: "Patient".to_string(),
                    resource_id: "sqlite-unidx-2".to_string(),
                    operation_outcome: oo.clone(),
                }],
            )
            .await
            .unwrap();
        assert_eq!(changed, 1);

        let page = backend
            .get_entry_results_page(&tenant, &sub_id, &manifest.manifest_id, None, 10, None)
            .await
            .unwrap();
        for paged in &page.entries {
            let result = &paged.result;
            if result.resource_id.as_deref() == Some("sqlite-unidx-2") {
                assert_eq!(result.outcome, BulkEntryOutcome::ProcessingError);
                assert_eq!(result.operation_outcome.as_ref(), Some(&oo));
            } else {
                assert_eq!(result.outcome, BulkEntryOutcome::Success);
            }
        }
    }
}
