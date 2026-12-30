//! Bulk Data Submit implementation for the MongoDB backend.
//!
//! MongoDB hosts the **whole** `$bulk-submit` surface natively: the synchronous
//! ingestion engine ([`BulkSubmitProvider`], [`StreamingBulkSubmitProvider`],
//! [`BulkSubmitRollbackProvider`]) *and* the REST worker's job store
//! ([`SubmitClaimStrategy`], [`SubmitWorkerStorage`]) — unlike bulk *export*,
//! whose job state rides an embedded SQLite sidecar.
//!
//! The difference is that a submit job store is not merely a queue: the ingestion
//! engine and the job state mutate the same submission/manifest records, so
//! splitting them across two stores would put one submission's truth in two
//! places. `findOneAndUpdate` is an atomic compare-and-swap, which is exactly
//! what claiming a manifest under a fencing token needs, so there is nothing the
//! sidecar would buy.
//!
//! # Collections
//!
//! | Collection | Holds |
//! |---|---|
//! | `bulk_submissions` | one document per submission: status, kickoff metadata, poll token |
//! | `bulk_manifests` | one per manifest: status, worker lease + fencing token, fetch parameters, per-file charged-line progress |
//! | `bulk_entry_results` | one per ingested NDJSON line, keyed by `(manifest, file_url, line)` |
//! | `bulk_submission_changes` | the rollback change log |
//! | `bulk_submit_files` | finalized status-manifest artifacts (`output` / `error` / `deleted`) |
//! | `bulk_submit_locks` | short-lived single-document lease serializing cross-instance manifest claims |
//! | `search_reindex_checkpoints` | at most one per tenant: how far its automatic search-index rebuild got |
//!
//! Values that are arbitrary JSON (resource payloads, `OperationOutcome`s,
//! `fileEncryptionKey`, `countSeverity`) are stored as JSON **strings**, not as
//! sub-documents: BSON forbids `.` and `$` in keys, and FHIR extension URLs and
//! JWE headers routinely contain both.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use helios_fhir::FhirVersion;
use mongodb::{
    Collection,
    bson::{Bson, DateTime as BsonDateTime, Document, doc},
    options::{FindOptions, ReadConcern, ReturnDocument},
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::time::Duration as StdDuration;
use tokio::io::AsyncBufRead;
use uuid::Uuid;

use crate::core::ResourceStorage;
use crate::core::bulk_export::ExportJobId;
use crate::core::bulk_export_worker::{LeaseError, WorkerId};
use crate::core::bulk_submit::{
    BulkEntryOutcome, BulkEntryResult, BulkProcessingOptions, BulkSubmitProvider,
    BulkSubmitRollbackProvider, ChangeType, EntryCountSummary, EntryResultContinuation,
    EntryResultCursor, EntryResultPage, ManifestPhase, ManifestStatus, NdjsonEntry,
    PagedEntryResult, StreamProcessingResult, StreamingBulkSubmitProvider, SubmissionChange,
    SubmissionId, SubmissionManifest, SubmissionStatus, SubmissionSummary, UnindexedEntry,
    invalid_entry_result_page,
};
use crate::core::bulk_submit_publication::{
    ManifestPublicationResult, ManifestPublicationStatus, canonical_publication_files,
};
use crate::core::bulk_submit_secrets::{self, FetchSecretScope};
use crate::core::bulk_submit_stream::BatchTicket;
use crate::core::bulk_submit_worker::split_file_progress;
use crate::core::bulk_submit_worker::{
    ManifestFetchParams, ManifestLease, ManifestWorkerView, PendingReindex, PollTokenTarget,
    SubmitClaimStrategy, SubmitFileRecord, SubmitFileRow, SubmitWorkerStorage,
};
use crate::error::{
    BackendError, BulkSubmitError, QueryErrorExt, ResourceError, StorageError, StorageResult,
    mongodb_error_code,
};
use crate::tenant::{TenantContext, TenantId, TenantPermissions};

use super::MongoBackend;
use super::bulk_ingest::BatchOutcome;
use super::retry::{BULK_INGEST_RETRY, SETTINGS_RETRY, or_exhausted, retry_transient_with};
use crate::perf::{self, Phase};
use crate::search::reindex_checkpoint::{CheckpointProgress, ReindexCheckpoint};

/// Submissions: one document per `(tenant, submitter, submission_id)`.
pub(crate) const SUBMISSIONS_COLLECTION: &str = "bulk_submissions";
/// Manifests within a submission, carrying the worker lease.
pub(crate) const MANIFESTS_COLLECTION: &str = "bulk_manifests";
/// Per-NDJSON-line ingestion results.
pub(crate) const ENTRY_RESULTS_COLLECTION: &str = "bulk_entry_results";
/// Rollback change log.
pub(crate) const CHANGES_COLLECTION: &str = "bulk_submission_changes";
/// Finalized status-manifest artifacts.
pub(crate) const SUBMIT_FILES_COLLECTION: &str = "bulk_submit_files";
/// Short-lived cross-instance lock document for serializing manifest claims.
pub(crate) const SUBMIT_LOCKS_COLLECTION: &str = "bulk_submit_locks";
/// Progress of each tenant's automatic search-index rebuild (#4342).
///
/// Keyed by a compound `_id`, like `secondary_sync_failures`, so the
/// uniqueness comes from the collection itself: no extra index and no
/// schema-version step, which would stop an older build from starting. Losing
/// these documents only makes a rebuild start over.
pub(crate) const REINDEX_CHECKPOINTS_COLLECTION: &str = "search_reindex_checkpoints";

const CLAIM_LOCK_ID: &str = "claim_queue";
const CLAIM_LOCK_TTL_SECS: i64 = 5;
/// Must exceed `CLAIM_LOCK_TTL_SECS` so a waiting worker outlasts both normal
/// DB latency spikes and a full crashed-holder TTL expiry before deferring.
const CLAIM_LOCK_WAIT_BUDGET: StdDuration = StdDuration::from_secs(10);
const DUPLICATE_KEY_CODE: i32 = 11000;

/// How many eligible manifests a single claim attempt will race for before
/// giving up and reporting "nothing available".
///
/// A claim is a compare-and-swap that can lose to another worker; walking a few
/// candidates keeps a busy queue from starving a worker that keeps losing the
/// head of the queue.
const CLAIM_CANDIDATES: i64 = 16;

/// How many times one claim attempt scans the tenants with nothing in flight.
/// A scan is repeated only when it lost a swap to another worker and found
/// nothing else to take.
const IDLE_TENANT_SCANS: usize = 4;

fn internal_error(message: impl Into<String>) -> StorageError {
    StorageError::Backend(BackendError::Internal {
        backend_name: "mongodb".to_string(),
        message: message.into(),
        source: None,
    })
}

fn to_bson_time(dt: DateTime<Utc>) -> BsonDateTime {
    BsonDateTime::from_millis(dt.timestamp_millis())
}

fn from_bson_time(dt: &BsonDateTime) -> DateTime<Utc> {
    DateTime::<Utc>::from_timestamp_millis(dt.timestamp_millis()).unwrap_or_else(Utc::now)
}

/// `Utc::now()` truncated to the millisecond precision BSON stores.
///
/// A timestamp that is *returned* to a caller as well as persisted must be
/// rounded first, or the value the caller sees differs from every later read of
/// the same field — which for `transaction_time` would make a status manifest's
/// `transactionTime` change between the first poll and the next.
fn now_at_bson_precision() -> DateTime<Utc> {
    from_bson_time(&to_bson_time(Utc::now()))
}

/// Reads an optional `DateTime` field, tolerating an absent or null value.
fn opt_time(doc: &Document, key: &str) -> Option<DateTime<Utc>> {
    doc.get_datetime(key).ok().map(from_bson_time)
}

/// Reads an optional string field, mapping BSON null to `None`.
fn opt_str(doc: &Document, key: &str) -> Option<String> {
    doc.get_str(key).ok().map(str::to_string)
}

/// Decodes a field written as a JSON string back into a value.
fn opt_json<T: serde::de::DeserializeOwned>(doc: &Document, key: &str) -> Option<T> {
    doc.get_str(key)
        .ok()
        .and_then(|s| serde_json::from_str(s).ok())
}

/// Encodes a value as a JSON string for storage (see the module docs on why
/// arbitrary JSON is not stored as a BSON sub-document).
fn json_string<T: serde::Serialize + ?Sized>(value: &T) -> StorageResult<String> {
    serde_json::to_string(value).map_err(|e| internal_error(format!("encode JSON field: {e}")))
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

/// Builds a `LeaseError::LeaseLost` for a submit manifest (the shared variant
/// carries an `ExportJobId`, so we encode `submission/manifest` into it).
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

/// The `(tenant, submitter, submission_id)` selector shared by every submission
/// -scoped query.
fn submission_filter(tenant: &TenantContext, id: &SubmissionId) -> Document {
    doc! {
        "tenant_id": tenant.tenant_id().as_str(),
        "submitter": &id.submitter,
        "submission_id": &id.submission_id,
    }
}

/// The submission selector plus a manifest ID.
pub(super) fn manifest_filter(
    tenant: &TenantContext,
    id: &SubmissionId,
    manifest_id: &str,
) -> Document {
    let mut filter = submission_filter(tenant, id);
    filter.insert("manifest_id", manifest_id);
    filter
}

/// The read preference of the reads that ask whether a tenant purge has run
/// (#2310): whether a reindex page's resources, a batch's manifest or a lease's
/// manifest is still there. The primary is where the purge's delete was
/// acknowledged. A read from a secondary could still see the document after the
/// purge, and the writer would leave its rows behind (or the lease check would
/// answer wrongly). Callers also set read concern `local`, so a URI-level
/// `readConcernLevel` that lags acknowledged writes cannot hold the answer back.
pub(super) fn primary_selection() -> mongodb::options::SelectionCriteria {
    mongodb::options::SelectionCriteria::ReadPreference(mongodb::options::ReadPreference::Primary)
}

/// How long a write that is counted in [`ManifestWritesInFlight`] keeps the
/// lost-lease answer for a purged manifest back. A write whose command hangs
/// longer than this no longer holds the manifest's job open (#2310).
const MANIFEST_WRITE_GRACE: StdDuration = StdDuration::from_secs(300);

/// The writes of each manifest that are running on this backend instance,
/// counted per manifest id.
///
/// This is not a job registry and says nothing about another instance: a
/// writer on another instance is not seen here, and it removes its own rows
/// when its command returns (see `MongoBackend::ingest_batch`). It exists
/// for one reason. The submit worker drops the batch it has in flight as soon as
/// its lease keeper reports the lease lost, and a dropped batch cannot run the
/// manifest check that removes what it wrote. A tenant purge deletes the
/// manifest, which is what makes the keeper's next heartbeat match nothing, so
/// while a write of the manifest runs on this instance, the backend answers
/// that heartbeat (and the progress writes that end a sibling file) as if the
/// lease were still held, and says it is lost only after the write has
/// returned. The worker is always on the same instance as the batch it runs.
///
/// A write that hangs would hold the answer back for ever, so the answer is
/// held back for [`MANIFEST_WRITE_GRACE`] after the manifest's most recent
/// write began, and no longer, whether or not the write has returned.
#[derive(Default)]
pub(super) struct ManifestWritesInFlight {
    /// Running writes per manifest id, with when the latest of them began.
    /// Held only for the few instructions that read or change it, never across
    /// an `await`.
    counts: std::sync::Mutex<HashMap<String, (usize, tokio::time::Instant)>>,
    /// Woken when the last running write of a manifest returns.
    idle: tokio::sync::Notify,
}

/// A write of one manifest, counted as running until this is dropped.
pub(super) struct ManifestWriteGuard<'a> {
    registry: &'a ManifestWritesInFlight,
    manifest_id: String,
}

impl ManifestWritesInFlight {
    /// Counts a write of `manifest_id` as running until the guard is dropped.
    pub(super) fn enter(&self, manifest_id: &str) -> ManifestWriteGuard<'_> {
        let now = tokio::time::Instant::now();
        let mut counts = self
            .counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = counts.entry(manifest_id.to_string()).or_insert((0, now));
        entry.0 += 1;
        entry.1 = now;
        ManifestWriteGuard {
            registry: self,
            manifest_id: manifest_id.to_string(),
        }
    }

    /// Whether a write of `manifest_id` is running and began less than
    /// [`MANIFEST_WRITE_GRACE`] ago.
    pub(super) fn running(&self, manifest_id: &str) -> bool {
        self.held_until(manifest_id).is_some()
    }

    /// Returns when no write of `manifest_id` is running any more, or when the
    /// grace of the latest one is over.
    pub(super) async fn settled(&self, manifest_id: &str) {
        loop {
            // Created before the state is read: a guard dropped between the
            // two wakes it all the same.
            let idle = std::pin::pin!(self.idle.notified());
            let Some(until) = self.held_until(manifest_id) else {
                return;
            };
            let _ = tokio::time::timeout_at(until, idle).await;
        }
    }

    /// When the grace of the latest running write of `manifest_id` ends, or
    /// `None` when none is running or the grace is over.
    fn held_until(&self, manifest_id: &str) -> Option<tokio::time::Instant> {
        let counts = self
            .counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (running, began) = counts.get(manifest_id)?;
        let until = *began + MANIFEST_WRITE_GRACE;
        (*running > 0 && tokio::time::Instant::now() < until).then_some(until)
    }
}

impl Drop for ManifestWriteGuard<'_> {
    fn drop(&mut self) {
        let last = {
            let mut counts = self
                .registry
                .counts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match counts.get_mut(&self.manifest_id) {
                Some(entry) if entry.0 > 1 => {
                    entry.0 -= 1;
                    false
                }
                Some(_) => {
                    counts.remove(&self.manifest_id);
                    true
                }
                None => false,
            }
        };
        if last {
            self.registry.idle.notify_waiters();
        }
    }
}

/// The manifest selector plus the lease's worker + fencing token — the guard
/// that makes a zombie worker's write affect zero documents.
fn fenced_filter(lease: &ManifestLease) -> Document {
    let mut filter = manifest_filter(&lease.tenant, &lease.submission_id, &lease.manifest_id);
    filter.insert("worker_id", lease.worker_id.as_str());
    filter.insert("fencing_token", lease.fencing_token as i64);
    filter
}

/// What says that a manifest owes a search-index rebuild of `resource_types`.
fn index_pending_fields(resource_types: &[String]) -> Document {
    doc! { "index_pending": true, "index_pending_types": resource_types }
}

/// The update that makes a manifest `completed`.
fn completed_fields() -> Document {
    doc! {
        "status": ManifestStatus::Completed.to_string(),
        "worker_id": null,
        "lease_expiry": null,
        // Nothing fetches for a finished manifest (GHSA-g93p-8hm6-4f25).
        "file_request_headers": null,
        "file_encryption_key": null,
    }
}

/// The update that makes a manifest `failed`.
fn failed_fields(error_message: &str) -> Document {
    doc! {
        "status": ManifestStatus::Failed.to_string(),
        "error_message": error_message,
        "worker_id": null,
        "lease_expiry": null,
        "file_request_headers": null,
        "file_encryption_key": null,
    }
}

/// Selects the tenant's rebuild checkpoint. The compound `_id` is built only
/// here.
fn checkpoint_filter(tenant_id: &str) -> Document {
    doc! { "_id": { "tenant_id": tenant_id } }
}

/// [`checkpoint_filter`], matching only while `run_id` owns the checkpoint.
fn owned_checkpoint_filter(tenant_id: &str, run_id: &str) -> Document {
    let mut filter = checkpoint_filter(tenant_id);
    filter.insert("run_id", run_id);
    filter
}

/// The checkpoint as it is stored. The two parts are JSON strings, like the
/// other JSON of this module. `manifest_ids` repeats the scope's, so marking a
/// manifest can delete the checkpoint that names it in one command, also when
/// another build wrote the scope.
fn checkpoint_document(tenant_id: &str, checkpoint: &ReindexCheckpoint) -> StorageResult<Document> {
    let mut document = owned_checkpoint_filter(tenant_id, &checkpoint.run_id);
    document.insert("scope", checkpoint.encode_scope()?);
    document.insert(
        "progress",
        ReindexCheckpoint::encode_progress(&checkpoint.progress)?,
    );
    document.insert(
        "manifest_ids",
        checkpoint
            .scope
            .manifest_ids
            .iter()
            .cloned()
            .collect::<Vec<_>>(),
    );
    Ok(document)
}

/// Runs a command on the checkpoints under the settings store's retry policy.
async fn retry_checkpoint<T, F, Fut>(op: F) -> mongodb::error::Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = mongodb::error::Result<T>>,
{
    retry_transient_with(&SETTINGS_RETRY, None, REINDEX_CHECKPOINTS_COLLECTION, op)
        .await
        .result
}

/// Turns a refusal for lack of privileges into `refused`. Under a role that
/// lists HFS's collections and predates this one no checkpoint can be stored,
/// so there is none to read or delete, and recording the marker, a purge or a
/// `clearOnly` run must not fail because of it.
fn unless_refused<T>(result: mongodb::error::Result<T>, refused: T) -> mongodb::error::Result<T> {
    match result {
        // 13 is `Unauthorized`; Atlas answers 8000.
        Err(error)
            if matches!(error.kind.as_ref(), mongodb::error::ErrorKind::Command(command)
                if matches!(command.code, 13 | 8000)) =>
        {
            tracing::warn!(
                error = %error,
                "the database role needs find, insert, update and remove on {REINDEX_CHECKPOINTS_COLLECTION}; without them an interrupted search index rebuild starts over"
            );
            Ok(refused)
        }
        other => other,
    }
}

/// Reads back [`checkpoint_document`]. `None` when this build cannot read it.
fn decode_checkpoint(document: &Document) -> Option<ReindexCheckpoint> {
    ReindexCheckpoint::decode(
        document.get_str("run_id").ok()?,
        document.get_str("scope").ok()?,
        document.get_str("progress").ok()?,
    )
}

/// Rebuilds a full-access `TenantContext` from a stored `tenant_id`.
///
/// The worker and cleanup paths resolve documents before any request context
/// exists, exactly as the SQLite/Postgres job stores do.
fn tenant_from_id(tenant_id: &str) -> TenantContext {
    TenantContext::new(TenantId::new(tenant_id), TenantPermissions::full_access())
}

fn decode_manifest(doc: &Document) -> StorageResult<SubmissionManifest> {
    let manifest_id = doc
        .get_str("manifest_id")
        .map_err(|e| internal_error(format!("manifest missing manifest_id: {e}")))?
        .to_string();
    let status: ManifestStatus = doc
        .get_str("status")
        .unwrap_or("pending")
        .parse()
        .map_err(|e: String| internal_error(e))?;
    Ok(SubmissionManifest {
        manifest_id,
        manifest_url: opt_str(doc, "manifest_url"),
        replaces_manifest_url: opt_str(doc, "replaces_manifest_url"),
        status,
        added_at: opt_time(doc, "added_at").unwrap_or_else(Utc::now),
        lease_expiry: opt_time(doc, "lease_expiry"),
        total_entries: doc.get_i64("total_entries").unwrap_or(0).max(0) as u64,
        processed_entries: doc.get_i64("processed_entries").unwrap_or(0).max(0) as u64,
        failed_entries: doc.get_i64("failed_entries").unwrap_or(0).max(0) as u64,
        bytes_processed: doc.get_i64("bytes_processed").unwrap_or(0).max(0) as u64,
        bytes_total: doc.get_i64("bytes_total").unwrap_or(0).max(0) as u64,
        // Absent on documents written before #953, and an unrecognized value
        // from a newer writer degrades to `None` rather than failing the read —
        // the phase is cosmetic, so it must never break a status poll.
        phase: opt_str(doc, "phase").and_then(|s| s.parse::<ManifestPhase>().ok()),
        files_done: doc.get_i64("files_done").unwrap_or(0).max(0) as u64,
        files_total: doc.get_i64("files_total").unwrap_or(0).max(0) as u64,
    })
}

/// One submission's manifest counters, summed by [`MongoBackend::manifest_totals`].
///
/// These are the same counters `list_manifests` reports, so the submission
/// summary and the per-manifest progress agree. They are maintained per
/// committed batch (plus the worker's deltas for file-level failures and
/// unindexed entries), not recomputed from receipts.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct ManifestTotals {
    manifests: u64,
    total: u64,
    processed: u64,
    failed: u64,
    skipped: u64,
}

impl ManifestTotals {
    fn from_group(group: &Document) -> Self {
        Self {
            manifests: bson_count(group, "manifests"),
            total: bson_count(group, "total"),
            processed: bson_count(group, "processed"),
            failed: bson_count(group, "failed"),
            skipped: bson_count(group, "skipped"),
        }
    }
}

/// A non-negative count from a numeric BSON field of any width.
///
/// `$sum` returns an `int32` while the total fits and widens to `int64` (or a
/// `double` on mixed input), so a strict `get_i64` would read small sums as 0.
fn bson_count(doc: &Document, key: &str) -> u64 {
    match doc.get(key) {
        Some(Bson::Int32(n)) => (*n).max(0) as u64,
        Some(Bson::Int64(n)) => (*n).max(0) as u64,
        Some(Bson::Double(n)) if n.is_finite() && *n > 0.0 => *n as u64,
        _ => 0,
    }
}

/// Manifest field holding `[{ file_url, max_line }]`: per input file, the
/// highest line already charged to the manifest's counters (#1127).
///
/// An array of sub-documents rather than a map keyed by URL, because BSON
/// forbids `.` and `$` in keys and URLs routinely contain both.
const FILE_PROGRESS_FIELD: &str = "file_progress";

/// How many compare-and-swap rounds [`MongoBackend::charge_batch`] runs before
/// giving up. Each lost round means another writer advanced the same file, so
/// this is only reached under pathological contention.
const FILE_CHARGE_ATTEMPTS: usize = 32;

/// What one batch adds to its manifest's counters.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct BatchTally {
    entries: i64,
    succeeded: i64,
    failed: i64,
    skipped: i64,
    /// The highest line charged so far, this batch included.
    last_line: i64,
}

impl BatchTally {
    /// Tallies the entries of `results` whose line lies beyond `counted`, the
    /// highest line an earlier pass over the same file already charged.
    /// `None` charges every entry.
    fn beyond(results: &[BulkEntryResult], counted: Option<u64>) -> Self {
        let floor = counted.unwrap_or(0);
        let mut tally = Self {
            last_line: i64::try_from(floor).unwrap_or(i64::MAX),
            ..Self::default()
        };
        for result in results
            .iter()
            .filter(|r| counted.is_none_or(|c| r.line_number > c))
        {
            tally.entries += 1;
            match result.outcome {
                BulkEntryOutcome::Success => tally.succeeded += 1,
                // Skipped lines are neither processed nor failed; counted apart
                // so the submission summary can report them without receipts.
                BulkEntryOutcome::Skipped => tally.skipped += 1,
                _ if result.is_error() => tally.failed += 1,
                _ => {}
            }
            tally.last_line = tally
                .last_line
                .max(i64::try_from(result.line_number).unwrap_or(i64::MAX));
        }
        tally
    }

    /// The `$inc` body charging this tally. `last_processed_line` advances by
    /// the entries newly charged (#969, #954).
    fn counters(&self) -> Document {
        doc! {
            "total_entries": self.entries,
            "processed_entries": self.succeeded,
            "failed_entries": self.failed,
            "skipped_entries": self.skipped,
            "last_processed_line": self.entries,
        }
    }
}

/// The `max_line` recorded for `file_url` on a manifest document, or `None`
/// when no pass over that file has been charged yet.
fn recorded_max_line(manifest: &Document, file_url: &str) -> Option<i64> {
    manifest
        .get_array(FILE_PROGRESS_FIELD)
        .ok()?
        .iter()
        .filter_map(Bson::as_document)
        .find(|entry| entry.get_str("file_url").ok() == Some(file_url))
        .map(entry_max_line)
}

/// The per-file progress entries of a manifest document as `(file URL,
/// highest charged line, completed)` rows (#1610), in a stable order.
fn file_progress_rows(manifest: &Document) -> Vec<(String, u64, bool)> {
    let mut rows: Vec<(String, u64, bool)> = manifest
        .get_array(FILE_PROGRESS_FIELD)
        .map(|entries| {
            entries
                .iter()
                .filter_map(Bson::as_document)
                .filter_map(|entry| {
                    let url = entry.get_str("file_url").ok()?;
                    Some((
                        url.to_string(),
                        entry_max_line(entry).max(0) as u64,
                        entry.get_bool("completed").unwrap_or(false),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    rows.sort();
    rows
}

/// The `max_line` of one progress entry, whichever numeric type the driver
/// stored it as.
fn entry_max_line(entry: &Document) -> i64 {
    match entry.get("max_line") {
        Some(Bson::Int32(n)) => i64::from(*n),
        Some(Bson::Int64(n)) => *n,
        Some(Bson::Double(n)) if n.is_finite() => *n as i64,
        _ => 0,
    }
}

/// The guarded filter and update that charge `tally` for `file_url`, given the
/// `counted` line read beforehand.
///
/// The filter only matches while the file's progress is still what was read
/// (`counted`, or no entry at all), so a concurrent writer that got there first
/// turns this into a no-op the caller detects and retries.
fn file_charge(
    manifest: Document,
    file_url: &str,
    counted: Option<i64>,
    tally: &BatchTally,
) -> (Document, Document) {
    let mut filter = manifest;
    let update = match counted {
        Some(prior) => {
            filter.insert(
                FILE_PROGRESS_FIELD,
                doc! { "$elemMatch": { "file_url": file_url, "max_line": prior } },
            );
            doc! {
                "$set": {
                    format!("{FILE_PROGRESS_FIELD}.$.max_line"): tally.last_line,
                    "attempts": 0_i64,
                },
                "$inc": tally.counters(),
            }
        }
        None => {
            filter.insert(
                format!("{FILE_PROGRESS_FIELD}.file_url"),
                doc! { "$ne": file_url },
            );
            doc! {
                "$push": {
                    FILE_PROGRESS_FIELD: { "file_url": file_url, "max_line": tally.last_line },
                },
                "$inc": tally.counters(),
                "$set": { "attempts": 0_i64 },
            }
        }
    };
    (filter, update)
}

/// Builds a [`SubmissionSummary`] from a submission document and its manifests'
/// summed counters.
fn submission_summary(
    document: &Document,
    id: SubmissionId,
    totals: &ManifestTotals,
) -> StorageResult<SubmissionSummary> {
    let status: SubmissionStatus = document
        .get_str("status")
        .unwrap_or("in-progress")
        .parse()
        .map_err(|e: String| internal_error(e))?;
    Ok(SubmissionSummary {
        id,
        status,
        created_at: opt_time(document, "created_at").unwrap_or_else(Utc::now),
        updated_at: opt_time(document, "updated_at").unwrap_or_else(Utc::now),
        completed_at: opt_time(document, "completed_at"),
        manifest_count: u32::try_from(totals.manifests).unwrap_or(u32::MAX),
        total_entries: totals.total,
        success_count: totals.processed,
        error_count: totals.failed,
        skipped_count: totals.skipped,
        metadata: opt_json(document, "metadata"),
    })
}

fn decode_entry_result(doc: &Document) -> BulkEntryResult {
    let outcome: BulkEntryOutcome = doc
        .get_str("outcome")
        .unwrap_or("processing-error")
        .parse()
        .unwrap_or(BulkEntryOutcome::ProcessingError);
    BulkEntryResult {
        line_number: doc.get_i64("line_number").unwrap_or(0).max(0) as u64,
        resource_type: doc
            .get_str("resource_type")
            .unwrap_or("Resource")
            .to_string(),
        resource_id: opt_str(doc, "resource_id"),
        created: doc.get_bool("created").unwrap_or(false),
        unchanged: false,
        outcome,
        operation_outcome: opt_json(doc, "operation_outcome"),
    }
}

/// Decodes a receipt together with its stored `(file_url, line_number)`
/// identity, the key receipt pages continue from.
///
/// Every receipt has carried both fields since MongoDB hosted `$bulk-submit`
/// (#521), so one without them — or with a negative line — is corrupt. It is an
/// error rather than a default: a keyset cursor built from an invented identity
/// would silently skip or repeat receipts.
fn decode_paged_entry_result(doc: &Document) -> StorageResult<PagedEntryResult> {
    let file_url = doc
        .get_str("file_url")
        .map_err(|e| internal_error(format!("entry result missing file_url: {e}")))?
        .to_string();
    let line = doc
        .get_i64("line_number")
        .map_err(|e| internal_error(format!("entry result missing line_number: {e}")))?;
    let line_number = u64::try_from(line)
        .map_err(|_| internal_error("Negative stored receipt line number".to_string()))?;
    let mut result = decode_entry_result(doc);
    result.line_number = line_number;
    Ok(PagedEntryResult {
        result,
        stored_identity: Some(EntryResultCursor {
            file_url,
            line_number,
        }),
    })
}

fn decode_change(doc: &Document) -> SubmissionChange {
    let change_type: ChangeType = doc
        .get_str("change_type")
        .unwrap_or("create")
        .parse()
        .unwrap_or(ChangeType::Create);
    SubmissionChange {
        change_id: doc.get_str("change_id").unwrap_or_default().to_string(),
        manifest_id: doc.get_str("manifest_id").unwrap_or_default().to_string(),
        change_type,
        resource_type: doc.get_str("resource_type").unwrap_or_default().to_string(),
        resource_id: doc.get_str("resource_id").unwrap_or_default().to_string(),
        previous_version: opt_str(doc, "previous_version"),
        new_version: doc.get_str("new_version").unwrap_or_default().to_string(),
        previous_content: opt_json(doc, "previous_content"),
        changed_at: opt_time(doc, "changed_at").unwrap_or_else(Utc::now),
    }
}

impl MongoBackend {
    async fn submissions(&self) -> StorageResult<Collection<Document>> {
        Ok(self
            .get_database()
            .await?
            .collection(SUBMISSIONS_COLLECTION))
    }

    async fn manifests(&self) -> StorageResult<Collection<Document>> {
        Ok(self.get_database().await?.collection(MANIFESTS_COLLECTION))
    }

    async fn reindex_checkpoints(&self) -> StorageResult<Collection<Document>> {
        Ok(self
            .get_database()
            .await?
            .collection(REINDEX_CHECKPOINTS_COLLECTION))
    }

    /// Deletes the tenant's rebuild checkpoint, whoever owns it, because its
    /// progress no longer holds: the tenant or a type was purged, or index rows
    /// were cleared. A running rebuild stops saving, since its next save matches
    /// nothing.
    pub(super) async fn discard_reindex_checkpoint(&self, tenant_id: &str) -> StorageResult<()> {
        self.delete_reindex_checkpoint(checkpoint_filter(tenant_id))
            .await?;
        Ok(())
    }

    /// Deletes the tenant's rebuild checkpoint if it covers the leased manifest,
    /// whose resources may have been rewritten behind its cursor.
    async fn discard_reindex_checkpoint_naming(&self, lease: &ManifestLease) -> StorageResult<()> {
        let mut filter = checkpoint_filter(lease.tenant.tenant_id().as_str());
        filter.insert("manifest_ids", lease.manifest_id.as_str());
        self.delete_reindex_checkpoint(filter).await?;
        Ok(())
    }

    async fn delete_reindex_checkpoint(&self, filter: Document) -> StorageResult<u64> {
        let checkpoints = self.reindex_checkpoints().await?;
        let deleted =
            retry_checkpoint(|| async { checkpoints.delete_one(filter.clone()).await }).await;
        unless_refused(deleted.map(|result| result.deleted_count), 0)
            .map_err(|e| internal_error(format!("delete reindex checkpoint: {e}")))
    }

    async fn entry_results(&self) -> StorageResult<Collection<Document>> {
        Ok(self
            .get_database()
            .await?
            .collection(ENTRY_RESULTS_COLLECTION))
    }

    async fn submission_changes(&self) -> StorageResult<Collection<Document>> {
        Ok(self.get_database().await?.collection(CHANGES_COLLECTION))
    }

    async fn submit_files(&self) -> StorageResult<Collection<Document>> {
        Ok(self
            .get_database()
            .await?
            .collection(SUBMIT_FILES_COLLECTION))
    }

    async fn submit_locks(&self) -> StorageResult<Collection<Document>> {
        Ok(self
            .get_database()
            .await?
            .collection(SUBMIT_LOCKS_COLLECTION))
    }

    /// Loads a submission document, or `SubmissionNotFound`.
    async fn load_submission_doc(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<Document> {
        self.submissions()
            .await?
            .find_one(submission_filter(tenant, id))
            .await
            .or_query_error("read submission")?
            .ok_or_else(|| {
                StorageError::BulkSubmit(BulkSubmitError::SubmissionNotFound {
                    submitter: id.submitter.clone(),
                    submission_id: id.submission_id.clone(),
                })
            })
    }

    /// Bumps a submission's `updated_at` (the TTL cleanup scan reads it).
    async fn touch_submission(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<()> {
        let submissions = self.submissions().await?;
        let filter = submission_filter(tenant, id);
        or_exhausted(
            "touch submission",
            retry_transient_with(&BULK_INGEST_RETRY, None, "touch submission", || async {
                submissions
                    .update_one(
                        filter.clone(),
                        doc! { "$set": { "updated_at": to_bson_time(Utc::now()) } },
                    )
                    .await
            })
            .await,
        )?;
        Ok(())
    }

    /// Charges one committed batch to its manifest's counters.
    ///
    /// Counters accumulate across runs and never move backwards (#969), but a
    /// line of a file is charged only once: the manifest's `file_progress`
    /// array remembers the highest line already counted per file URL, and a
    /// re-walk of that file (lost lease, reclaim, whole-file retry) adds only
    /// the lines beyond it. Without that, every pass added the whole file again
    /// and `total_entries` reported a multiple of the manifest (#1127). Callers
    /// without a file URL have no line identity to key on and keep plain
    /// accumulation.
    ///
    /// The progress lives on the manifest document itself, so raising
    /// `max_line` and `$inc`-ing the counters is one atomic single-document
    /// update, it needs no index or cleanup of its own, and it goes wherever
    /// the manifest goes. Two writers on the same file are serialized by a
    /// compare-and-swap on the `max_line` that was read: the loser matches
    /// nothing, re-reads, and charges only what is still uncounted. The same
    /// guard makes a retry after a lost acknowledgement charge nothing twice.
    async fn charge_batch(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_id: &str,
        results: &[BulkEntryResult],
        options: &BulkProcessingOptions,
    ) -> StorageResult<()> {
        let manifests = self.manifests().await?;
        let cancel = options.cancel.as_ref();
        let filter = manifest_filter(tenant, submission_id, manifest_id);

        let Some(file_url) = options.file_url.as_deref() else {
            let tally = BatchTally::beyond(results, None);
            if tally.entries == 0 {
                return Ok(());
            }
            // Not idempotent: an attempt whose acknowledgement was lost
            // double-counts this batch on retry. Accepted for callers without
            // a file URL — the receipts stay authoritative.
            let update = doc! { "$inc": tally.counters() };
            or_exhausted(
                "update manifest counts",
                retry_transient_with(
                    &BULK_INGEST_RETRY,
                    cancel,
                    "update manifest counts",
                    || async { manifests.update_one(filter.clone(), update.clone()).await },
                )
                .await,
            )?;
            return Ok(());
        };

        let projection = doc! {
            FILE_PROGRESS_FIELD: { "$elemMatch": { "file_url": file_url } },
        };
        for _ in 0..FILE_CHARGE_ATTEMPTS {
            let manifest = or_exhausted(
                "read file progress",
                retry_transient_with(&BULK_INGEST_RETRY, cancel, "read file progress", || async {
                    manifests
                        .find_one(filter.clone())
                        .projection(projection.clone())
                        .await
                })
                .await,
            )?;
            // A manifest that is gone has nothing to charge, exactly as the
            // unconditional update used to match nothing.
            let Some(manifest) = manifest else {
                return Ok(());
            };
            let counted = recorded_max_line(&manifest, file_url);
            let tally = BatchTally::beyond(results, counted.map(|c| c.max(0) as u64));
            if tally.entries == 0 {
                return Ok(());
            }
            let (guarded, update) = file_charge(filter.clone(), file_url, counted, &tally);
            let applied = or_exhausted(
                "update manifest counts",
                retry_transient_with(
                    &BULK_INGEST_RETRY,
                    cancel,
                    "update manifest counts",
                    || async { manifests.update_one(guarded.clone(), update.clone()).await },
                )
                .await,
            )?;
            if applied.matched_count > 0 {
                return Ok(());
            }
        }
        Err(internal_error(format!(
            "update manifest counts: file progress for {file_url} kept changing \
             after {FILE_CHARGE_ATTEMPTS} attempts"
        )))
    }

    /// The submissions with a manifest `filter` matches, over all tenants, as one
    /// condition on `bulk_submissions` per tenant and submitter: an id says nothing
    /// without them.
    async fn submissions_with_manifests(&self, filter: Document) -> StorageResult<Vec<Document>> {
        let cursor = self
            .manifests()
            .await?
            .aggregate([
                doc! { "$match": filter },
                doc! { "$group": {
                    "_id": { "tenant_id": "$tenant_id", "submitter": "$submitter" },
                    "ids": { "$addToSet": "$submission_id" },
                } },
            ])
            .await
            .map_err(|e| internal_error(format!("list submissions with live manifests: {e}")))?;
        Ok(collect(cursor)
            .await?
            .into_iter()
            .filter_map(|group| {
                let mut submissions = group.get_document("_id").ok()?.clone();
                submissions.insert(
                    "submission_id",
                    doc! { "$in": group.get_array("ids").ok()? },
                );
                Some(submissions)
            })
            .collect())
    }

    /// Sums the manifest counters per submission for every manifest `filter`
    /// matches, keyed by `(submitter, submission_id)`.
    ///
    /// The filter always starts with `tenant_id` (and usually the submitter and
    /// submission), so the `$match` rides `idx_bulk_manifests_id`. `$sum` of a
    /// field a document lacks adds nothing, so manifests written before
    /// `skipped_entries` existed simply report no skips.
    async fn manifest_totals(
        &self,
        filter: Document,
    ) -> StorageResult<HashMap<(String, String), ManifestTotals>> {
        let pipeline = vec![
            doc! { "$match": filter },
            doc! { "$group": {
                "_id": { "submitter": "$submitter", "submission_id": "$submission_id" },
                "manifests": { "$sum": 1_i32 },
                "total": { "$sum": "$total_entries" },
                "processed": { "$sum": "$processed_entries" },
                "failed": { "$sum": "$failed_entries" },
                "skipped": { "$sum": "$skipped_entries" },
            }},
        ];
        let cursor = self
            .manifests()
            .await?
            .aggregate(pipeline)
            .await
            .or_query_error("sum manifest counters")?;
        let mut out = HashMap::new();
        for group in collect(cursor).await? {
            let Ok(key) = group.get_document("_id") else {
                continue;
            };
            let (Ok(submitter), Ok(submission_id)) =
                (key.get_str("submitter"), key.get_str("submission_id"))
            else {
                continue;
            };
            out.insert(
                (submitter.to_string(), submission_id.to_string()),
                ManifestTotals::from_group(&group),
            );
        }
        Ok(out)
    }

    /// Counts entry results for a submission (optionally one manifest), grouped
    /// into the outcome buckets `get_entry_counts` reports.
    ///
    /// Four `count_documents` over a collection holding one document per
    /// ingested line: fine for one manifest's receipt summary, far too slow for
    /// a status poll. `get_submission` reads the manifest counters instead
    /// ([`ManifestTotals`], #998, #1127).
    async fn count_outcomes(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
        manifest_id: Option<&str>,
    ) -> StorageResult<EntryCountSummary> {
        let results = self.entry_results().await?;
        let base = match manifest_id {
            Some(m) => manifest_filter(tenant, id, m),
            None => submission_filter(tenant, id),
        };

        let mut counts = [0u64; 4];
        for (slot, outcome) in [
            BulkEntryOutcome::Success,
            BulkEntryOutcome::ValidationError,
            BulkEntryOutcome::ProcessingError,
            BulkEntryOutcome::Skipped,
        ]
        .into_iter()
        .enumerate()
        {
            let mut filter = base.clone();
            filter.insert("outcome", outcome.to_string());
            counts[slot] = results
                .count_documents(filter)
                .await
                .or_query_error("count entry results")?;
        }

        let mut summary = EntryCountSummary::new();
        summary.success = counts[0];
        summary.validation_error = counts[1];
        summary.processing_error = counts[2];
        summary.skipped = counts[3];
        summary.total =
            summary.success + summary.validation_error + summary.processing_error + summary.skipped;
        Ok(summary)
    }

    /// The rollback-log document for one change.
    ///
    /// Shared with the batched ingest (#1000), which writes a whole batch's
    /// changes in one `insert` instead of one per entry, so both paths record a
    /// change identically by construction.
    pub(super) fn change_document(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        change: &SubmissionChange,
    ) -> StorageResult<Document> {
        let previous_content = match &change.previous_content {
            Some(v) => Some(json_string(v)?),
            None => None,
        };
        let mut document = submission_filter(tenant, submission_id);
        document.insert("change_id", &change.change_id);
        document.insert("manifest_id", &change.manifest_id);
        document.insert("change_type", change.change_type.to_string());
        document.insert("resource_type", &change.resource_type);
        document.insert("resource_id", &change.resource_id);
        document.insert("previous_version", change.previous_version.as_deref());
        document.insert("new_version", &change.new_version);
        document.insert("previous_content", previous_content);
        document.insert("changed_at", to_bson_time(change.changed_at));
        Ok(document)
    }

    /// One receipt split into its key and its payload.
    ///
    /// Keyed by `(manifest, file_url, line_number)`: line numbers restart in
    /// every manifest output file, so without the file every file after the
    /// first collides with the first (#457). The key is what the batched
    /// insert's unique index (`idx_bulk_entry_results_line`) rejects a second
    /// time, and what the upsert fallback then matches on.
    fn entry_result_parts(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_id: &str,
        file_url: &str,
        result: &BulkEntryResult,
    ) -> StorageResult<(Document, Document)> {
        let mut key = manifest_filter(tenant, submission_id, manifest_id);
        key.insert("file_url", file_url);
        key.insert("line_number", result.line_number as i64);

        let operation_outcome = match &result.operation_outcome {
            Some(v) => Some(json_string(v)?),
            None => None,
        };
        let fields = doc! {
            "resource_type": &result.resource_type,
            "resource_id": result.resource_id.as_deref(),
            "created": result.created,
            "outcome": result.outcome.to_string(),
            "operation_outcome": operation_outcome,
        };
        Ok((key, fields))
    }

    /// One receipt as the document the batched `insert` writes: its key
    /// fields followed by its payload — the same fields an upsert of
    /// [`Self::entry_result_statement`] leaves behind.
    pub(super) fn entry_result_document(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_id: &str,
        file_url: &str,
        result: &BulkEntryResult,
    ) -> StorageResult<Document> {
        let (mut document, fields) =
            self.entry_result_parts(tenant, submission_id, manifest_id, file_url, result)?;
        document.extend(fields);
        Ok(document)
    }

    /// One receipt as an `update` statement (`q`/`u`/`upsert`), so a batch
    /// sends every receipt that already exists in one command.
    ///
    /// The upsert is what makes a worker re-fetching a whole file after a
    /// transient failure overwrite its own earlier rows instead of
    /// duplicating them.
    pub(super) fn entry_result_statement(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_id: &str,
        file_url: &str,
        result: &BulkEntryResult,
    ) -> StorageResult<Document> {
        let (key, fields) =
            self.entry_result_parts(tenant, submission_id, manifest_id, file_url, result)?;
        let update = doc! {
            "$set": fields,
            "$setOnInsert": key.clone(),
        };

        Ok(doc! {
            "q": key,
            "u": update,
            "upsert": true,
            "multi": false,
        })
    }

    /// Applies a fenced `$set`/`$inc` to the leased manifest, reporting
    /// `LeaseLost` when the guard matches nothing.
    async fn fenced_update(
        &self,
        lease: &ManifestLease,
        update: Document,
    ) -> Result<(), LeaseError> {
        self.fenced_update_filtered(lease, fenced_filter(lease), update)
            .await
    }

    /// [`Self::fenced_update`] with `status: processing` added to the guard, for
    /// the two writes that settle a manifest's final outcome.
    ///
    /// `abort_submission` moves in-flight manifests to `failed` without clearing
    /// `worker_id`/`fencing_token`, so the lease fence alone would let a worker
    /// finishing just after an abort rewrite that verdict. With the status in the
    /// guard the write matches nothing and the caller sees `LeaseLost`, which
    /// callers already read as "someone else owns the outcome" (#968).
    async fn fenced_update_while_processing(
        &self,
        lease: &ManifestLease,
        update: Document,
    ) -> Result<(), LeaseError> {
        let mut filter = fenced_filter(lease);
        filter.insert("status", ManifestStatus::Processing.to_string());
        self.fenced_update_filtered(lease, filter, update).await
    }

    /// Shared body of the fenced updates: apply `update` under `filter`, and
    /// report `LeaseLost` when the guard matches nothing.
    async fn fenced_update_filtered(
        &self,
        lease: &ManifestLease,
        filter: Document,
        update: Document,
    ) -> Result<(), LeaseError> {
        let manifests = self.manifests().await.map_err(LeaseError::Storage)?;
        let result = manifests
            .update_one(filter, update)
            .await
            .map_err(|e| LeaseError::Storage(internal_error(format!("fenced update: {e}"))))?;
        if result.matched_count == 0 {
            Err(lease_lost(lease))
        } else {
            Ok(())
        }
    }

    /// Whether the leased manifest's document is gone, read from the primary at
    /// read concern `local` so that a tenant purge's acknowledged delete is
    /// always seen (see [`primary_selection`]). A read that fails answers
    /// `false`, which leaves the caller's answer as it was before this check
    /// existed.
    async fn manifest_is_gone(&self, lease: &ManifestLease) -> bool {
        let Ok(manifests) = self.manifests().await else {
            return false;
        };
        match manifests
            .find_one(manifest_filter(
                &lease.tenant,
                &lease.submission_id,
                &lease.manifest_id,
            ))
            .projection(doc! { "_id": 1 })
            .selection_criteria(primary_selection())
            .read_concern(mongodb::options::ReadConcern::local())
            .await
        {
            Ok(found) => found.is_none(),
            Err(e) => {
                tracing::debug!(
                    manifest = %lease.manifest_id,
                    error = %e,
                    "could not check whether the manifest is gone; treating it as there"
                );
                false
            }
        }
    }

    /// Whether a fenced write that matched nothing did so because the manifest
    /// was purged under a write of it that is still running on this instance
    /// (see [`ManifestWritesInFlight`]). With no such write running there is no
    /// round trip.
    async fn purged_under_running_writes(&self, lease: &ManifestLease) -> bool {
        self.manifest_writes.running(&lease.manifest_id) && self.manifest_is_gone(lease).await
    }

    /// For the progress writes that end a file of the manifest: a `LeaseLost`
    /// for a purged manifest is held back until the writes of the manifest that
    /// are running on this instance have returned, so that the worker, which
    /// turns it into a drop of the sibling files' batches, drops none that is
    /// still writing (#2310). Any other result is returned as it is.
    async fn settle_purged_manifest_writes(
        &self,
        lease: &ManifestLease,
        result: Result<(), LeaseError>,
    ) -> Result<(), LeaseError> {
        if matches!(result, Err(LeaseError::LeaseLost { .. }))
            && self.purged_under_running_writes(lease).await
        {
            self.manifest_writes.settled(&lease.manifest_id).await;
        }
        result
    }
}

#[async_trait]
impl BulkSubmitProvider for MongoBackend {
    async fn create_submission(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
        metadata: Option<Value>,
    ) -> StorageResult<SubmissionSummary> {
        let submissions = self.submissions().await?;
        let filter = submission_filter(tenant, id);

        if submissions
            .find_one(filter.clone())
            .await
            .or_query_error("check duplicate submission")?
            .is_some()
        {
            return Err(StorageError::BulkSubmit(
                BulkSubmitError::DuplicateSubmission {
                    submitter: id.submitter.clone(),
                    submission_id: id.submission_id.clone(),
                },
            ));
        }

        let now = Utc::now();
        let metadata_json = match &metadata {
            Some(v) => Some(json_string(v)?),
            None => None,
        };
        let mut document = filter;
        document.insert("status", SubmissionStatus::InProgress.to_string());
        document.insert("created_at", to_bson_time(now));
        document.insert("updated_at", to_bson_time(now));
        document.insert("metadata", metadata_json);

        submissions
            .insert_one(document)
            .await
            .map_err(|e| internal_error(format!("create submission: {e}")))?;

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
        let Some(document) = self
            .submissions()
            .await?
            .find_one(submission_filter(tenant, id))
            .await
            .or_query_error("read submission")?
        else {
            return Ok(None);
        };

        // One aggregate over this submission's manifest documents, never a scan
        // of `bulk_entry_results`: the status poll and the lease keeper's
        // submission watch call this every few seconds, and four
        // `count_documents` over 11 M receipts took 26 s (#998).
        let totals = self
            .manifest_totals(submission_filter(tenant, id))
            .await?
            .remove(&(id.submitter.clone(), id.submission_id.clone()))
            .unwrap_or_default();
        submission_summary(&document, id.clone(), &totals).map(Some)
    }

    /// Reads only the submission document's `status` field.
    ///
    /// The trait default goes through [`get_submission`](Self::get_submission),
    /// whose summary counts every receipt document of the submission four
    /// times over (`count_outcomes`). At 11M receipts that is ~26s per call —
    /// and this method is on every hot path that only needs the status: the
    /// `$bulk-submit-status` poll, the status-only kick-off behind *Mark
    /// completed*, and the lease keeper's 3s abort watch (#998). One indexed
    /// point read instead.
    async fn get_submission_status(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<Option<SubmissionStatus>> {
        let Some(document) = self
            .submissions()
            .await?
            .find_one(submission_filter(tenant, id))
            .projection(doc! { "_id": 0, "status": 1 })
            .await
            .or_query_error("read submission status")?
        else {
            return Ok(None);
        };
        document
            .get_str("status")
            .unwrap_or("in-progress")
            .parse()
            .map(Some)
            .map_err(|e: String| internal_error(e))
    }

    async fn list_submissions(
        &self,
        tenant: &TenantContext,
        submitter: Option<&str>,
        status: Option<SubmissionStatus>,
        limit: u32,
        offset: u32,
    ) -> StorageResult<Vec<SubmissionSummary>> {
        let mut filter = doc! { "tenant_id": tenant.tenant_id().as_str() };
        if let Some(submitter) = submitter {
            filter.insert("submitter", submitter);
        }
        if let Some(status) = status {
            filter.insert("status", status.to_string());
        }

        let options = FindOptions::builder()
            .sort(doc! { "created_at": -1_i32 })
            .skip(Some(offset as u64))
            .limit(Some(limit as i64))
            .build();
        let cursor = self
            .submissions()
            .await?
            .find(filter)
            .with_options(options)
            .await
            .or_query_error("list submissions")?;

        let page: Vec<(SubmissionId, Document)> = collect(cursor)
            .await?
            .into_iter()
            .filter_map(|document| {
                let id = SubmissionId::new(
                    document.get_str("submitter").ok()?,
                    document.get_str("submission_id").ok()?,
                );
                Some((id, document))
            })
            .collect();
        if page.is_empty() {
            return Ok(Vec::new());
        }

        // One aggregate for the whole page instead of a `get_submission` per
        // row. Matching on both key fields keeps the `$match` on the
        // `idx_bulk_manifests_id` prefix; the cross product of the two `$in`
        // lists can also match another submitter's same-named submission, which
        // the group key keeps apart and the lookup below ignores.
        let mut submitters: Vec<&str> = page.iter().map(|(id, _)| id.submitter.as_str()).collect();
        submitters.sort_unstable();
        submitters.dedup();
        let submission_ids: Vec<&str> = page
            .iter()
            .map(|(id, _)| id.submission_id.as_str())
            .collect();
        let mut totals = self
            .manifest_totals(doc! {
                "tenant_id": tenant.tenant_id().as_str(),
                "submitter": { "$in": submitters },
                "submission_id": { "$in": submission_ids },
            })
            .await?;

        page.into_iter()
            .map(|(id, document)| {
                let key = (id.submitter.clone(), id.submission_id.clone());
                let manifest_totals = totals.remove(&key).unwrap_or_default();
                submission_summary(&document, id, &manifest_totals)
            })
            .collect()
    }

    async fn complete_submission(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<()> {
        let document = self.load_submission_doc(tenant, id).await?;
        if document.get_str("status").unwrap_or_default()
            != SubmissionStatus::InProgress.to_string()
        {
            return Err(StorageError::BulkSubmit(BulkSubmitError::AlreadyComplete {
                submission_id: id.submission_id.clone(),
            }));
        }

        let now = to_bson_time(Utc::now());
        self.submissions()
            .await?
            .update_one(
                submission_filter(tenant, id),
                doc! { "$set": {
                    "status": SubmissionStatus::Complete.to_string(),
                    "completed_at": now,
                    "updated_at": now,
                }},
            )
            .await
            .map_err(|e| internal_error(format!("complete submission: {e}")))?;
        Ok(())
    }

    async fn abort_submission(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
        reason: &str,
    ) -> StorageResult<u64> {
        let document = self.load_submission_doc(tenant, id).await?;
        if document.get_str("status").unwrap_or_default()
            != SubmissionStatus::InProgress.to_string()
        {
            return Err(StorageError::BulkSubmit(BulkSubmitError::AlreadyComplete {
                submission_id: id.submission_id.clone(),
            }));
        }

        let manifests = self.manifests().await?;
        let mut pending_filter = submission_filter(tenant, id);
        pending_filter.insert(
            "status",
            doc! { "$in": [
                ManifestStatus::Pending.to_string(),
                ManifestStatus::Processing.to_string(),
            ]},
        );
        let pending = manifests
            .count_documents(pending_filter.clone())
            .await
            .or_query_error("count pending manifests")?;
        manifests
            .update_many(
                pending_filter,
                // An aborted manifest is never fetched for again, so its
                // fetch credentials go with it (GHSA-g93p-8hm6-4f25).
                doc! { "$set": {
                    "status": ManifestStatus::Failed.to_string(),
                    "file_request_headers": null,
                    "file_encryption_key": null,
                }},
            )
            .await
            .map_err(|e| internal_error(format!("fail pending manifests: {e}")))?;

        let now = to_bson_time(Utc::now());
        self.submissions()
            .await?
            .update_one(
                submission_filter(tenant, id),
                doc! { "$set": {
                    "status": SubmissionStatus::Aborted.to_string(),
                    "abort_reason": reason,
                    "completed_at": now,
                    "updated_at": now,
                }},
            )
            .await
            .map_err(|e| internal_error(format!("abort submission: {e}")))?;

        Ok(pending)
    }

    async fn add_manifest(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_url: Option<&str>,
        replaces_manifest_url: Option<&str>,
    ) -> StorageResult<SubmissionManifest> {
        let document = self.load_submission_doc(tenant, submission_id).await?;
        let status = document.get_str("status").unwrap_or("in-progress");
        if status == SubmissionStatus::Aborted.to_string() {
            return Err(StorageError::BulkSubmit(BulkSubmitError::Aborted {
                submission_id: submission_id.submission_id.clone(),
                reason: opt_str(&document, "abort_reason").unwrap_or_else(|| "aborted".to_string()),
            }));
        }
        if status != SubmissionStatus::InProgress.to_string() {
            return Err(StorageError::BulkSubmit(BulkSubmitError::InvalidState {
                submission_id: submission_id.submission_id.clone(),
                expected: SubmissionStatus::InProgress.to_string(),
                actual: status.to_string(),
            }));
        }

        let manifest = SubmissionManifest {
            manifest_id: Uuid::new_v4().to_string(),
            manifest_url: manifest_url.map(str::to_string),
            replaces_manifest_url: replaces_manifest_url.map(str::to_string),
            status: ManifestStatus::Pending,
            added_at: Utc::now(),
            total_entries: 0,
            processed_entries: 0,
            failed_entries: 0,
            lease_expiry: None,
            bytes_processed: 0,
            bytes_total: 0,
            phase: None,
            files_done: 0,
            files_total: 0,
        };

        let mut document = manifest_filter(tenant, submission_id, &manifest.manifest_id);
        document.insert("manifest_url", manifest.manifest_url.as_deref());
        document.insert(
            "replaces_manifest_url",
            manifest.replaces_manifest_url.as_deref(),
        );
        document.insert("status", manifest.status.to_string());
        document.insert("added_at", to_bson_time(manifest.added_at));
        document.insert("total_entries", 0_i64);
        document.insert("processed_entries", 0_i64);
        document.insert("failed_entries", 0_i64);
        document.insert("skipped_entries", 0_i64);
        document.insert("fencing_token", 0_i64);
        document.insert("last_processed_line", 0_i64);
        document.insert("bytes_processed", 0_i64);
        document.insert("bytes_total", 0_i64);
        // `phase` is deliberately left absent until a worker claims the manifest.
        document.insert("files_done", 0_i64);
        document.insert("files_total", 0_i64);

        self.manifests()
            .await?
            .insert_one(document)
            .await
            .map_err(|e| internal_error(format!("add manifest: {e}")))?;
        self.touch_submission(tenant, submission_id).await?;

        Ok(manifest)
    }

    async fn get_manifest(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_id: &str,
    ) -> StorageResult<Option<SubmissionManifest>> {
        let found = self
            .manifests()
            .await?
            .find_one(manifest_filter(tenant, submission_id, manifest_id))
            .await
            .or_query_error("read manifest")?;
        found.as_ref().map(decode_manifest).transpose()
    }

    async fn list_manifests(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
    ) -> StorageResult<Vec<SubmissionManifest>> {
        let options = FindOptions::builder()
            .sort(doc! { "added_at": 1_i32 })
            .build();
        let cursor = self
            .manifests()
            .await?
            .find(submission_filter(tenant, submission_id))
            .with_options(options)
            .await
            .or_query_error("list manifests")?;
        collect(cursor).await?.iter().map(decode_manifest).collect()
    }

    async fn process_entries(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_id: &str,
        entries: Vec<NdjsonEntry>,
        options: &BulkProcessingOptions,
    ) -> StorageResult<Vec<BulkEntryResult>> {
        self.process_entries_ticketed(
            tenant,
            submission_id,
            manifest_id,
            entries,
            options,
            BatchTicket::unsequenced(),
        )
        .await
    }

    /// MongoDB takes no locks and has no transaction here (standalone
    /// `mongod`): batches of one file may run as wide as the stream driver
    /// is configured, bounded only by the driver's connection pool, on
    /// which every command queues.
    fn max_batch_writers(&self) -> u32 {
        64
    }

    /// One batch of a file stream (see [`crate::core::bulk_submit_stream`]).
    ///
    /// The writes — `ingest_batch` through the receipts — run concurrently
    /// with the file's other batches in flight; the driver guarantees no two
    /// of them share a resource id, so the pre-read / plan / insert of one
    /// resource is never raced. `charge_batch` is the step that reads the
    /// file's `max_line` and charges only the lines above it, so it runs in
    /// batch order inside the [`crate::core::bulk_submit_stream::ChargeTurn`].
    /// A refused turn leaves the batch written but uncharged — exactly the
    /// state a crash between the writes and `charge_batch` leaves today — and
    /// the next run of the manifest re-walks it from the watermark.
    async fn process_entries_ticketed(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_id: &str,
        entries: Vec<NdjsonEntry>,
        options: &BulkProcessingOptions,
        ticket: BatchTicket,
    ) -> StorageResult<Vec<BulkEntryResult>> {
        // Counted as running before the manifest is read (#2310). A heartbeat
        // that finds no write of this manifest running ran before this batch's
        // read below, and if that heartbeat saw a purged manifest, the read
        // finds it gone too, so the batch writes nothing. Every concurrent
        // batch of the file holds its own guard.
        let _in_flight = self.manifest_writes.enter(manifest_id);
        // Nothing is locked: the next batch of the file may start at once.
        ticket.began();
        let manifests = self.manifests().await?;
        let cancel = options.cancel.as_ref();
        let filter = manifest_filter(tenant, submission_id, manifest_id);
        let overhead_span = perf::span(Phase::BatchOverhead);
        let present = or_exhausted(
            "load manifest",
            retry_transient_with(&BULK_INGEST_RETRY, cancel, "load manifest", || async {
                manifests.find_one(filter.clone()).await
            })
            .await,
        )?;
        if present.is_none() {
            return Err(StorageError::BulkSubmit(
                BulkSubmitError::ManifestNotFound {
                    submission_id: submission_id.submission_id.clone(),
                    manifest_id: manifest_id.to_string(),
                },
            ));
        }

        // A promotion, not a reset: this runs on *every* batch, so without the
        // `pending`/`processing` guard the batch that lands right after
        // `abort_submission` moved the manifest to `failed` would quietly put
        // it back to `processing` and the abort would read as if it had never
        // happened (#968).
        let mut promote = manifest_filter(tenant, submission_id, manifest_id);
        promote.insert(
            "status",
            doc! { "$in": [
                ManifestStatus::Pending.to_string(),
                ManifestStatus::Processing.to_string(),
            ]},
        );
        or_exhausted(
            "mark manifest processing",
            retry_transient_with(
                &BULK_INGEST_RETRY,
                cancel,
                "mark manifest processing",
                || async {
                    manifests
                        .update_one(
                            promote.clone(),
                            doc! { "$set": { "status": ManifestStatus::Processing.to_string() } },
                        )
                        .await
                },
            )
            .await,
        )?;

        drop(overhead_span);

        // One batch, a fixed number of commands (#1000). The per-entry pipeline
        // this replaces made ~9 round trips per resource, which held ingest at
        // ~60 resources/s with the server 68 % idle.
        let outcome = {
            let _span = perf::span(Phase::Entry);
            self.ingest_batch(tenant, submission_id, manifest_id, &entries, options)
                .await?
        };
        // The batch's writes are in: report them before the max-errors return
        // and the counter update below (#1078). The planner hands over the
        // resources it wrote when an observer asked for them, so the index
        // sink of a composite deployment indexes from memory instead of
        // re-reading every id from the primary (#1127).
        options
            .notify_batch_committed(
                tenant,
                submission_id,
                manifest_id,
                &outcome.results,
                &outcome.resources,
            )
            .await;
        let BatchOutcome {
            results,
            error_count,
            aborted_on_max_errors,
            ..
        } = outcome;

        // Charged before the max-errors return: the aborting batch's receipts
        // are already written, so its counts belong in the summary too (#1127).
        // And in file order (the turn): `charge_batch` counts only the lines
        // above the file's recorded `max_line`.
        let turn = ticket.wait_charge().await?;
        {
            let _span = perf::span(Phase::Commit);
            self.charge_batch(tenant, submission_id, manifest_id, &results, options)
                .await?;
            self.touch_submission(tenant, submission_id).await?;
        }
        turn.complete();

        if aborted_on_max_errors {
            tracing::debug!(
                submission_id = %submission_id.submission_id,
                manifest_id,
                error_count,
                max_errors = options.max_errors,
                "bulk submit batch stopped at max errors"
            );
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
                    invalid_entry_result_page("Receipt cursor line exceeds MongoDB int64 range")
                })?,
            )),
            Some(EntryResultContinuation::Offset(_) | EntryResultContinuation::Listing(_)) => {
                return Err(invalid_entry_result_page(
                    "MongoDB receipt pages require a keyset continuation",
                ));
            }
        };
        let mut filter = manifest_filter(tenant, submission_id, manifest_id);
        if let Some(outcome) = outcome_filter {
            filter.insert("outcome", outcome.to_string());
        }
        // Strictly after the last stored identity. Each branch is a bounded
        // range on an index ending in `(file_url, line_number)`, so a page costs
        // the same at any depth — unlike `skip`, which rescanned every earlier
        // receipt on every page (#1046).
        if let Some((file_url, line)) = after {
            filter.insert(
                "$or",
                vec![
                    doc! { "file_url": { "$gt": file_url } },
                    doc! { "file_url": file_url, "line_number": { "$gt": line } },
                ],
            );
        }
        // The key order both receipt indexes end in, so no page needs a blocking
        // in-memory sort. The old `{line_number, file_url}` order could not use
        // either index.
        let options = FindOptions::builder()
            .sort(doc! { "file_url": 1_i32, "line_number": 1_i32 })
            .limit(Some(i64::from(limit)))
            .build();
        let cursor = self
            .entry_results()
            .await?
            .find(filter)
            .with_options(options)
            .await
            .or_query_error("query entry results")?;
        let entries = collect(cursor)
            .await?
            .iter()
            .map(decode_paged_entry_result)
            .collect::<StorageResult<Vec<_>>>()?;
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
        self.count_outcomes(tenant, submission_id, Some(manifest_id))
            .await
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
        let results = self.entry_results().await?;
        let mut affected = 0u64;
        for entry in entries {
            let mut filter = manifest_filter(tenant, submission_id, manifest_id);
            filter.insert("resource_type", &entry.resource_type);
            filter.insert("resource_id", &entry.resource_id);
            let operation_outcome = json_string(&entry.operation_outcome)?;
            let update = doc! {
                "$set": {
                    "outcome": BulkEntryOutcome::ProcessingError.to_string(),
                    "operation_outcome": operation_outcome,
                }
            };
            let result = results
                .update_many(filter, update)
                .await
                .map_err(|e| internal_error(format!("mark entry unindexed: {e}")))?;
            affected += result.modified_count;
        }
        Ok(affected)
    }
}

#[async_trait]
impl StreamingBulkSubmitProvider for MongoBackend {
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
impl BulkSubmitRollbackProvider for MongoBackend {
    async fn record_change(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        change: &SubmissionChange,
    ) -> StorageResult<()> {
        let document = self.change_document(tenant, submission_id, change)?;
        self.submission_changes()
            .await?
            .insert_one(document)
            .await
            .map_err(|e| internal_error(format!("record change: {e}")))?;
        Ok(())
    }

    async fn list_changes(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        limit: u32,
        offset: u32,
    ) -> StorageResult<Vec<SubmissionChange>> {
        let options = FindOptions::builder()
            .sort(doc! { "changed_at": -1_i32 })
            .skip(Some(offset as u64))
            .limit(Some(limit as i64))
            .build();
        let cursor = self
            .submission_changes()
            .await?
            .find(submission_filter(tenant, submission_id))
            .with_options(options)
            .await
            .or_query_error("list changes")?;
        Ok(collect(cursor).await?.iter().map(decode_change).collect())
    }

    async fn rollback_change(
        &self,
        tenant: &TenantContext,
        _submission_id: &SubmissionId,
        change: &SubmissionChange,
    ) -> StorageResult<bool> {
        match change.change_type {
            ChangeType::Create => match self
                .delete(tenant, &change.resource_type, &change.resource_id)
                .await
            {
                Ok(())
                | Err(StorageError::Resource(ResourceError::NotFound { .. }))
                | Err(StorageError::Resource(ResourceError::Gone { .. })) => Ok(true),
                Err(e) => Err(e),
            },
            ChangeType::Update => {
                let Some(previous_content) = &change.previous_content else {
                    return Ok(false);
                };
                match self
                    .read(tenant, &change.resource_type, &change.resource_id)
                    .await?
                {
                    Some(current) => {
                        self.update_verbatim(tenant, &current, previous_content.clone())
                            .await?;
                        Ok(true)
                    }
                    None => Ok(false),
                }
            }
        }
    }
}

/// What one compare-and-swap on a claim candidate came to.
enum ClaimAttempt {
    Claimed(ManifestLease),
    /// Another worker changed the manifest between the scan and the swap.
    Lost,
    /// Not claimable at all: a malformed row, or a submission that stopped
    /// being ingestable.
    Skipped,
}

impl MongoBackend {
    /// The oldest [`CLAIM_CANDIDATES`] manifests matching `filter`, read from
    /// the primary at read concern `local` so claims acknowledged under the
    /// lock are always visible regardless of URI read preference/concern.
    async fn claim_candidates(&self, filter: Document) -> StorageResult<Vec<Document>> {
        let options = FindOptions::builder()
            .sort(doc! { "added_at": 1_i32 })
            .limit(Some(CLAIM_CANDIDATES))
            .build();
        let cursor = self
            .manifests()
            .await?
            .find(filter)
            .with_options(options)
            .selection_criteria(primary_selection())
            .read_concern(ReadConcern::local())
            .await
            .or_query_error("scan claimable manifests")?;
        collect(cursor).await
    }

    /// Tries to take the lease on one scanned candidate.
    async fn try_claim(
        &self,
        candidate: &Document,
        worker_id: &WorkerId,
        lease_expiry: DateTime<Utc>,
        lease_duration: StdDuration,
    ) -> StorageResult<ClaimAttempt> {
        let manifests = self.manifests().await?;
        let (Ok(tenant_id), Ok(submitter), Ok(submission_id), Ok(manifest_id)) = (
            candidate.get_str("tenant_id"),
            candidate.get_str("submitter"),
            candidate.get_str("submission_id"),
            candidate.get_str("manifest_id"),
        ) else {
            return Ok(ClaimAttempt::Skipped);
        };
        let tenant = tenant_from_id(tenant_id);
        let id = SubmissionId::new(submitter, submission_id);

        // `complete` is admitted alongside `in-progress`: it means the
        // submitter will send no further manifests, not that already
        // registered ones should be dropped. `aborted` stays excluded.
        let submission_status = self
            .submissions()
            .await?
            .find_one(submission_filter(&tenant, &id))
            .projection(doc! { "status": 1 })
            .selection_criteria(primary_selection())
            .read_concern(ReadConcern::local())
            .await
            .or_query_error("read submission for claim")?
            .and_then(|d| opt_str(&d, "status"));
        let admissible = matches!(
            submission_status.as_deref(),
            Some("in-progress") | Some("complete")
        );
        if !admissible {
            return Ok(ClaimAttempt::Skipped);
        }

        // CAS on the exact document we read: another worker that claimed it
        // in between bumped `fencing_token`, so our filter matches nothing.
        let token = candidate.get_i64("fencing_token").unwrap_or(0);
        let status = candidate.get_str("status").unwrap_or("pending").to_string();
        let mut guard = manifest_filter(&tenant, &id, manifest_id);
        guard.insert("fencing_token", token);
        guard.insert("status", status);

        let claimed = manifests
            .find_one_and_update(
                guard,
                doc! {
                    "$set": {
                        "status": ManifestStatus::Processing.to_string(),
                        "worker_id": worker_id.as_str(),
                        "lease_expiry": to_bson_time(lease_expiry),
                    },
                    "$inc": { "fencing_token": 1_i64, "attempts": 1_i64 },
                },
            )
            .return_document(ReturnDocument::After)
            .await
            .map_err(|e| internal_error(format!("claim manifest: {e}")))?;

        let Some(claimed) = claimed else {
            return Ok(ClaimAttempt::Lost);
        };
        Ok(ClaimAttempt::Claimed(ManifestLease {
            tenant,
            submission_id: id,
            manifest_id: manifest_id.to_string(),
            worker_id: worker_id.clone(),
            lease_expiry,
            lease_duration,
            fencing_token: claimed.get_i64("fencing_token").unwrap_or(token + 1).max(0) as u64,
            attempt: u32::try_from(claimed.get_i64("attempts").unwrap_or(1)).unwrap_or(u32::MAX),
        }))
    }
}

fn eligible_manifest_filter(now: DateTime<Utc>) -> Document {
    // Eligible: has something to fetch, and is either untouched or held by a
    // worker that stopped heartbeating. A `processing` manifest with no lease
    // is not eligible: a synchronous `process_entries` caller is ingesting it
    // right now, having promoted it from `pending` without taking a lease
    // (#1530). `$lt` never matches a null or missing `lease_expiry`.
    doc! {
        "manifest_url": { "$ne": null },
        "$or": [
            { "status": ManifestStatus::Pending.to_string() },
            {
                "status": ManifestStatus::Processing.to_string(),
                "lease_expiry": { "$lt": to_bson_time(now) },
            },
        ],
    }
}

impl MongoBackend {
    /// Ensures the single sentinel lock document exists in `bulk_submit_locks`
    /// with an already-expired lease so steady-state acquisition uses a plain
    /// non-upserting `findOneAndUpdate` (zero `E11000` errors under contention).
    async fn seed_claim_lock(&self, locks: &Collection<Document>) -> StorageResult<bool> {
        let seed = doc! {
            "_id": CLAIM_LOCK_ID,
            "owner": "",
            "lease_expiry": BsonDateTime::from_millis(0),
        };
        match locks.insert_one(seed).await {
            Ok(_) => {
                self.submit_claim_lock_seeded.store(true, Ordering::Relaxed);
                Ok(true)
            }
            Err(e) if mongodb_error_code(&e) == Some(DUPLICATE_KEY_CODE) => {
                self.submit_claim_lock_seeded.store(true, Ordering::Relaxed);
                Ok(false)
            }
            Err(e) => Err(e).or_query_error("seed submit claim lock"),
        }
    }

    /// Acquires a short-lived single-document lease on `bulk_submit_locks` so
    /// claims across separate server instances serialize their `distinct` +
    /// candidate scan + CAS swap without requiring multi-document transactions.
    ///
    /// Expiry is evaluated and written with MongoDB server time (`$$NOW`), so
    /// clock skew across server instances cannot steal a live lock. The lease
    /// is bounded by [`CLAIM_LOCK_TTL_SECS`] without renewal: if a holder
    /// stalls longer than the TTL, another instance can take over (per-manifest
    /// CAS still guarantees at-most-once manifest claiming).
    ///
    /// Returns `Ok(None)` if [`CLAIM_LOCK_WAIT_BUDGET`] expires so the caller
    /// defers to its next poll rather than claiming unlocked.
    async fn acquire_claim_lock(&self) -> StorageResult<Option<String>> {
        let locks = self.submit_locks().await?;
        let token = Uuid::new_v4().to_string();
        let start = tokio::time::Instant::now();
        let deadline = start + CLAIM_LOCK_WAIT_BUDGET;
        let mut backoff_ms: u64 = 5;
        let mut checked_missing = false;

        // Compare and compute lease expiry on the primary's server clock (`$$NOW`)
        // to eliminate cross-instance wall-clock skew on the short 5 s TTL.
        let filter = doc! {
            "_id": CLAIM_LOCK_ID,
            "$expr": {
                "$lt": [
                    { "$ifNull": ["$lease_expiry", BsonDateTime::from_millis(0)] },
                    "$$NOW",
                ],
            },
        };
        let update = vec![doc! {
            "$set": {
                "owner": &token,
                "lease_expiry": { "$add": ["$$NOW", CLAIM_LOCK_TTL_SECS * 1000] },
            },
        }];

        loop {
            let acquired = locks
                .find_one_and_update(filter.clone(), update.clone())
                .await
                .or_query_error("acquire submit claim lock")?;
            if acquired.is_some() {
                self.submit_claim_lock_seeded.store(true, Ordering::Relaxed);
                return Ok(Some(token));
            }

            if !self.submit_claim_lock_seeded.load(Ordering::Relaxed)
                && self.seed_claim_lock(&locks).await?
            {
                // Newly inserted sentinel is already expired; acquire immediately.
                continue;
            }

            if !checked_missing
                && tokio::time::Instant::now().saturating_duration_since(start)
                    >= StdDuration::from_millis(50)
            {
                checked_missing = true;
                let exists = locks
                    .find_one(doc! { "_id": CLAIM_LOCK_ID })
                    .projection(doc! { "_id": 1 })
                    .selection_criteria(primary_selection())
                    .read_concern(ReadConcern::local())
                    .await
                    .or_query_error("check submit claim lock document")?
                    .is_some();
                if !exists {
                    self.submit_claim_lock_seeded
                        .store(false, Ordering::Relaxed);
                    if self.seed_claim_lock(&locks).await? {
                        continue;
                    }
                }
            }

            if tokio::time::Instant::now() >= deadline {
                tracing::warn!(
                    wait_ms = CLAIM_LOCK_WAIT_BUDGET.as_millis() as u64,
                    "timed out waiting for MongoDB bulk-submit claim lock; deferring to next poll"
                );
                return Ok(None);
            }
            let jitter_ms = u64::from(Uuid::new_v4().as_bytes()[0] % 8);
            tokio::time::sleep(StdDuration::from_millis(backoff_ms + jitter_ms)).await;
            backoff_ms = (backoff_ms + 5).min(25);
        }
    }

    async fn release_claim_lock(&self, token: &str) {
        let locks = match self.submit_locks().await {
            Ok(locks) => locks,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "failed to open bulk_submit_locks for release; lock will expire after TTL"
                );
                return;
            }
        };
        if let Err(e) = locks
            .update_one(
                doc! { "_id": CLAIM_LOCK_ID, "owner": token },
                doc! { "$set": { "lease_expiry": BsonDateTime::from_millis(0) } },
            )
            .await
        {
            tracing::warn!(
                error = %e,
                "failed to release MongoDB bulk-submit claim lock; lock will expire after TTL"
            );
        }
    }

    async fn claim_next_manifest_locked(
        &self,
        worker_id: &WorkerId,
        lease_duration: StdDuration,
    ) -> StorageResult<Option<ManifestLease>> {
        let manifests = self.manifests().await?;
        // Read after the lock: a lease another worker took while this one
        // waited must count as live below.
        let now = Utc::now();
        // Rounded to what BSON stores, so the expiry the worker reasons about is
        // exactly the one a reclaiming worker compares against.
        let lease_expiry = now_at_bson_precision()
            + chrono::Duration::from_std(lease_duration)
                .unwrap_or_else(|_| chrono::Duration::seconds(60));

        let eligible = eligible_manifest_filter(now);
        // A tenant that already holds a live lease waits behind the tenants
        // that hold none: one tenant's slow origins cannot take every worker
        // while another tenant's manifests queue. Arrival order within each
        // group.
        let mut busy_tenants: std::collections::HashSet<String> = manifests
            .distinct(
                "tenant_id",
                doc! {
                    "status": ManifestStatus::Processing.to_string(),
                    "lease_expiry": { "$gte": to_bson_time(now) },
                },
            )
            .selection_criteria(primary_selection())
            .read_concern(ReadConcern::local())
            .await
            .or_query_error("list tenants holding a live lease")?
            .into_iter()
            .filter_map(|value| value.as_str().map(str::to_string))
            .collect();

        // First the tenants with nothing in flight. They are selected in the
        // query, not sorted to the front of one window: a busy tenant with
        // more than `CLAIM_CANDIDATES` manifests queued would otherwise fill
        // the window and hide everyone behind it.
        //
        // The claim lock above serializes `distinct` and the swap across
        // workers; losing a swap still marks that tenant busy if a manifest
        // changes concurrently (for example during a rolling deploy or after
        // a lock TTL expiry).
        for _ in 0..IDLE_TENANT_SCANS {
            let mut idle = eligible.clone();
            idle.insert(
                "tenant_id",
                doc! { "$nin": busy_tenants.iter().cloned().collect::<Vec<_>>() },
            );
            let scans_every_tenant = busy_tenants.is_empty();
            let mut lost_a_swap = false;
            for candidate in self.claim_candidates(idle).await? {
                let Ok(tenant_id) = candidate.get_str("tenant_id") else {
                    continue;
                };
                if busy_tenants.contains(tenant_id) {
                    continue;
                }
                match self
                    .try_claim(&candidate, worker_id, lease_expiry, lease_duration)
                    .await?
                {
                    ClaimAttempt::Claimed(lease) => return Ok(Some(lease)),
                    ClaimAttempt::Lost => {
                        busy_tenants.insert(tenant_id.to_string());
                        lost_a_swap = true;
                    }
                    ClaimAttempt::Skipped => {}
                }
            }
            if !lost_a_swap {
                if scans_every_tenant {
                    return Ok(None);
                }
                break;
            }
        }

        // Only tenants with work in flight are left waiting: arrival order.
        for candidate in self.claim_candidates(eligible).await? {
            if let ClaimAttempt::Claimed(lease) = self
                .try_claim(&candidate, worker_id, lease_expiry, lease_duration)
                .await?
            {
                return Ok(Some(lease));
            }
        }

        Ok(None)
    }
}

#[async_trait]
impl SubmitClaimStrategy for MongoBackend {
    async fn claim_next_manifest(
        &self,
        worker_id: &WorkerId,
        lease_duration: StdDuration,
    ) -> StorageResult<Option<ManifestLease>> {
        // Serialize workers sharing this backend in memory, mirroring SQLite's
        // claim lock and PostgreSQL's `pg_advisory_xact_lock`. Without a lock
        // spanning `distinct` and `claim_candidates`, a second worker whose
        // `distinct` ran before the first worker's CAS swap can run its
        // candidate scan *after* the swap, skip the already-claimed head of
        // the busy tenant's backlog, and claim the busy tenant's second
        // manifest with no CAS conflict.
        let _local_guard = self.submit_claim_lock.lock().await;

        // Fast path for idle polls: an empty queue costs one primary index
        // probe and zero lock writes.
        let manifests = self.manifests().await?;
        if manifests
            .find_one(eligible_manifest_filter(Utc::now()))
            .projection(doc! { "_id": 1 })
            .selection_criteria(primary_selection())
            .read_concern(ReadConcern::local())
            .await
            .or_query_error("probe claimable manifests")?
            .is_none()
        {
            return Ok(None);
        }

        let Some(lock_token) = self.acquire_claim_lock().await? else {
            return Ok(None);
        };
        let outcome = self
            .claim_next_manifest_locked(worker_id, lease_duration)
            .await;
        self.release_claim_lock(&lock_token).await;
        outcome
    }

    async fn heartbeat(&self, lease: &ManifestLease) -> Result<DateTime<Utc>, LeaseError> {
        let new_expiry = from_bson_time(&to_bson_time(lease.renewed_expiry()));
        let renewed = self
            .fenced_update(
                lease,
                doc! { "$set": { "lease_expiry": to_bson_time(new_expiry) } },
            )
            .await;
        match renewed {
            Ok(()) => Ok(new_expiry),
            // A tenant purge deleted the manifest under a batch (or an artifact
            // record) of it that is still writing on this instance. The worker
            // drops the work it has in flight when its keeper reports the lease
            // lost, and work that is dropped cannot run the check that removes
            // what it wrote, so the lease is reported lost only once the work
            // has returned (#2310). Nothing is extended, the document is gone;
            // the keeper only learns it has a next wake-up. A fence that
            // another worker moved on a manifest that still exists is not
            // this case and is lost at once.
            Err(lost @ LeaseError::LeaseLost { .. }) => {
                if self.purged_under_running_writes(lease).await {
                    Ok(new_expiry)
                } else {
                    Err(lost)
                }
            }
            Err(e) => Err(e),
        }
    }

    async fn release(&self, lease: ManifestLease) -> StorageResult<bool> {
        let mut filter = fenced_filter(&lease);
        filter.insert("status", ManifestStatus::Processing.to_string());
        let released = self
            .manifests()
            .await?
            .update_one(
                filter,
                doc! {
                    "$set": {
                        "status": ManifestStatus::Pending.to_string(),
                        "worker_id": null,
                        "lease_expiry": null,
                    },
                    "$inc": { "attempts": -1_i64 },
                },
            )
            .await
            .map_err(|e| internal_error(format!("release manifest lease: {e}")))?;
        Ok(released.modified_count == 1)
    }
}

impl MongoBackend {
    /// Counts submissions with work in flight, for one tenant or, with
    /// `None`, across all tenants.
    async fn active_submission_count(&self, tenant_id: Option<&str>) -> StorageResult<u64> {
        type Key = (String, String, String);
        let key_of = |d: &Document| -> Option<Key> {
            Some((
                opt_str(d, "tenant_id")?,
                opt_str(d, "submitter")?,
                opt_str(d, "submission_id")?,
            ))
        };
        let key_doc = |(tenant_id, submitter, submission_id): &Key| {
            doc! {
                "tenant_id": tenant_id,
                "submitter": submitter,
                "submission_id": submission_id,
            }
        };
        let scoped = |mut filter: Document| {
            if let Some(tenant_id) = tenant_id {
                filter.insert("tenant_id", tenant_id);
            }
            filter
        };

        // Submissions with a manifest still pending or processing, read
        // through the `status`-prefixed claim index.
        let cursor = self
            .manifests()
            .await?
            .find(scoped(doc! { "status": { "$in": [
                ManifestStatus::Pending.to_string(),
                ManifestStatus::Processing.to_string(),
            ] } }))
            .projection(doc! { "_id": 0, "tenant_id": 1, "submitter": 1, "submission_id": 1 })
            .await
            .map_err(|e| internal_error(format!("count active submissions: {e}")))?;
        let live: HashSet<Key> = collect(cursor).await?.iter().filter_map(key_of).collect();

        // Open submissions: one counts with a live manifest, or with no
        // manifests at all (awaiting its first kick-off). With every manifest
        // terminal it is drained and holds no place.
        let cursor = self
            .submissions()
            .await?
            .find(scoped(
                doc! { "status": SubmissionStatus::InProgress.to_string() },
            ))
            .await
            .map_err(|e| internal_error(format!("count active submissions: {e}")))?;
        let open: Vec<Key> = collect(cursor).await?.iter().filter_map(key_of).collect();
        let idle: Vec<&Key> = open.iter().filter(|key| !live.contains(*key)).collect();
        let mut active = (open.len() - idle.len()) as u64;
        if !idle.is_empty() {
            let has_manifests: HashSet<Key> = {
                let cursor = self
                    .manifests()
                    .await?
                    .find(doc! { "$or": idle.iter().map(|key| key_doc(key)).collect::<Vec<_>>() })
                    .projection(
                        doc! { "_id": 0, "tenant_id": 1, "submitter": 1, "submission_id": 1 },
                    )
                    .await
                    .map_err(|e| internal_error(format!("count active submissions: {e}")))?;
                collect(cursor).await?.iter().filter_map(key_of).collect()
            };
            active += idle
                .iter()
                .filter(|key| !has_manifests.contains(**key))
                .count() as u64;
        }

        // A `complete` submission still holds its place while a manifest of
        // its is live: the kick-off that closed it may have queued that
        // manifest in the same request, and the worker claims it all the
        // same. Looked up from the live manifests, so that completed
        // submissions kept until the TTL sweep cost nothing here.
        let open: HashSet<&Key> = open.iter().collect();
        let closed_candidates: Vec<Document> = live
            .iter()
            .filter(|key| !open.contains(key))
            .map(key_doc)
            .collect();
        if !closed_candidates.is_empty() {
            active += self
                .submissions()
                .await?
                .count_documents(doc! {
                    "status": SubmissionStatus::Complete.to_string(),
                    "$or": closed_candidates,
                })
                .await
                .map_err(|e| internal_error(format!("count active submissions: {e}")))?;
        }
        Ok(active)
    }
}

#[async_trait]
impl SubmitWorkerStorage for MongoBackend {
    /// #1125: the marker that says this manifest still owes a search-index
    /// rebuild, with the types it covers (#1283). It lives on the manifest
    /// document, so it survives a restart that loses the in-process job map.
    /// The types are stored because deriving them again would read every
    /// `bulk_entry_results` document of the manifest.
    async fn mark_manifest_index_pending(
        &self,
        lease: &ManifestLease,
        resource_types: &[String],
    ) -> StorageResult<()> {
        // The checkpoint goes first: a stop in between must not leave the marker
        // next to progress that skips the manifest's resources.
        self.discard_reindex_checkpoint_naming(lease).await?;
        self.manifests()
            .await?
            .update_one(
                manifest_filter(&lease.tenant, &lease.submission_id, &lease.manifest_id),
                doc! { "$set": index_pending_fields(resource_types) },
            )
            .await
            .map_err(|e| internal_error(format!("mark index pending: {e}")))?;
        Ok(())
    }

    fn records_index_pending(&self) -> bool {
        true
    }

    async fn clear_manifest_index_pending(
        &self,
        tenant: &TenantContext,
        manifest_id: &str,
    ) -> StorageResult<()> {
        self.manifests()
            .await?
            .update_many(
                doc! {
                    "tenant_id": tenant.tenant_id().as_str(),
                    "manifest_id": manifest_id,
                    "index_pending": true,
                },
                doc! { "$unset": { "index_pending": "", "index_pending_types": "" } },
            )
            .await
            .map_err(|e| internal_error(format!("clear index pending: {e}")))?;
        Ok(())
    }

    /// Served by the partial `idx_bulk_manifests_index_pending`, which holds
    /// only the outstanding manifests.
    async fn list_manifests_awaiting_reindex(
        &self,
        limit: u32,
    ) -> StorageResult<Vec<PendingReindex>> {
        let options = FindOptions::builder()
            .sort(doc! { "added_at": 1_i32 })
            .limit(Some(i64::from(limit)))
            .build();
        let cursor = self
            .manifests()
            .await?
            .find(doc! { "index_pending": true })
            .with_options(options)
            .await
            .map_err(|e| internal_error(format!("query pending reindex: {e}")))?;
        Ok(collect(cursor)
            .await?
            .iter()
            .filter_map(|d| {
                let tenant_id = opt_str(d, "tenant_id")?;
                let submitter = opt_str(d, "submitter")?;
                let submission_id = opt_str(d, "submission_id")?;
                let manifest_id = opt_str(d, "manifest_id")?;
                let mut resource_types: Vec<String> = d
                    .get_array("index_pending_types")
                    .map(|types| {
                        types
                            .iter()
                            .filter_map(|t| t.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                resource_types.sort();
                resource_types.dedup();
                Some(PendingReindex {
                    tenant: tenant_from_id(&tenant_id),
                    submission: SubmissionId::new(submitter, submission_id),
                    manifest_id,
                    resource_types,
                    added_at: opt_time(d, "added_at"),
                })
            })
            .collect())
    }

    async fn load_reindex_checkpoint(
        &self,
        tenant: &TenantContext,
    ) -> StorageResult<Option<ReindexCheckpoint>> {
        let filter = checkpoint_filter(tenant.tenant_id().as_str());
        let checkpoints = self.reindex_checkpoints().await?;
        let document =
            retry_checkpoint(|| async { checkpoints.find_one(filter.clone()).await }).await;
        let document = unless_refused(document, None)
            .map_err(|e| internal_error(format!("read reindex checkpoint: {e}")))?;
        Ok(document.as_ref().and_then(decode_checkpoint))
    }

    async fn begin_reindex_checkpoint(
        &self,
        tenant: &TenantContext,
        checkpoint: &ReindexCheckpoint,
        continues: Option<&str>,
    ) -> StorageResult<bool> {
        let tenant_id = tenant.tenant_id().as_str();
        let mut filter = checkpoint_filter(tenant_id);
        if let Some(previous) = continues {
            // Also this run's own id: a retry follows an attempt that may have
            // landed.
            filter.insert(
                "run_id",
                doc! { "$in": [previous, checkpoint.run_id.as_str()] },
            );
        }
        let document = checkpoint_document(tenant_id, checkpoint)?;
        let checkpoints = self.reindex_checkpoints().await?;
        let result = retry_checkpoint(|| async {
            checkpoints
                .replace_one(filter.clone(), document.clone())
                .upsert(continues.is_none())
                .await
        })
        .await
        .map_err(|e| internal_error(format!("begin reindex checkpoint: {e}")))?;
        Ok(continues.is_none() || result.matched_count == 1)
    }

    /// Never an upsert: a tenant purge that ran under the rebuild must stay
    /// complete.
    async fn save_reindex_checkpoint(
        &self,
        tenant: &TenantContext,
        run_id: &str,
        progress: &CheckpointProgress,
    ) -> StorageResult<bool> {
        let filter = owned_checkpoint_filter(tenant.tenant_id().as_str(), run_id);
        let update = doc! { "$set": { "progress": ReindexCheckpoint::encode_progress(progress)? } };
        let checkpoints = self.reindex_checkpoints().await?;
        let result = retry_checkpoint(|| async {
            checkpoints.update_one(filter.clone(), update.clone()).await
        })
        .await
        .map_err(|e| internal_error(format!("save reindex checkpoint: {e}")))?;
        Ok(result.matched_count == 1)
    }

    async fn clear_reindex_checkpoint(
        &self,
        tenant: &TenantContext,
        run_id: &str,
    ) -> StorageResult<()> {
        self.delete_reindex_checkpoint(owned_checkpoint_filter(
            tenant.tenant_id().as_str(),
            run_id,
        ))
        .await?;
        Ok(())
    }

    /// Reads the checkpoints before the markers, and deletes each only under
    /// the run that owned it then. A manifest is marked before its rebuild
    /// begins, so a rebuild another instance starts meanwhile is never taken
    /// for an orphan.
    async fn clear_orphaned_reindex_checkpoints(&self) -> StorageResult<u64> {
        let cursor = self
            .reindex_checkpoints()
            .await?
            .find(doc! {})
            .projection(doc! { "run_id": 1_i32 })
            .await
            .map_err(|e| internal_error(format!("list reindex checkpoints: {e}")))?;
        let checkpoints = collect(cursor).await?;
        if checkpoints.is_empty() {
            return Ok(0);
        }
        let owing = self
            .manifests()
            .await?
            .distinct("tenant_id", doc! { "index_pending": true })
            .await
            .map_err(|e| internal_error(format!("list tenants awaiting reindex: {e}")))?;
        let owing: HashSet<&str> = owing.iter().filter_map(Bson::as_str).collect();
        let mut deleted = 0;
        for checkpoint in &checkpoints {
            let (Ok(id), Ok(run_id)) =
                (checkpoint.get_document("_id"), checkpoint.get_str("run_id"))
            else {
                continue;
            };
            let Ok(tenant_id) = id.get_str("tenant_id") else {
                continue;
            };
            if !owing.contains(tenant_id) {
                deleted += self
                    .delete_reindex_checkpoint(owned_checkpoint_filter(tenant_id, run_id))
                    .await?;
            }
        }
        Ok(deleted)
    }

    async fn get_manifest_for_worker(
        &self,
        lease: &ManifestLease,
    ) -> Result<ManifestWorkerView, LeaseError> {
        let manifests = self.manifests().await.map_err(LeaseError::Storage)?;
        let document = manifests
            .find_one(fenced_filter(lease))
            .await
            .map_err(|e| LeaseError::Storage(internal_error(format!("read leased manifest: {e}"))))?
            .ok_or_else(|| lease_lost(lease))?;

        let owner_subject = self
            .submissions()
            .await
            .map_err(LeaseError::Storage)?
            .find_one(submission_filter(&lease.tenant, &lease.submission_id))
            .await
            .map_err(|e| {
                LeaseError::Storage(internal_error(format!("read submission owner: {e}")))
            })?
            .and_then(|submission| opt_str(&submission, "owner_subject"));

        let output_format = opt_str(&document, "output_format");
        let (completed_output_files, file_resume_lines) =
            split_file_progress(&file_progress_rows(&document));
        // Sealed at rest (GHSA-g93p-8hm6-4f25); a value that does not open
        // fails the manifest rather than fetching without it.
        let secrets = bulk_submit_secrets::open_fetch_secrets(
            &fetch_secret_scope(&lease.tenant, &lease.submission_id, &lease.manifest_id),
            document.get_str("file_request_headers").ok(),
            document.get_str("file_encryption_key").ok(),
        );
        Ok(ManifestWorkerView {
            manifest_id: lease.manifest_id.clone(),
            manifest_url: opt_str(&document, "manifest_url"),
            fhir_base_url: opt_str(&document, "fhir_base_url"),
            fhir_version: fhir_version_from_output_format(output_format.as_deref()),
            output_format,
            file_request_headers: secrets.file_request_headers,
            oauth_metadata_urls: opt_json(&document, "oauth_metadata_urls").unwrap_or_default(),
            file_encryption_key: secrets.file_encryption_key,
            import_directives: opt_json(&document, "import_directives").unwrap_or_default(),
            metadata: opt_json(&document, "submission_metadata").unwrap_or_default(),
            last_processed_line: document.get_i64("last_processed_line").unwrap_or(0).max(0) as u64,
            file_resume_lines,
            completed_output_files,
            owner_subject,
            fetch_secrets_error: secrets.error,
        })
    }

    async fn mark_manifest_processing(&self, lease: &ManifestLease) -> Result<(), LeaseError> {
        // Promotion only: an abort landing in the window between the claim and
        // this call already moved the manifest to `failed`, and re-marking it
        // `processing` would strand it there with nobody able to claim it
        // again (#968).
        let mut filter = fenced_filter(lease);
        filter.insert(
            "status",
            doc! { "$in": [
                ManifestStatus::Pending.to_string(),
                ManifestStatus::Processing.to_string(),
            ]},
        );
        self.fenced_update_filtered(
            lease,
            filter,
            doc! { "$set": { "status": ManifestStatus::Processing.to_string() } },
        )
        .await
    }

    async fn add_manifest_progress(
        &self,
        lease: &ManifestLease,
        processed_delta: u64,
        failed_delta: u64,
        lines_delta: u64,
    ) -> Result<(), LeaseError> {
        let result = self
            .fenced_update(
                lease,
                doc! { "$inc": {
                    "processed_entries": processed_delta as i64,
                    "failed_entries": failed_delta as i64,
                    "last_processed_line": lines_delta as i64,
                }},
            )
            .await;
        // Not in `fenced_update_filtered`: the lease keeper writes through that
        // inline, and must not wait on a batch.
        self.settle_purged_manifest_writes(lease, result).await
    }

    async fn update_manifest_bytes(
        &self,
        lease: &ManifestLease,
        bytes_processed: u64,
        bytes_total: u64,
    ) -> Result<(), LeaseError> {
        self.fenced_update(
            lease,
            doc! { "$max": {
                "bytes_processed": bytes_processed as i64,
                "bytes_total": bytes_total as i64,
            }},
        )
        .await
    }

    async fn update_manifest_phase(
        &self,
        lease: &ManifestLease,
        phase: ManifestPhase,
        files_done: u64,
        files_total: u64,
    ) -> Result<(), LeaseError> {
        // `$set`, not `$max`: the counters restart at zero when the worker moves
        // from `sizing` to `downloading`, so a monotonic update would pin
        // `files_done` at the previous phase's total.
        self.fenced_update(
            lease,
            doc! { "$set": {
                "phase": phase.to_string(),
                "files_done": files_done as i64,
                "files_total": files_total as i64,
            }},
        )
        .await
    }

    async fn record_output_file_done(
        &self,
        lease: &ManifestLease,
        file_url: &str,
    ) -> Result<(), LeaseError> {
        // The file has a progress entry once one of its batches was charged
        // and none when it was empty, so flag the entry in place first and
        // push a fresh one only when there was none to flag. Both writes carry
        // the lease fence; the lease is lost only when neither matches. No
        // batch of this file can race the push: the stream has ended.
        let mut flagged = fenced_filter(lease);
        flagged.insert(
            FILE_PROGRESS_FIELD,
            doc! { "$elemMatch": { "file_url": file_url } },
        );
        match self
            .fenced_update_filtered(
                lease,
                flagged,
                doc! {
                    "$set": {
                        format!("{FILE_PROGRESS_FIELD}.$.completed"): true,
                        "attempts": 0_i64,
                    },
                },
            )
            .await
        {
            Ok(()) => return Ok(()),
            Err(LeaseError::LeaseLost { .. }) => {}
            Err(e) => return Err(e),
        }
        let mut absent = fenced_filter(lease);
        absent.insert(
            format!("{FILE_PROGRESS_FIELD}.file_url"),
            doc! { "$ne": file_url },
        );
        let result = self
            .fenced_update_filtered(
                lease,
                absent,
                doc! {
                    "$push": {
                        FILE_PROGRESS_FIELD: {
                            "file_url": file_url,
                            "max_line": 0_i64,
                            "completed": true,
                        },
                    },
                    "$set": { "attempts": 0_i64 },
                },
            )
            .await;
        self.settle_purged_manifest_writes(lease, result).await
    }

    async fn record_submit_file(
        &self,
        lease: &ManifestLease,
        file: &SubmitFileRecord,
    ) -> Result<(), LeaseError> {
        // Counted as running for the whole call, like a batch (#2310).
        let _in_flight = self.manifest_writes.enter(&lease.manifest_id);
        let manifests = self.manifests().await.map_err(LeaseError::Storage)?;
        let holds = manifests
            .find_one(fenced_filter(lease))
            .await
            .map_err(|e| LeaseError::Storage(internal_error(format!("fence check: {e}"))))?
            .is_some();
        if !holds {
            return Err(lease_lost(lease));
        }

        let count_severity = match &file.count_severity {
            Some(v) => Some(json_string(v).map_err(LeaseError::Storage)?),
            None => None,
        };
        // Keyed by the artifact's identity plus the writing worker's fencing
        // token, so a retried write replaces its own row rather than adding a
        // duplicate entry to the status manifest.
        let mut key = submission_filter(&lease.tenant, &lease.submission_id);
        key.insert("manifest_id", &lease.manifest_id);
        key.insert("file_type", &file.file_type);
        key.insert("resource_type", file.resource_type.as_deref());
        key.insert("part_index", file.part_index as i64);
        key.insert("fencing_token", lease.fencing_token as i64);

        let update = doc! {
            "$set": {
                "manifest_url": file.manifest_url.as_deref(),
                "file_path": &file.file_path,
                "line_count": file.line_count as i64,
                "byte_count": file.byte_count as i64,
                "count_severity": count_severity,
                "created_at": to_bson_time(Utc::now()),
            },
            "$setOnInsert": key.clone(),
        };
        let submit_files = self.submit_files().await.map_err(LeaseError::Storage)?;
        submit_files
            .update_one(key.clone(), update)
            .upsert(true)
            .await
            .map_err(|e| LeaseError::Storage(internal_error(format!("record submit file: {e}"))))?;

        // The fence check above ran before the upsert, and the upsert creates
        // the row whatever happened in between. A tenant purge deletes the
        // manifests first, so a manifest that is still there now means the
        // purge's later delete of `bulk_submit_files` takes the row, and one
        // that is gone means the row is ours to remove (#2310). The fencing
        // token is part of `key`, so the delete can only reach this worker's
        // row. Only the manifest is asked about, not the fence: a worker that
        // lost its lease to another one keeps writing its own row, as before.
        let manifest_key = manifest_filter(&lease.tenant, &lease.submission_id, &lease.manifest_id);
        let still_there = or_exhausted(
            "check manifest after submit file",
            retry_transient_with(
                &BULK_INGEST_RETRY,
                None,
                "check manifest after submit file",
                || async {
                    manifests
                        .find_one(manifest_key.clone())
                        .projection(doc! { "_id": 1 })
                        .selection_criteria(primary_selection())
                        .read_concern(mongodb::options::ReadConcern::local())
                        .await
                },
            )
            .await,
        )
        .map_err(LeaseError::Storage)?
        .is_some();
        if !still_there {
            or_exhausted(
                "remove submit file of a purged tenant",
                retry_transient_with(
                    &BULK_INGEST_RETRY,
                    None,
                    "remove submit file of a purged tenant",
                    || async { submit_files.delete_one(key.clone()).await },
                )
                .await,
            )
            .map_err(LeaseError::Storage)?;
            return Err(lease_lost(lease));
        }
        Ok(())
    }

    /// Publishes by canonical validation, then fenced per-row writes and the
    /// fenced terminal update. Mongo provides no atomic full-set publication;
    /// this intentionally preserves the existing non-atomic backend behavior.
    /// The rebuild marker is on the manifest, so the terminal update writes it.
    async fn publish_manifest_artifacts(
        &self,
        lease: &ManifestLease,
        files: &[SubmitFileRecord],
        terminal: ManifestPublicationStatus,
        index_pending: Option<&[String]>,
    ) -> Result<ManifestPublicationResult, LeaseError> {
        let canonical = canonical_publication_files(files).map_err(LeaseError::Storage)?;
        for file in &canonical {
            self.record_submit_file(lease, file).await?;
        }
        let mut fields = match terminal {
            ManifestPublicationStatus::Completed => completed_fields(),
            ManifestPublicationStatus::Failed { error_message } => failed_fields(&error_message),
        };
        if let Some(resource_types) = index_pending {
            // First, as in `mark_manifest_index_pending`. If the lease turns out
            // to be lost, only progress is.
            self.discard_reindex_checkpoint_naming(lease)
                .await
                .map_err(LeaseError::Storage)?;
            fields.extend(index_pending_fields(resource_types));
        }
        self.fenced_update_while_processing(lease, doc! { "$set": fields })
            .await?;
        Ok(ManifestPublicationResult::Published)
    }

    async fn finish_manifest(&self, lease: &ManifestLease) -> Result<(), LeaseError> {
        // Guarded on `processing` so a worker finishing just after an abort
        // cannot rewrite the abort's `failed` verdict back to `completed` (#968).
        self.fenced_update_while_processing(lease, doc! { "$set": completed_fields() })
            .await
    }

    async fn fail_manifest(
        &self,
        lease: &ManifestLease,
        error_message: &str,
    ) -> Result<(), LeaseError> {
        // Same `processing` guard as `finish_manifest` (#968).
        self.fenced_update_while_processing(lease, doc! { "$set": failed_fields(error_message) })
            .await
    }

    async fn set_manifest_fetch_params(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
        manifest_id: &str,
        params: ManifestFetchParams<'_>,
    ) -> StorageResult<()> {
        // Never stored in the clear (GHSA-g93p-8hm6-4f25).
        let sealed = bulk_submit_secrets::seal_fetch_secrets(
            &fetch_secret_scope(tenant, id, manifest_id),
            params.file_request_headers,
            params.file_encryption_key,
        )
        .map_err(|e| internal_error(format!("seal manifest fetch credentials: {e}")))?;
        self.manifests()
            .await?
            .update_one(
                manifest_filter(tenant, id, manifest_id),
                doc! { "$set": {
                    "fhir_base_url": params.fhir_base_url,
                    "output_format": params.output_format,
                    "file_request_headers": sealed.file_request_headers,
                    "oauth_metadata_urls": json_string(params.oauth_metadata_urls)?,
                    "file_encryption_key": sealed.file_encryption_key,
                    "import_directives": json_string(params.import_directives)?,
                    "submission_metadata": json_string(params.metadata)?,
                }},
            )
            .await
            .map_err(|e| internal_error(format!("set manifest fetch params: {e}")))?;
        Ok(())
    }

    async fn replace_manifest_by_url(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
        manifest_url: &str,
    ) -> StorageResult<Vec<String>> {
        let manifests = self.manifests().await?;
        let mut filter = submission_filter(tenant, id);
        filter.insert("manifest_url", manifest_url);

        let mut superseded_filter = filter.clone();
        superseded_filter.insert(
            "status",
            doc! { "$ne": ManifestStatus::Replaced.to_string() },
        );
        let cursor = manifests
            .find(superseded_filter)
            .await
            .map_err(|e| internal_error(format!("find replaced manifests: {e}")))?;
        let ids: Vec<String> = collect(cursor)
            .await?
            .iter()
            .filter_map(|d| opt_str(d, "manifest_id"))
            .collect();

        manifests
            .update_many(
                filter,
                doc! { "$set": {
                    "status": ManifestStatus::Replaced.to_string(),
                    "file_request_headers": null,
                    "file_encryption_key": null,
                }},
            )
            .await
            .map_err(|e| internal_error(format!("mark manifests replaced: {e}")))?;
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
        self.submissions()
            .await?
            .update_one(
                submission_filter(tenant, id),
                doc! { "$set": {
                    "owner_subject": owner_subject,
                    "request_url": request_url,
                    "requires_access_token": requires_access_token,
                }},
            )
            .await
            .map_err(|e| internal_error(format!("set kickoff meta: {e}")))?;
        Ok(())
    }

    async fn ensure_poll_token(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<String> {
        let submissions = self.submissions().await?;
        let filter = submission_filter(tenant, id);
        if let Some(existing) = submissions
            .find_one(filter.clone())
            .await
            .or_query_error("read poll token")?
            .and_then(|d| opt_str(&d, "poll_token"))
        {
            return Ok(existing);
        }

        let token = Uuid::new_v4().to_string();
        // Only mint a token if none appeared since the read; on a lost race the
        // winner's token is what every caller must see. A `null` equality match
        // covers both an explicit null and an absent field.
        let mut guarded = filter.clone();
        guarded.insert("poll_token", Bson::Null);
        let updated = submissions
            .update_one(guarded, doc! { "$set": { "poll_token": &token } })
            .await
            .map_err(|e| internal_error(format!("set poll token: {e}")))?;
        if updated.matched_count == 1 {
            return Ok(token);
        }

        submissions
            .find_one(filter)
            .await
            .or_query_error("reread poll token")?
            .and_then(|d| opt_str(&d, "poll_token"))
            .ok_or_else(|| {
                StorageError::BulkSubmit(BulkSubmitError::SubmissionNotFound {
                    submitter: id.submitter.clone(),
                    submission_id: id.submission_id.clone(),
                })
            })
    }

    async fn resolve_poll_token(&self, token: &str) -> StorageResult<Option<PollTokenTarget>> {
        let Some(document) = self
            .submissions()
            .await?
            .find_one(doc! { "poll_token": token })
            .await
            .or_query_error("resolve poll token")?
        else {
            return Ok(None);
        };
        let (Some(tenant_id), Some(submitter), Some(submission_id)) = (
            opt_str(&document, "tenant_id"),
            opt_str(&document, "submitter"),
            opt_str(&document, "submission_id"),
        ) else {
            return Ok(None);
        };
        Ok(Some(PollTokenTarget {
            tenant: tenant_from_id(&tenant_id),
            submission_id: SubmissionId::new(submitter, submission_id),
            owner_subject: opt_str(&document, "owner_subject"),
        }))
    }

    async fn clear_poll_token(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<()> {
        self.submissions()
            .await?
            .update_one(
                submission_filter(tenant, id),
                doc! { "$set": { "poll_token": null } },
            )
            .await
            .map_err(|e| internal_error(format!("clear poll token: {e}")))?;
        Ok(())
    }

    async fn list_submit_files(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<Vec<SubmitFileRow>> {
        let options = FindOptions::builder()
            .sort(doc! {
                "created_at": 1_i32,
                "file_type": 1_i32,
                "resource_type": 1_i32,
                "part_index": 1_i32,
            })
            .build();
        let cursor = self
            .submit_files()
            .await?
            .find(submission_filter(tenant, id))
            .with_options(options)
            .await
            .map_err(|e| internal_error(format!("list submit files: {e}")))?;

        Ok(collect(cursor)
            .await?
            .iter()
            .map(|d| SubmitFileRow {
                manifest_url: opt_str(d, "manifest_url"),
                file_type: d.get_str("file_type").unwrap_or_default().to_string(),
                resource_type: opt_str(d, "resource_type"),
                part_index: d.get_i64("part_index").unwrap_or(0).max(0) as u32,
                fencing_token: d.get_i64("fencing_token").unwrap_or(0).max(0) as u64,
                manifest_id: opt_str(d, "manifest_id"),
                legacy_locator: opt_str(d, "manifest_id").is_none(),
                file_path: d.get_str("file_path").unwrap_or_default().to_string(),
                line_count: d.get_i64("line_count").unwrap_or(0).max(0) as u64,
                byte_count: d.get_i64("byte_count").unwrap_or(0).max(0) as u64,
                count_severity: opt_json(d, "count_severity"),
            })
            .collect())
    }

    async fn delete_submission_artifacts(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<()> {
        self.submit_files()
            .await?
            .delete_many(submission_filter(tenant, id))
            .await
            .map_err(|e| internal_error(format!("delete submit files: {e}")))?;
        Ok(())
    }

    async fn count_active_submissions(&self, tenant: &TenantContext) -> StorageResult<u64> {
        self.active_submission_count(Some(tenant.tenant_id().as_str()))
            .await
    }

    async fn count_active_submissions_all_tenants(&self) -> StorageResult<u64> {
        self.active_submission_count(None).await
    }

    async fn list_expired_submissions(
        &self,
        now: DateTime<Utc>,
        ttl: StdDuration,
        limit: u32,
    ) -> StorageResult<Vec<crate::core::bulk_submit_worker::ExpiredSubmission>> {
        let cutoff = now
            - chrono::Duration::from_std(ttl).unwrap_or_else(|_| chrono::Duration::seconds(86_400));
        // Complete or in-progress submissions that still have an unfinished
        // manifest are live work (heartbeats do not touch `updated_at`): never
        // list them. `complete` only means no further manifests will come. The
        // active set is read through the `status`-prefixed claim index.
        let active = self
            .submissions_with_manifests(doc! { "status": { "$in": [
                ManifestStatus::Pending.to_string(),
                ManifestStatus::Processing.to_string(),
            ] } })
            .await?;
        // Nor any, aborted or not, that still owes a search-index rebuild: its
        // manifests are the only record of that (#4342). Read through the
        // partial `idx_bulk_manifests_index_pending`.
        let owing = self
            .submissions_with_manifests(doc! { "index_pending": true })
            .await?;
        let mut idle = doc! { "status": { "$in": [
            SubmissionStatus::Complete.to_string(),
            SubmissionStatus::InProgress.to_string(),
        ] } };
        // `$nor` takes no empty list.
        if !active.is_empty() {
            idle.insert("$nor", active);
        }
        let mut expired = doc! {
            "updated_at": { "$lt": to_bson_time(cutoff) },
            "$or": [{ "status": SubmissionStatus::Aborted.to_string() }, idle],
        };
        if !owing.is_empty() {
            expired.insert("$nor", owing);
        }
        let options = FindOptions::builder()
            .sort(doc! { "updated_at": 1_i32 })
            .limit(Some(limit as i64))
            .build();
        let cursor = self
            .submissions()
            .await?
            .find(expired)
            .with_options(options)
            .await
            .map_err(|e| internal_error(format!("list expired submissions: {e}")))?;

        Ok(collect(cursor)
            .await?
            .iter()
            .filter_map(|d| {
                let tenant_id = opt_str(d, "tenant_id")?;
                let submitter = opt_str(d, "submitter")?;
                let submission_id = opt_str(d, "submission_id")?;
                let status = d.get_str("status").ok()?.parse::<SubmissionStatus>().ok()?;
                Some(crate::core::bulk_submit_worker::ExpiredSubmission {
                    tenant: tenant_from_id(&tenant_id),
                    id: SubmissionId::new(submitter, submission_id),
                    status,
                })
            })
            .collect())
    }

    async fn purge_submission(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
        cutoff: DateTime<Utc>,
    ) -> StorageResult<bool> {
        // Only terminal, old submissions are purged; they accept no further
        // writes (`add_manifest` rejects them, aborted manifests are `failed`).
        let mut guard = submission_filter(tenant, id);
        guard.insert("updated_at", doc! { "$lt": to_bson_time(cutoff) });
        guard.insert(
            "status",
            doc! { "$in": [
                SubmissionStatus::Complete.to_string(),
                SubmissionStatus::Aborted.to_string(),
            ] },
        );
        let submissions = self.submissions().await?;
        if submissions
            .count_documents(guard.clone())
            .await
            .map_err(|e| internal_error(format!("purge check: {e}")))?
            == 0
        {
            return Ok(false);
        }
        // A complete submission whose manifest is still being ingested is live
        // work. Aborted ones have no such manifest: the abort failed them. One
        // that owes a search-index rebuild keeps either kind.
        let mut unfinished = submission_filter(tenant, id);
        unfinished.insert(
            "$or",
            vec![
                doc! { "status": { "$in": [
                    ManifestStatus::Pending.to_string(),
                    ManifestStatus::Processing.to_string(),
                ] } },
                doc! { "index_pending": true },
            ],
        );
        if self
            .manifests()
            .await?
            .count_documents(unfinished)
            .await
            .map_err(|e| internal_error(format!("purge check manifests: {e}")))?
            > 0
        {
            return Ok(false);
        }
        // Children first, the submission document last: a purge cut short leaves
        // a terminal, expired submission that the next sweep lists and resumes.
        let filter = submission_filter(tenant, id);
        for (name, coll) in [
            ("entry results", self.entry_results().await?),
            ("changes", self.submission_changes().await?),
            ("submit files", self.submit_files().await?),
            ("manifests", self.manifests().await?),
        ] {
            coll.delete_many(filter.clone())
                .await
                .map_err(|e| internal_error(format!("purge {name}: {e}")))?;
        }
        let deleted = submissions
            .delete_one(guard)
            .await
            .map_err(|e| internal_error(format!("purge submission: {e}")))?
            .deleted_count;
        Ok(deleted > 0)
    }

    async fn ensure_transaction_time(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<DateTime<Utc>> {
        let submissions = self.submissions().await?;
        let filter = submission_filter(tenant, id);
        if let Some(existing) = submissions
            .find_one(filter.clone())
            .await
            .map_err(|e| internal_error(format!("read transaction time: {e}")))?
            .and_then(|d| opt_time(&d, "transaction_time"))
        {
            return Ok(existing);
        }

        let now = now_at_bson_precision();
        let mut guarded = filter.clone();
        guarded.insert("transaction_time", Bson::Null);
        let updated = submissions
            .update_one(
                guarded,
                doc! { "$set": { "transaction_time": to_bson_time(now) } },
            )
            .await
            .map_err(|e| internal_error(format!("set transaction time: {e}")))?;
        if updated.matched_count == 1 {
            return Ok(now);
        }

        Ok(submissions
            .find_one(filter)
            .await
            .map_err(|e| internal_error(format!("reread transaction time: {e}")))?
            .and_then(|d| opt_time(&d, "transaction_time"))
            .unwrap_or(now))
    }
}

/// Drains a cursor into a vector of documents.
async fn collect(mut cursor: mongodb::Cursor<Document>) -> StorageResult<Vec<Document>> {
    let mut out = Vec::new();
    while cursor.advance().await.or_query_error("cursor advance")? {
        out.push(
            cursor
                .deserialize_current()
                .map_err(|e| internal_error(format!("cursor deserialize: {e}")))?,
        );
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::reindex_checkpoint::{CheckpointScope, CheckpointWalk, StreamCheckpoint};

    #[test]
    fn a_reindex_checkpoint_round_trips_through_its_document() {
        let mut stream = StreamCheckpoint::new("Patient", 0, CheckpointWalk::Whole);
        stream.cursor = Some("v2|i|0|p-1".to_string());
        stream.processed = 7;
        let checkpoint = ReindexCheckpoint {
            run_id: "run-1".to_string(),
            scope: CheckpointScope::new(
                ["Patient".to_string()],
                None,
                ["m-1".to_string(), "m-2".to_string()].into(),
                "fingerprint".to_string(),
                vec![vec![3]],
            ),
            progress: CheckpointProgress {
                streams: vec![stream],
                ..Default::default()
            },
        };

        let document = checkpoint_document("t", &checkpoint).unwrap();
        assert_eq!(
            document.get_document("_id").unwrap(),
            &doc! { "tenant_id": "t" }
        );
        assert_eq!(
            document.get_array("manifest_ids").unwrap(),
            &vec![Bson::from("m-1"), Bson::from("m-2")]
        );
        assert_eq!(decode_checkpoint(&document), Some(checkpoint));

        let mut unreadable = document;
        unreadable.insert("scope", "{}");
        assert_eq!(decode_checkpoint(&unreadable), None);
    }

    #[test]
    fn bson_count_reads_every_numeric_width() {
        let group = doc! {
            "small": 7_i32,
            "large": 5_000_000_000_i64,
            "mixed": 12.0_f64,
            "negative": -3_i64,
            "text": "9",
        };
        assert_eq!(bson_count(&group, "small"), 7);
        assert_eq!(bson_count(&group, "large"), 5_000_000_000);
        assert_eq!(bson_count(&group, "mixed"), 12);
        assert_eq!(bson_count(&group, "negative"), 0);
        assert_eq!(bson_count(&group, "text"), 0);
        assert_eq!(bson_count(&group, "absent"), 0);
    }

    #[test]
    fn submission_summary_reports_the_manifest_counters() {
        let now = Utc::now();
        let document = doc! {
            "status": "complete",
            "created_at": to_bson_time(now),
            "updated_at": to_bson_time(now),
            "metadata": "{\"source\":\"test\"}",
        };
        let group = doc! {
            "manifests": 2_i32,
            "total": 10_i32,
            "processed": 6_i64,
            "failed": 3_i32,
            "skipped": 1_i32,
        };
        let totals = ManifestTotals::from_group(&group);
        let summary =
            submission_summary(&document, SubmissionId::new("sub", "s1"), &totals).unwrap();

        assert_eq!(summary.status, SubmissionStatus::Complete);
        assert_eq!(summary.manifest_count, 2);
        assert_eq!(summary.total_entries, 10);
        assert_eq!(summary.success_count, 6);
        assert_eq!(summary.error_count, 3);
        assert_eq!(summary.skipped_count, 1);
        assert_eq!(summary.id, SubmissionId::new("sub", "s1"));
    }

    fn batch(outcomes: &[(u64, BulkEntryOutcome)]) -> Vec<BulkEntryResult> {
        outcomes
            .iter()
            .map(|(line, outcome)| {
                let mut result = BulkEntryResult::success(*line, "Patient", "p", true);
                result.outcome = *outcome;
                result
            })
            .collect()
    }

    #[test]
    fn batch_tally_without_progress_charges_every_entry() {
        let results = batch(&[
            (1, BulkEntryOutcome::Success),
            (2, BulkEntryOutcome::ValidationError),
            (3, BulkEntryOutcome::Skipped),
            (4, BulkEntryOutcome::ProcessingError),
        ]);
        let tally = BatchTally::beyond(&results, None);
        assert_eq!(
            tally,
            BatchTally {
                entries: 4,
                succeeded: 1,
                failed: 2,
                skipped: 1,
                last_line: 4,
            }
        );
        assert_eq!(
            tally.counters(),
            doc! {
                "total_entries": 4_i64,
                "processed_entries": 1_i64,
                "failed_entries": 2_i64,
                "skipped_entries": 1_i64,
                "last_processed_line": 4_i64,
            }
        );
    }

    #[test]
    fn batch_tally_charges_only_lines_beyond_the_recorded_progress() {
        let results = batch(&[
            (3, BulkEntryOutcome::Success),
            (4, BulkEntryOutcome::Success),
            (5, BulkEntryOutcome::ValidationError),
            (6, BulkEntryOutcome::Skipped),
        ]);
        let tally = BatchTally::beyond(&results, Some(4));
        assert_eq!(
            tally,
            BatchTally {
                entries: 2,
                succeeded: 0,
                failed: 1,
                skipped: 1,
                last_line: 6,
            }
        );

        // A full re-walk of an already-charged file adds nothing and keeps
        // the recorded line.
        let rewalk = BatchTally::beyond(&results, Some(10));
        assert_eq!(rewalk.entries, 0);
        assert_eq!(rewalk.last_line, 10);
    }

    #[test]
    fn file_progress_rows_reads_the_entries() {
        let manifest = doc! {
            FILE_PROGRESS_FIELD: [
                { "file_url": "https://x.test/b.ndjson", "max_line": 7_i64, "completed": true },
                { "file_url": "https://x.test/a.ndjson", "max_line": 3_i32 },
                { "file_url": "https://x.test/c.ndjson", "max_line": 0_i64, "completed": false },
                { "file_url": "https://x.test/0.ndjson", "max_line": 0_i64, "completed": true },
            ],
        };
        assert_eq!(
            file_progress_rows(&manifest),
            vec![
                ("https://x.test/0.ndjson".to_string(), 0, true),
                ("https://x.test/a.ndjson".to_string(), 3, false),
                ("https://x.test/b.ndjson".to_string(), 7, true),
                ("https://x.test/c.ndjson".to_string(), 0, false),
            ]
        );
        assert!(file_progress_rows(&doc! {}).is_empty());
    }

    #[test]
    fn recorded_max_line_finds_the_file_entry() {
        let manifest = doc! {
            FILE_PROGRESS_FIELD: [
                { "file_url": "https://x.test/a.ndjson", "max_line": 7_i64 },
                { "file_url": "https://x.test/b.ndjson", "max_line": 3_i32 },
            ],
        };
        assert_eq!(
            recorded_max_line(&manifest, "https://x.test/a.ndjson"),
            Some(7)
        );
        assert_eq!(
            recorded_max_line(&manifest, "https://x.test/b.ndjson"),
            Some(3)
        );
        assert_eq!(
            recorded_max_line(&manifest, "https://x.test/c.ndjson"),
            None
        );
        assert_eq!(recorded_max_line(&doc! {}, "https://x.test/a.ndjson"), None);
    }

    #[test]
    fn file_charge_guards_on_the_progress_that_was_read() {
        let tenant = tenant_from_id("t1");
        let id = SubmissionId::new("sub", "s1");
        let url = "https://x.test/a.ndjson";
        let tally = BatchTally {
            entries: 2,
            succeeded: 2,
            last_line: 9,
            ..BatchTally::default()
        };

        let (filter, update) = file_charge(manifest_filter(&tenant, &id, "m1"), url, None, &tally);
        assert_eq!(filter.get_str("tenant_id").unwrap(), "t1");
        assert_eq!(filter.get_str("manifest_id").unwrap(), "m1");
        assert_eq!(
            filter.get_document("file_progress.file_url").unwrap(),
            &doc! { "$ne": url }
        );
        assert_eq!(
            update.get_document("$push").unwrap(),
            &doc! { "file_progress": { "file_url": url, "max_line": 9_i64 } }
        );
        assert_eq!(
            update.get_document("$set").unwrap(),
            &doc! { "attempts": 0_i64 }
        );
        assert_eq!(update.get_document("$inc").unwrap(), &tally.counters());

        let (filter, update) =
            file_charge(manifest_filter(&tenant, &id, "m1"), url, Some(7), &tally);
        assert_eq!(filter.get_str("tenant_id").unwrap(), "t1");
        assert_eq!(
            filter.get_document("file_progress").unwrap(),
            &doc! { "$elemMatch": { "file_url": url, "max_line": 7_i64 } }
        );
        assert_eq!(
            update.get_document("$set").unwrap(),
            &doc! { "file_progress.$.max_line": 9_i64, "attempts": 0_i64 }
        );
        assert_eq!(update.get_document("$inc").unwrap(), &tally.counters());
    }

    #[test]
    fn a_submission_without_manifests_reports_zero_counts() {
        let summary = submission_summary(
            &doc! { "status": "in-progress" },
            SubmissionId::new("sub", "empty"),
            &ManifestTotals::default(),
        )
        .unwrap();
        assert_eq!(summary.status, SubmissionStatus::InProgress);
        assert_eq!(summary.manifest_count, 0);
        assert_eq!(summary.total_entries, 0);
        assert_eq!(
            summary.success_count + summary.error_count + summary.skipped_count,
            0
        );
    }

    /// Pins the `or_query_error` contract that the converted job-store reads
    /// rely on (#2335), on a driver error built in place and with no server: a
    /// dropped connection (`Io`) becomes a driver-free `Unavailable`; a
    /// non-transient `BadValue` stays `Internal` with the byte-identical text the
    /// call site built before and the driver error kept as its source; a server
    /// deadline (code 50) is a `Timeout`.
    ///
    /// This does not show that any call site is converted. The failCommand tests
    /// in `tests/mongodb/read_errors.rs` guard the sites themselves, each against
    /// a real server that drops the connection.
    #[test]
    fn a_failed_job_store_read_is_classified_and_keeps_its_internal_text() {
        // (a) A dropped connection is `Unavailable`, without the driver text.
        let dropped =
            mongodb::error::Error::from(std::io::Error::from(std::io::ErrorKind::ConnectionReset));
        let err = Err::<(), _>(dropped)
            .or_query_error("read submission status")
            .unwrap_err();
        match err {
            StorageError::Backend(BackendError::Unavailable { message, .. }) => {
                assert_eq!(
                    message,
                    "read submission status: the database is temporarily unavailable; retry the request"
                );
                assert!(!message.contains("Kind:"), "driver text leaked: {message}");
            }
            other => panic!("a dropped connection must be Unavailable, got {other:?}"),
        }

        // (b) A non-transient command error stays `Internal`, with the old text.
        let command: mongodb::error::CommandError = mongodb::bson::from_document(doc! {
            "code": 2,
            "codeName": "BadValue",
            "errmsg": "bad filter",
        })
        .expect("a CommandError deserializes from a server reply");
        let bad = mongodb::error::Error::from(mongodb::error::ErrorKind::Command(command));
        let old = format!("read submission status: {bad}");
        let err = Err::<(), _>(bad)
            .or_query_error("read submission status")
            .unwrap_err();
        match err {
            StorageError::Backend(BackendError::Internal {
                message,
                source: Some(source),
                ..
            }) => {
                assert_eq!(message, old, "the Internal text must not change");
                let driver = source
                    .downcast_ref::<mongodb::error::Error>()
                    .expect("the driver error stays the source");
                match driver.kind.as_ref() {
                    mongodb::error::ErrorKind::Command(command) => assert_eq!(command.code, 2),
                    other => panic!("expected a Command error, got {other:?}"),
                }
            }
            other => panic!("a BadValue error must stay Internal, got {other:?}"),
        }

        // (c) A server deadline (code 50) is a `Timeout`, never `Unavailable`.
        let command: mongodb::error::CommandError = mongodb::bson::from_document(doc! {
            "code": 50,
            "codeName": "MaxTimeMSExpired",
            "errmsg": "operation exceeded time limit",
        })
        .expect("a CommandError deserializes from a server reply");
        let expired = mongodb::error::Error::from(mongodb::error::ErrorKind::Command(command));
        let err = Err::<(), _>(expired)
            .or_query_error("read submission status")
            .unwrap_err();
        assert!(
            matches!(err, StorageError::Backend(BackendError::Timeout { .. })),
            "code 50 must be Timeout, got {err:?}"
        );
    }

    // ---- ManifestWritesInFlight (#2310) -------------------------------------

    #[test]
    fn running_follows_the_guard() {
        let registry = ManifestWritesInFlight::default();
        assert!(!registry.running("m1"));
        let guard = registry.enter("m1");
        assert!(registry.running("m1"));
        assert!(!registry.running("m2"), "another manifest is not running");
        drop(guard);
        assert!(!registry.running("m1"));
    }

    #[test]
    fn two_guards_of_one_manifest_are_counted() {
        let registry = ManifestWritesInFlight::default();
        let first = registry.enter("m1");
        let second = registry.enter("m1");
        drop(first);
        assert!(
            registry.running("m1"),
            "one write of the manifest still runs"
        );
        drop(second);
        assert!(!registry.running("m1"));
        assert!(
            registry.counts.lock().unwrap().is_empty(),
            "an idle manifest leaves no entry behind"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn running_is_false_once_the_grace_is_over() {
        let registry = ManifestWritesInFlight::default();
        let guard = registry.enter("m1");
        tokio::time::advance(MANIFEST_WRITE_GRACE - StdDuration::from_secs(1)).await;
        assert!(registry.running("m1"), "inside the grace");
        tokio::time::advance(StdDuration::from_secs(2)).await;
        assert!(
            !registry.running("m1"),
            "a write that outlives the grace no longer counts, though its guard is held"
        );
        drop(guard);
    }

    #[tokio::test(start_paused = true)]
    async fn a_newer_write_renews_the_grace() {
        let registry = ManifestWritesInFlight::default();
        let first = registry.enter("m1");
        tokio::time::advance(MANIFEST_WRITE_GRACE - StdDuration::from_secs(1)).await;
        let second = registry.enter("m1");
        tokio::time::advance(StdDuration::from_secs(2)).await;
        assert!(
            registry.running("m1"),
            "the grace runs from the latest write that began"
        );
        drop((first, second));
    }

    #[tokio::test(start_paused = true)]
    async fn settled_returns_when_the_last_guard_is_dropped() {
        let registry = std::sync::Arc::new(ManifestWritesInFlight::default());
        let first = registry.enter("m1");
        let second = registry.enter("m1");
        let waiter = tokio::spawn({
            let registry = std::sync::Arc::clone(&registry);
            async move { registry.settled("m1").await }
        });
        // Lets the waiter reach its wait.
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished(), "two writes run");
        drop(first);
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished(), "one write still runs");
        drop(second);
        tokio::time::timeout(StdDuration::from_secs(1), waiter)
            .await
            .expect("settled returns when the last write has returned")
            .expect("the waiter did not panic");
    }

    #[tokio::test(start_paused = true)]
    async fn settled_returns_at_once_when_nothing_runs() {
        let registry = ManifestWritesInFlight::default();
        tokio::time::timeout(StdDuration::from_secs(1), registry.settled("m1"))
            .await
            .expect("nothing runs, so there is nothing to wait for");
    }

    #[tokio::test(start_paused = true)]
    async fn settled_gives_up_when_the_grace_is_over() {
        let registry = std::sync::Arc::new(ManifestWritesInFlight::default());
        let guard = registry.enter("m1");
        let waiter = tokio::spawn({
            let registry = std::sync::Arc::clone(&registry);
            async move { registry.settled("m1").await }
        });
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished(), "the write is inside its grace");
        tokio::time::advance(MANIFEST_WRITE_GRACE + StdDuration::from_secs(1)).await;
        tokio::time::timeout(StdDuration::from_secs(1), waiter)
            .await
            .expect("a hung write must not hold the answer back for ever")
            .expect("the waiter did not panic");
        drop(guard);
    }
}

/// The rebuild checkpoint methods against a real server
/// (`HFS_TEST_MONGODB_URL`; skipped without it unless
/// `HFS_TEST_REQUIRE_MONGODB` is set).
#[cfg(test)]
mod reindex_checkpoint_tests {
    use super::*;
    use crate::backends::mongodb::MongoBackendConfig;
    use crate::core::PurgableStorage;
    use crate::search::ReindexTarget;
    use crate::search::reindex_checkpoint::CheckpointScope;

    async fn scratch_backend(label: &str) -> Option<MongoBackend> {
        let Ok(connection_string) = std::env::var("HFS_TEST_MONGODB_URL") else {
            if std::env::var("HFS_TEST_REQUIRE_MONGODB").is_ok_and(|value| !value.is_empty()) {
                panic!("{label}: HFS_TEST_MONGODB_URL unset");
            }
            eprintln!("Skipping {label}: HFS_TEST_MONGODB_URL unset");
            return None;
        };
        let backend = MongoBackend::new(MongoBackendConfig {
            connection_string,
            database_name: format!("hfs_reindex_ckpt_{}", Uuid::new_v4().simple()),
            ..Default::default()
        })
        .unwrap();
        backend.init_schema().await.unwrap();
        Some(backend)
    }

    fn checkpoint(run_id: &str, manifest_ids: &[&str]) -> ReindexCheckpoint {
        ReindexCheckpoint {
            run_id: run_id.to_string(),
            scope: CheckpointScope::new(
                ["Patient".to_string()],
                None,
                manifest_ids.iter().map(|id| id.to_string()).collect(),
                "fingerprint".to_string(),
                Vec::new(),
            ),
            progress: CheckpointProgress::default(),
        }
    }

    async fn owner(backend: &MongoBackend, tenant: &TenantContext) -> Option<String> {
        backend
            .load_reindex_checkpoint(tenant)
            .await
            .unwrap()
            .map(|checkpoint| checkpoint.run_id)
    }

    #[tokio::test]
    async fn only_the_owner_saves_and_a_save_never_inserts() {
        let Some(backend) = scratch_backend("only_the_owner_saves").await else {
            return;
        };
        let (a, b) = (tenant_from_id("a"), tenant_from_id("b"));
        let mut progress = CheckpointProgress::default();
        progress.finished_manifests.insert("m-1".to_string());

        assert!(
            !backend
                .save_reindex_checkpoint(&a, "run-1", &progress)
                .await
                .unwrap()
        );
        assert_eq!(owner(&backend, &a).await, None);

        for (tenant, run) in [(&a, "run-1"), (&b, "run-b"), (&a, "run-2")] {
            assert!(
                backend
                    .begin_reindex_checkpoint(tenant, &checkpoint(run, &["m-1"]), None)
                    .await
                    .unwrap()
            );
        }
        assert!(
            !backend
                .save_reindex_checkpoint(&a, "run-1", &progress)
                .await
                .unwrap()
        );
        // The second save changes nothing and must still report ownership.
        for _ in 0..2 {
            assert!(
                backend
                    .save_reindex_checkpoint(&a, "run-2", &progress)
                    .await
                    .unwrap()
            );
        }
        let stored = backend.load_reindex_checkpoint(&a).await.unwrap().unwrap();
        assert_eq!(stored.progress, progress);

        backend.clear_reindex_checkpoint(&a, "run-1").await.unwrap();
        assert_eq!(owner(&backend, &a).await.as_deref(), Some("run-2"));
        backend.clear_reindex_checkpoint(&a, "run-2").await.unwrap();
        assert_eq!(owner(&backend, &a).await, None);
        assert_eq!(owner(&backend, &b).await.as_deref(), Some("run-b"));
        backend.get_database().await.unwrap().drop().await.unwrap();
    }

    #[tokio::test]
    async fn whatever_invalidates_the_progress_deletes_the_checkpoint() {
        let Some(backend) = scratch_backend("whatever_invalidates_the_progress").await else {
            return;
        };
        let (a, b) = (tenant_from_id("a"), tenant_from_id("b"));
        let submission = SubmissionId::new("submitter", "s1");
        backend
            .create_submission(&a, &submission, None)
            .await
            .unwrap();
        let manifest = backend
            .add_manifest(&a, &submission, Some("http://example.org/m"), None)
            .await
            .unwrap()
            .manifest_id;
        let lease = backend
            .claim_next_manifest(&WorkerId::new("w"), StdDuration::from_secs(300))
            .await
            .unwrap()
            .expect("the manifest is claimable");
        let named = checkpoint("run", &["other", manifest.as_str()]);
        let unnamed = checkpoint("run", &["other"]);
        let types = ["Patient".to_string()];
        backend
            .begin_reindex_checkpoint(&b, &named, None)
            .await
            .unwrap();

        // Marking a manifest takes only the checkpoint that names it.
        backend
            .begin_reindex_checkpoint(&a, &unnamed, None)
            .await
            .unwrap();
        backend
            .mark_manifest_index_pending(&lease, &types)
            .await
            .unwrap();
        assert!(owner(&backend, &a).await.is_some());
        backend
            .begin_reindex_checkpoint(&a, &named, None)
            .await
            .unwrap();
        backend
            .mark_manifest_index_pending(&lease, &types)
            .await
            .unwrap();
        assert_eq!(owner(&backend, &a).await, None);

        // `a` owes a rebuild and `b` does not.
        backend
            .begin_reindex_checkpoint(&a, &named, None)
            .await
            .unwrap();
        assert_eq!(
            backend.clear_orphaned_reindex_checkpoints().await.unwrap(),
            1
        );
        assert!(owner(&backend, &a).await.is_some());
        assert_eq!(owner(&backend, &b).await, None);
        backend
            .begin_reindex_checkpoint(&b, &named, None)
            .await
            .unwrap();

        backend
            .clear_search_index_for_types(&a, Some(&[]))
            .await
            .unwrap();
        assert!(owner(&backend, &a).await.is_some());
        backend
            .clear_search_index_for_types(&a, Some(&types))
            .await
            .unwrap();
        assert_eq!(owner(&backend, &a).await, None);

        backend
            .begin_reindex_checkpoint(&a, &named, None)
            .await
            .unwrap();
        backend.purge_all(&a, "Patient").await.unwrap();
        assert_eq!(owner(&backend, &a).await, None);

        backend
            .begin_reindex_checkpoint(&a, &named, None)
            .await
            .unwrap();
        backend.purge_tenant_data("a").await.unwrap();
        assert_eq!(owner(&backend, &a).await, None);
        assert!(owner(&backend, &b).await.is_some());
        backend.get_database().await.unwrap().drop().await.unwrap();
    }
}
