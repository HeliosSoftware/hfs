//! Worker-facing traits for asynchronous Bulk Data **Submit** processing.
//!
//! The synchronous ingestion engine ([`BulkSubmitProvider`] and friends) does the
//! actual create/update/delete work. This module adds the missing async layer that
//! the FHIR Bulk Data Submit operation needs: a Data Consumer accepts a submission,
//! then a background worker **claims a pending manifest under a heartbeated,
//! fencing-token-guarded lease**, fetches the referenced files, and ingests them —
//! mirroring the bulk-export worker design ([`crate::core::bulk_export_worker`]).
//!
//! [`BulkSubmitProvider`]: crate::core::bulk_submit::BulkSubmitProvider

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};

use futures::stream::StreamExt;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use helios_fhir::FhirVersion;
use serde_json::{Value, json};

use crate::core::bulk_export_output::{ExportOutputStore, ExportPartKey};
use crate::core::bulk_export_worker::{LeaseError, WorkerId};
use crate::core::bulk_submit::{
    BatchCommitObserver, BatchCommitted, BulkEntryOutcome, BulkProcessingOptions,
    BulkSubmitProvider, BulkSubmitRollbackProvider, ByteProgress, CancelToken, EntryResultPage,
    ImportMode, ManifestPhase, StreamingBulkSubmitProvider, SubmissionId, SubmissionStatus,
    entry_result_pages,
};
use crate::core::bulk_submit_input::{
    RemoteFile, SubmitInputFetcher, error_chain, redact_url, redact_urls_in,
};
use crate::core::bulk_submit_output::submit_artifact_key;
use crate::core::bulk_submit_publication::{ManifestPublicationResult, ManifestPublicationStatus};
use crate::core::bulk_submit_receipts::{ReceiptSpools, SPOOL_BUFFER_BYTES, Spool};
use crate::core::write_observer::{WriteEvent, WriteObserver, WriteOrigin};
use crate::error::{BulkSubmitError, StorageError, StorageResult};
use crate::search::reindex_checkpoint::{CheckpointProgress, ReindexCheckpoint};
use crate::tenant::TenantContext;

/// What pushing a manifest's ingested resources into the deployment's
/// secondary search indexes achieved, reported before the receipt is written.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IngestSyncReport {
    /// Resources every secondary accepted.
    pub synced: u64,
    /// Resources a secondary rejected after retries; their entry results
    /// are now `processing-error`.
    pub unindexed: u64,
    /// Resource types the manifest ingested whose tenant-wide count on the
    /// primary disagrees with a secondary's, checked right after the sync
    /// above. Always empty when secondaries are synced asynchronously (a
    /// count taken then would not reflect this manifest's sync) or when a
    /// backend's `count` call itself failed.
    pub drift: Vec<IndexDrift>,
    /// Resource types with at least one resource a secondary rejected, sorted
    /// and deduplicated. When [`Self::indexed_during_ingest`] is set, these are
    /// the only types the deferred reindex needs to rebuild (#1127).
    pub rejected_types: Vec<String>,
    /// The resources a secondary rejected, sorted by type then id and
    /// deduplicated: with [`Self::indexed_during_ingest`] set, the deferred
    /// reindex rebuilds exactly these instead of their whole types (#939).
    pub rejected: Vec<crate::search::ResourceRef>,
    /// Whether the secondaries were written batch by batch while the manifest
    /// ingested (index-during-ingest, #1127) and this report closes that out.
    /// When `false`, whatever deferred indexing the deployment uses still
    /// covers every type the manifest ingested.
    pub indexed_during_ingest: bool,
    /// Whether the [`Self::unindexed`] resources were reported as being
    /// repaired automatically — a `warning` OperationOutcome saying the
    /// deferred reindex rebuilds them — rather than as failures asking for a
    /// manual `$reindex` (#1666). Set only by a job store that knows a
    /// [`DeferredReindexHook`] is wired. Their entry results are still
    /// `processing-error`, so they stay in [`Self::rejected`] for that
    /// reindex, but the worker does not add them to the manifest's
    /// `failed_entries`.
    pub repair_scheduled: bool,
    /// Set with [`Self::indexed_during_ingest`] when this run resumed a
    /// manifest an earlier run had ingested in part without draining its
    /// index writes (a crash, a lost lease, or an upgrade from deferred
    /// indexing): what that run committed may be missing from search, so
    /// the deferred reindex rebuilds every type the manifest ingested, scoped
    /// to the manifest (#945 L3), instead of only what this run's sink
    /// rejected.
    pub earlier_run_undrained: bool,
}

/// A resource type whose tenant-wide count on the primary and on a
/// secondary search backend disagree after a manifest's sync.
///
/// This is a signal, not a fault attributable to any single entry: the
/// counts are tenant-wide, so a mismatch can also come from resources
/// outside this manifest (a concurrent write, a prior gap). It names a
/// backend and the two counts so an operator can decide whether to run
/// `$reindex`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexDrift {
    /// The resource type whose counts disagree.
    pub resource_type: String,
    /// The secondary backend whose count disagreed with the primary's.
    pub backend_id: String,
    /// The primary's tenant-wide count for `resource_type`.
    pub primary_count: u64,
    /// The secondary's tenant-wide count for `resource_type`.
    pub search_count: u64,
}

const MANIFEST_FETCH_ERROR_PART_INDEX: u32 = 1;

/// A lease over a single pending manifest, held by exactly one worker at a time.
///
/// Leases expire; if the holding worker does not heartbeat before `lease_expiry`,
/// the manifest is reclaimable. The `fencing_token` is bumped on every claim so a
/// zombie worker cannot mutate a manifest another worker now owns.
#[derive(Debug, Clone)]
pub struct ManifestLease {
    /// The tenant the submission belongs to.
    pub tenant: TenantContext,
    /// The submission this manifest belongs to.
    pub submission_id: SubmissionId,
    /// The leased manifest's ID (unique within the submission).
    pub manifest_id: String,
    /// The worker holding the lease.
    pub worker_id: WorkerId,
    /// When the lease expires if not renewed.
    pub lease_expiry: DateTime<Utc>,
    /// The duration the lease was claimed for; each heartbeat renews by this
    /// much, so short test leases stay short instead of jumping to a
    /// constant.
    pub lease_duration: Duration,
    /// Monotonically increasing token, bumped on every claim.
    pub fencing_token: u64,
    /// The manifest's claims since it last made progress, this one included.
    /// A graceful-shutdown [`SubmitClaimStrategy::release`] gives its claim
    /// back, and a run that finishes an input file or commits entries beyond
    /// a file's recorded line clears the stored count, its own claim
    /// included, so this counts the consecutive runs that ended without
    /// advancing the manifest: a crash, a hang, a lost lease.
    pub attempt: u32,
}

impl ManifestLease {
    /// The expiry a successful heartbeat renews to: now plus the duration the
    /// lease was claimed with. Shared by every backend's `heartbeat`.
    pub fn renewed_expiry(&self) -> DateTime<Utc> {
        Utc::now()
            + chrono::Duration::from_std(self.lease_duration)
                .unwrap_or_else(|_| chrono::Duration::seconds(60))
    }
}

/// Splits per-file progress rows — `(file URL, highest charged line,
/// completed)` — into the two resume lists of a [`ManifestWorkerView`]
/// (#1610): the files to skip whole, and the line each unfinished file
/// resumes after. A file with nothing charged yet appears in neither.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mongodb"))]
pub(crate) fn split_file_progress(
    rows: &[(String, u64, bool)],
) -> (Vec<String>, Vec<(String, u64)>) {
    let completed = rows
        .iter()
        .filter(|(_, _, completed)| *completed)
        .map(|(url, _, _)| url.clone())
        .collect();
    let resume = rows
        .iter()
        .filter(|(_, line, completed)| !*completed && *line > 0)
        .map(|(url, line, _)| (url.clone(), *line))
        .collect();
    (completed, resume)
}

/// The worker's view of a claimed manifest: everything needed to fetch + ingest it.
///
/// `Debug` is hand-written (#2149): it prints request-header names but not
/// their values (a provider's `Authorization`), only whether a
/// `fileEncryptionKey` is present (its `value` is a symmetric key), and URLs
/// through [`redact_url`].
#[derive(Clone)]
pub struct ManifestWorkerView {
    /// The manifest ID.
    pub manifest_id: String,
    /// The remote Bulk Export Manifest URL to fetch (None means nothing to do).
    pub manifest_url: Option<String>,
    /// Base URL for resolving relative references in ingested resources.
    pub fhir_base_url: Option<String>,
    /// The kickoff `outputFormat` (MIME), used to derive the FHIR version.
    pub output_format: Option<String>,
    /// HTTP headers the Data Provider asked us to include when fetching files.
    pub file_request_headers: Vec<(String, String)>,
    /// OAuth 2.0 metadata endpoints for acquiring file-retrieval tokens.
    pub oauth_metadata_urls: Vec<String>,
    /// JWE file-encryption key descriptor, if the provider encrypts files.
    pub file_encryption_key: Option<Value>,
    /// Pre-coordinated `import` processing directives as
    /// `(parameterUrl, parameterValue)` pairs. Resolve with
    /// [`ImportMode::from_directives`].
    pub import_directives: Vec<(String, String)>,
    /// Pre-coordinated `metadata` parts as `(parameterUrl, parameterValue)` pairs.
    ///
    /// The IG defines these as data the Data Provider passes to the Data Consumer
    /// without prescribing any processing; HFS retains them verbatim alongside the
    /// manifest and surfaces them to the worker (which logs them) so deployment- or
    /// IG-specific handling can be layered on without another migration.
    pub metadata: Vec<(String, String)>,
    /// Entries this manifest has already walked, across every run of it.
    ///
    /// Informational only — nothing resumes from it: a resume reads the
    /// per-file progress in [`Self::file_resume_lines`] and
    /// [`Self::completed_output_files`] instead (#1610), because line
    /// numbers restart per file. Counted like the other progress columns, so
    /// it only ever moves forward (#969).
    pub last_processed_line: u64,
    /// The highest line an earlier run of this manifest committed and
    /// charged, for each output file it did not finish, as `(file URL,
    /// line)` (#1610). The run that reclaims the manifest reads past those
    /// lines instead of ingesting them again. Empty on S3, which keeps no
    /// per-file progress. A file in `completed_output_files` is never listed
    /// here: it is skipped whole.
    pub file_resume_lines: Vec<(String, u64)>,
    /// Output files an earlier run of this manifest walked to their end.
    ///
    /// A reclaimed manifest skips these instead of re-walking them (#1610):
    /// every re-ingested entry would upsert idempotently, but a manifest that
    /// died near its end used to replay every file from the first, and a
    /// fault that recurs kept it replaying. Recorded by
    /// [`SubmitWorkerStorage::record_output_file_done`], keyed by the file
    /// URL as the manifest lists it. A file that failed part-way is not in
    /// here and is walked again from the top (its already-counted lines are
    /// charged nothing, #1127).
    pub completed_output_files: Vec<String>,
    /// FHIR version this submission ingests against.
    pub fhir_version: FhirVersion,
    /// The submission's recorded owner: the token `sub` of the client that
    /// kicked it off ([`SubmitWorkerStorage::set_submission_kickoff_meta`]),
    /// or `None` when authentication was off or none is recorded. Handed to
    /// the fetcher so HFS uses its outbound identity at a client-restricted
    /// Data Provider location only for a listed owner (#3249).
    pub owner_subject: Option<String>,
    /// Set when the stored `file_request_headers` or `file_encryption_key`
    /// could not be opened
    /// ([`crate::core::bulk_submit_secrets::open_fetch_secrets`]); both are
    /// then empty, and the worker fails the manifest with this text instead
    /// of fetching without them.
    pub fetch_secrets_error: Option<String>,
}

/// The kickoff-supplied parameters a worker needs to fetch and ingest a manifest.
///
/// Bundled into a struct because they are written together by the kickoff handler
/// and read back together by [`SubmitWorkerStorage::get_manifest_for_worker`].
///
/// `Debug` redacts like [`ManifestWorkerView`]'s (#2149).
#[derive(Clone, Default)]
pub struct ManifestFetchParams<'a> {
    /// Base URL for resolving relative references in ingested resources.
    pub fhir_base_url: Option<&'a str>,
    /// The kickoff `outputFormat` (MIME), used to derive the FHIR version.
    pub output_format: Option<&'a str>,
    /// HTTP headers the Data Provider asked us to include when fetching files.
    pub file_request_headers: &'a [(String, String)],
    /// OAuth 2.0 metadata endpoints for acquiring file-retrieval tokens.
    pub oauth_metadata_urls: &'a [String],
    /// JWE file-encryption key descriptor, if the provider encrypts files.
    pub file_encryption_key: Option<&'a Value>,
    /// `import` directives as `(parameterUrl, parameterValue)` pairs.
    pub import_directives: &'a [(String, String)],
    /// `metadata` parts as `(parameterUrl, parameterValue)` pairs.
    pub metadata: &'a [(String, String)],
}

/// Header names only: values such as `Authorization` are credentials.
fn header_names(headers: &[(String, String)]) -> Vec<&str> {
    headers.iter().map(|(name, _)| name.as_str()).collect()
}

impl std::fmt::Debug for ManifestWorkerView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Destructured without `..` so a new field fails to compile until it
        // is classified as secret or not.
        let Self {
            manifest_id,
            manifest_url,
            fhir_base_url,
            output_format,
            file_request_headers,
            oauth_metadata_urls,
            file_encryption_key,
            import_directives,
            metadata,
            last_processed_line,
            file_resume_lines,
            completed_output_files,
            fhir_version,
            owner_subject,
            fetch_secrets_error,
        } = self;
        let file_resume_lines: Vec<(String, u64)> = file_resume_lines
            .iter()
            .map(|(url, line)| (redact_url(url), *line))
            .collect();
        let completed_output_files: Vec<String> = completed_output_files
            .iter()
            .map(|url| redact_url(url))
            .collect();
        f.debug_struct("ManifestWorkerView")
            .field("manifest_id", manifest_id)
            .field("manifest_url", &manifest_url.as_deref().map(redact_url))
            .field("fhir_base_url", &fhir_base_url.as_deref().map(redact_url))
            .field("output_format", output_format)
            .field("file_request_headers", &header_names(file_request_headers))
            .field("oauth_metadata_urls", oauth_metadata_urls)
            .field(
                "file_encryption_key",
                &file_encryption_key.as_ref().map(|_| "[redacted]"),
            )
            .field("import_directives", import_directives)
            .field("metadata", metadata)
            .field("last_processed_line", last_processed_line)
            .field("file_resume_lines", &file_resume_lines)
            .field("completed_output_files", &completed_output_files)
            .field("fhir_version", fhir_version)
            .field("owner_subject", owner_subject)
            .field("fetch_secrets_error", fetch_secrets_error)
            .finish()
    }
}

impl std::fmt::Debug for ManifestFetchParams<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Destructured without `..` so a new field fails to compile until it
        // is classified as secret or not.
        let Self {
            fhir_base_url,
            output_format,
            file_request_headers,
            oauth_metadata_urls,
            file_encryption_key,
            import_directives,
            metadata,
        } = self;
        f.debug_struct("ManifestFetchParams")
            .field("fhir_base_url", &fhir_base_url.map(redact_url))
            .field("output_format", output_format)
            .field("file_request_headers", &header_names(file_request_headers))
            .field("oauth_metadata_urls", oauth_metadata_urls)
            .field(
                "file_encryption_key",
                &file_encryption_key.map(|_| "[redacted]"),
            )
            .field("import_directives", import_directives)
            .field("metadata", metadata)
            .finish()
    }
}

/// A finalized status-manifest artifact (output / error / deleted NDJSON part) to record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmitFileRecord {
    /// The submitted manifest this artifact relates to (for `output[].manifestUrl`).
    pub manifest_url: Option<String>,
    /// `output`, `error`, or `deleted`.
    pub file_type: String,
    /// FHIR resource type (for `output` entries).
    pub resource_type: Option<String>,
    /// 0-based part index within one manifest generation, file type, and
    /// optional resource type.
    pub part_index: u32,
    /// Encoded storage key / path in the output store.
    pub file_path: String,
    /// Number of NDJSON lines in the artifact.
    pub line_count: u64,
    /// Size of the artifact in bytes.
    pub byte_count: u64,
    /// `countSeverity` breakdown JSON (for `error` artifacts).
    pub count_severity: Option<Value>,
}

/// A persisted status-manifest artifact row, read back when building the status manifest.
#[derive(Debug, Clone)]
pub struct SubmitFileRow {
    /// The submitted manifest this artifact relates to.
    pub manifest_url: Option<String>,
    /// `output`, `error`, or `deleted`.
    pub file_type: String,
    /// FHIR resource type (for `output` entries).
    pub resource_type: Option<String>,
    /// 0-based part index.
    pub part_index: u32,
    /// Fencing token of the worker that wrote it.
    pub fencing_token: u64,
    /// Exact owning manifest when the persisted row is manifest-aware.
    ///
    /// Non-SQL rows that predate manifest-aware identities decode as `None`.
    /// SQL migration may backfill `Some` for a legacy row.
    pub manifest_id: Option<String>,
    /// True when the row uses the legacy pre-manifest identity/location.
    ///
    /// SQL backends identify migrated legacy rows by their absent publication
    /// worker; non-SQL backends identify them by an absent manifest ID.
    pub legacy_locator: bool,
    /// Encoded storage key / path in the output store.
    pub file_path: String,
    /// Number of NDJSON lines in the artifact.
    pub line_count: u64,
    /// Size of the artifact in bytes.
    pub byte_count: u64,
    /// `countSeverity` breakdown JSON (for `error` artifacts).
    pub count_severity: Option<Value>,
}

/// Resolution of a poll token to its owning submission, for REST status/cancel/file auth.
#[derive(Debug, Clone)]
pub struct PollTokenTarget {
    /// The tenant the submission belongs to.
    pub tenant: TenantContext,
    /// The submission identified by the token.
    pub submission_id: SubmissionId,
    /// The OAuth subject that kicked off the submission (for ownership checks).
    pub owner_subject: Option<String>,
}

/// Strategy for atomically claiming the next available pending manifest.
///
/// Each backend reaches for its native primitive — `SELECT … FOR UPDATE SKIP LOCKED`
/// on Postgres, a process-local mutex on SQLite.
#[async_trait]
pub trait SubmitClaimStrategy: Send + Sync {
    /// Atomically transitions one eligible manifest (`pending`, or `processing` with
    /// an expired lease) to held-by-this-worker, bumping the fencing token and the
    /// manifest's attempt count in the same write, so a crash between the claim
    /// and the run still counts. The new count is [`ManifestLease::attempt`].
    /// Returns `Ok(None)` when no manifest is available.
    async fn claim_next_manifest(
        &self,
        worker_id: &WorkerId,
        lease_duration: Duration,
    ) -> StorageResult<Option<ManifestLease>>;

    /// Renews a lease the worker still holds; returns the new expiry, or
    /// `LeaseError::LeaseLost` if the manifest was reclaimed.
    async fn heartbeat(&self, lease: &ManifestLease) -> Result<DateTime<Utc>, LeaseError>;

    /// Hands a lease back early, on graceful shutdown, so another worker can
    /// claim the manifest at once instead of waiting out the lease (#1531).
    ///
    /// The manifest goes back to `pending`, fenced on `worker_id` +
    /// `fencing_token` and on still being `processing`, and gets back the
    /// attempt its claim charged: a shutdown is not a failure of the manifest,
    /// so rolling restarts must not spend its attempts. A later claim then
    /// finds it in the same state as a manifest whose lease lapsed, and that
    /// path is already safe:
    ///
    /// - the next run walks every file again from the top, and entries
    ///   already committed upsert idempotently. Each line is charged to the
    ///   counters once however many runs walk it (#1127), and byte progress
    ///   only moves forward (`MAX`);
    /// - result artifacts are published only together with the terminal
    ///   state, which a released run never reaches;
    /// - the deferred-index marker (#1125) is only set by a run that
    ///   finished.
    ///
    /// Returns whether the lease was released. `false` means this worker no
    /// longer held it (reclaimed, or moved out of `processing` by an abort),
    /// and nothing was written.
    async fn release(&self, lease: ManifestLease) -> StorageResult<bool>;
}

/// Every bulk-submit storage is the ledger the deferred rebuild clears when it
/// finishes: the marker lives on the manifest row it already owns (#1125).
#[async_trait]
impl<T: SubmitWorkerStorage> crate::search::reindex::DeferredReindexLedger for T {
    async fn rebuild_finished(&self, tenant: &TenantContext, manifest_id: &str) -> bool {
        let cleared = self.clear_manifest_index_pending(tenant, manifest_id).await;
        if let Err(e) = &cleared {
            tracing::warn!(
                tenant = %tenant.tenant_id(),
                manifest = %manifest_id,
                error = %e,
                "search index rebuilt, but the marker that says it was owed could not be cleared; startup may run it again"
            );
        }
        cleared.is_ok()
    }

    async fn load_checkpoint(
        &self,
        tenant: &TenantContext,
    ) -> StorageResult<Option<ReindexCheckpoint>> {
        self.load_reindex_checkpoint(tenant).await
    }

    async fn begin_checkpoint(
        &self,
        tenant: &TenantContext,
        checkpoint: &ReindexCheckpoint,
        continues: Option<&str>,
    ) -> StorageResult<bool> {
        self.begin_reindex_checkpoint(tenant, checkpoint, continues)
            .await
    }

    async fn save_checkpoint(
        &self,
        tenant: &TenantContext,
        run_id: &str,
        progress: &CheckpointProgress,
    ) -> StorageResult<bool> {
        self.save_reindex_checkpoint(tenant, run_id, progress).await
    }

    async fn clear_checkpoint(&self, tenant: &TenantContext, run_id: &str) -> StorageResult<()> {
        self.clear_reindex_checkpoint(tenant, run_id).await
    }
}

/// A manifest that was ingested with indexing deferred and whose search-index
/// rebuild has not finished — what a restarted server re-fires (#1125).
#[derive(Debug, Clone)]
pub struct PendingReindex {
    /// Tenant the manifest was ingested for.
    pub tenant: TenantContext,
    /// Submitter plus submission id.
    pub submission: SubmissionId,
    /// Manifest whose rebuild is outstanding.
    pub manifest_id: String,
    /// Resource types the manifest carried, sorted.
    pub resource_types: Vec<String>,
    /// When the manifest was registered — before any of its resources was
    /// written, on every run of it — so the resumed rebuild can start at
    /// that instant less the safety margin instead of walking the types
    /// whole (#945 L3). `None` when the row does not say.
    pub added_at: Option<DateTime<Utc>>,
}

/// Every manifest that still owes a rebuild, oldest first.
pub async fn all_manifests_awaiting_reindex<J>(jobs: &J) -> StorageResult<Vec<PendingReindex>>
where
    J: SubmitWorkerStorage + ?Sized,
{
    let mut limit = 256_u32;
    loop {
        let pending = jobs.list_manifests_awaiting_reindex(limit).await?;
        if pending.len() < limit as usize {
            return Ok(pending);
        }
        limit = limit.saturating_mul(8);
    }
}

/// Clears the marker of a `manifest` listed without a type, if it stored nothing:
/// no rebuild would ever clear it, and until then its submission is not purged
/// (#4342). If its counters say that it did store something, or cannot be read,
/// the marker stays.
pub async fn clear_empty_pending_reindex<J>(jobs: &J, manifest: &PendingReindex)
where
    J: BulkSubmitProvider + SubmitWorkerStorage + ?Sized,
{
    let cleared: StorageResult<bool> = async {
        let stored = jobs
            .get_manifest(
                &manifest.tenant,
                &manifest.submission,
                &manifest.manifest_id,
            )
            .await?;
        if stored.is_some_and(|stored| stored.processed_entries > 0) {
            return Ok(false);
        }
        jobs.clear_manifest_index_pending(&manifest.tenant, &manifest.manifest_id)
            .await?;
        Ok(true)
    }
    .await;
    let (submission, manifest_id) = (&manifest.submission, &manifest.manifest_id);
    match cleared {
        Ok(true) => tracing::info!(
            submission = %submission,
            manifest = %manifest_id,
            "the manifest stored no resource, so it owes no search-index rebuild"
        ),
        Ok(false) => tracing::warn!(
            submission = %submission,
            manifest = %manifest_id,
            "the manifest owes a search-index rebuild, but nothing says of which types; run $reindex to make its resources searchable. $reindex does not clear this marker, so the warning repeats and the submission is kept"
        ),
        Err(e) => tracing::warn!(
            submission = %submission,
            manifest = %manifest_id,
            error = %e,
            "could not tell whether the manifest owes a search-index rebuild; the next start looks again"
        ),
    }
}

/// Puts the manifests a stored checkpoint names ahead of their tenant's other
/// pending manifests, keeping the order otherwise (#4342).
///
/// The first manifest re-fired for a tenant starts a rebuild of its own, and a
/// rebuild can only continue from a checkpoint that names all of its manifests.
/// An older manifest that was still waiting when the server stopped would
/// otherwise go first and discard the progress of the rebuild that was running.
pub async fn order_pending_reindexes<J>(
    jobs: &J,
    pending: Vec<PendingReindex>,
) -> Vec<PendingReindex>
where
    J: SubmitWorkerStorage + ?Sized,
{
    let mut checkpoints: std::collections::HashMap<String, Option<ReindexCheckpoint>> =
        std::collections::HashMap::new();
    for manifest in &pending {
        let tenant_id = manifest.tenant.tenant_id().as_str();
        if checkpoints.contains_key(tenant_id) {
            continue;
        }
        let checkpoint = jobs
            .load_reindex_checkpoint(&manifest.tenant)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(
                    tenant = %tenant_id,
                    error = %e,
                    "could not read the search index rebuild checkpoint"
                );
                None
            });
        checkpoints.insert(tenant_id.to_string(), checkpoint);
    }
    checkpointed_first(pending, |manifest| {
        checkpoints
            .get(manifest.tenant.tenant_id().as_str())
            .and_then(Option::as_ref)
            .is_some_and(|checkpoint| checkpoint.names_manifest(&manifest.manifest_id))
    })
}

/// Moves the manifests `is_checkpointed` accepts to the front, keeping the
/// order within both groups.
fn checkpointed_first(
    pending: Vec<PendingReindex>,
    is_checkpointed: impl Fn(&PendingReindex) -> bool,
) -> Vec<PendingReindex> {
    let (mut first, rest): (Vec<_>, Vec<_>) = pending.into_iter().partition(is_checkpointed);
    first.extend(rest);
    first
}

/// Worker-owned mutations of manifest/submission state.
///
/// The fenced methods (those taking a [`ManifestLease`]) verify `worker_id` +
/// `fencing_token`: a guarded mutation affecting zero rows returns
/// `LeaseError::LeaseLost`, so a zombie worker cannot corrupt progress, file rows,
/// or terminal status after its manifest has been reclaimed.
#[async_trait]
pub trait SubmitWorkerStorage: Send + Sync {
    /// Loads the claimed manifest's fetch parameters and resume cursor. Fenced.
    async fn get_manifest_for_worker(
        &self,
        lease: &ManifestLease,
    ) -> Result<ManifestWorkerView, LeaseError>;

    /// Marks the manifest `processing`. Fenced.
    async fn mark_manifest_processing(&self, lease: &ManifestLease) -> Result<(), LeaseError>;

    /// Adds to the manifest's progress counters. Fenced.
    ///
    /// The counters are **cumulative across every run of the manifest** and are
    /// owned by the ingestion engine: each committed batch adds its own entries
    /// atomically with the rows it wrote (`processed_entries += success +
    /// skipped`, `failed_entries += errors`, `last_processed_line +=
    /// entries`). The worker only contributes the deltas no batch can see —
    /// a file it could not fetch or could not ingest at all — so both writers
    /// share one semantics and a resumed manifest never walks its progress
    /// backwards (#969).
    ///
    /// A batch charges each line of a named file once, however many runs walk
    /// it (#1127), so a resumed manifest's batch counts do not multiply. The
    /// worker's own deltas carry no line identity and are *not* idempotent: a
    /// file that fails again on a re-walk adds its failure again.
    /// Over-reporting is the safe direction — a status poller sees progress
    /// that only ever moves forward.
    async fn add_manifest_progress(
        &self,
        lease: &ManifestLease,
        processed_delta: u64,
        failed_delta: u64,
        lines_delta: u64,
    ) -> Result<(), LeaseError>;

    /// Idempotent update of the manifest's byte progress — bytes consumed so
    /// far across its files, and the summed advertised size of the files
    /// opened so far (both monotonic within a run). What the status
    /// endpoint's percentage is computed from. Fenced.
    async fn update_manifest_bytes(
        &self,
        lease: &ManifestLease,
        bytes_processed: u64,
        bytes_total: u64,
    ) -> Result<(), LeaseError>;

    /// Records the coarse pre-ingest phase and its `files_done`/`files_total`
    /// pair, so the status endpoint has something to say before the byte and
    /// entry counters move (#953). Purely cosmetic — callers log and continue
    /// on storage errors — but fenced all the same, so a zombie worker cannot
    /// rewrite the phase of a manifest that was reclaimed under it.
    async fn update_manifest_phase(
        &self,
        lease: &ManifestLease,
        phase: ManifestPhase,
        files_done: u64,
        files_total: u64,
    ) -> Result<(), LeaseError>;

    /// Records that `file_url` was walked to its end, so a later run of the
    /// manifest skips it (#1610). Fenced, and idempotent: recording a file
    /// twice is not an error. Read back through
    /// [`ManifestWorkerView::completed_output_files`].
    ///
    /// A finished file is progress, so recording it also clears the
    /// manifest's attempt count: neither this claim nor the ones spent before
    /// it count toward the cap. The backends that keep a line watermark per
    /// file (SQLite, PostgreSQL, MongoDB) do the same when a committed batch
    /// moves that watermark.
    async fn record_output_file_done(
        &self,
        lease: &ManifestLease,
        file_url: &str,
    ) -> Result<(), LeaseError>;

    /// Idempotent upsert of a finalized status-manifest artifact row. Fenced.
    ///
    /// SQL adapters stage the row and keep it hidden until publication; the
    /// `finish`/`fail` publication transaction makes the full generation visible.
    async fn record_submit_file(
        &self,
        lease: &ManifestLease,
        file: &SubmitFileRecord,
    ) -> Result<(), LeaseError>;

    /// Publishes the complete artifact set with the manifest's terminal state.
    ///
    /// SQL adapters perform canonical validation, full-set replacement, and the
    /// fenced terminal-state update in one transaction. A same-token replay must
    /// return [`ManifestPublicationResult::AlreadyPublished`] only when the exact
    /// artifact set and terminal state match; a stale lease is `LeaseLost`.
    ///
    /// MongoDB and S3 retain the existing fenced, non-atomic sequencing: validate
    /// the canonical set, record each artifact in turn, then write the terminal
    /// state. Those adapters do not provide atomic full-set publication or
    /// same-token replay markers.
    ///
    /// `index_pending` names the types of the search-index rebuild the manifest
    /// owes from here on, `None` when it owes none. A store that keeps the
    /// marker ([`Self::records_index_pending`]) writes it, with everything
    /// [`Self::mark_manifest_index_pending`] does, in the same atomic write that
    /// makes the manifest terminal: nothing looks at a terminal manifest again,
    /// so a stop between two writes would lose the rebuild for good (#4342).
    /// `AlreadyPublished` does not set it again.
    async fn publish_manifest_artifacts(
        &self,
        lease: &ManifestLease,
        files: &[SubmitFileRecord],
        terminal: ManifestPublicationStatus,
        index_pending: Option<&[String]>,
    ) -> Result<ManifestPublicationResult, LeaseError>;

    /// Marks the manifest `completed`. Fenced.
    async fn finish_manifest(&self, lease: &ManifestLease) -> Result<(), LeaseError>;

    /// Reclaims write-ahead-log space at a file boundary, when the backend
    /// keeps one (#978). SQLite's WAL grows without bound under a long ingest
    /// because its passive auto-checkpoint keeps yielding to the back-to-back
    /// batch writers; a multi-gigabyte WAL then slows every read (the status
    /// poll included) and doubles disk use. The worker calls this once per
    /// output file — a point where no batch holds the write lock — so the WAL
    /// is folded back into the database between files. Backends without a
    /// SQLite-style WAL (PostgreSQL, MongoDB, S3) leave the default no-op.
    async fn checkpoint_after_file(&self) {}

    /// Called before a manifest that defers indexing writes its first file,
    /// so the store can drop an index that is cheaper to rebuild once than to
    /// maintain row by row (PostgreSQL: the patient export GIN index on
    /// `resources`). `estimated_resources` is how many resources the run is
    /// about to write, when the manifest says; a store uses it to leave the
    /// index alone for a small increment.
    ///
    /// `Ok(true)` means a window is open and the caller owes one
    /// [`Self::end_bulk_ingest`], however the run ends. The default opens none.
    async fn begin_bulk_ingest(&self, estimated_resources: Option<u64>) -> StorageResult<bool> {
        let _ = estimated_resources;
        Ok(false)
    }

    /// Closes the window [`Self::begin_bulk_ingest`] opened: the store rebuilds
    /// what it dropped.
    async fn end_bulk_ingest(&self) -> StorageResult<()> {
        Ok(())
    }

    /// Marks the manifest `failed` with a message. Fenced.
    async fn fail_manifest(
        &self,
        lease: &ManifestLease,
        error_message: &str,
    ) -> Result<(), LeaseError>;

    /// Pushes every resource this manifest ingested into the deployment's
    /// secondary search indexes, before the receipt is written, and marks the
    /// ones a secondary rejected as `processing-error`. Backends that index
    /// themselves have nothing to push and report an empty sync. Fenced.
    async fn sync_ingested(&self, lease: &ManifestLease) -> Result<IngestSyncReport, LeaseError> {
        let _ = lease;
        Ok(IngestSyncReport::default())
    }

    // ---- REST-facing (unfenced) submission/poll-token/artifact lifecycle ----

    /// Persists the remote-fetch parameters for a manifest that the kickoff handler
    /// added via [`crate::core::bulk_submit::BulkSubmitProvider::add_manifest`].
    ///
    /// `file_request_headers` / `oauth_metadata_urls` / `import_directives` /
    /// `metadata` are stored as JSON arrays; `file_encryption_key` as a JSON object.
    async fn set_manifest_fetch_params(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
        manifest_id: &str,
        params: ManifestFetchParams<'_>,
    ) -> StorageResult<()>;

    /// Marks a previously-submitted manifest (identified by its submitted
    /// `manifest_url`) as `replaced`, for `replacesManifestUrl` handling. Returns the
    /// `manifest_id`s that were superseded (so the caller can roll back their changes).
    async fn replace_manifest_by_url(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
        manifest_url: &str,
    ) -> StorageResult<Vec<String>>;

    /// Persists kickoff metadata (owner subject, request URL, access-token posture).
    async fn set_submission_kickoff_meta(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
        owner_subject: Option<&str>,
        request_url: &str,
        requires_access_token: bool,
    ) -> StorageResult<()>;

    /// Idempotently mints + stores a poll token on the submission (UNIQUE index
    /// guards collisions). Returns the existing token if one is already set.
    async fn ensure_poll_token(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<String>;

    /// Resolves a poll token to its submission, or `None` after deletion/unknown.
    async fn resolve_poll_token(&self, token: &str) -> StorageResult<Option<PollTokenTarget>>;

    /// Clears the poll token so subsequent [`Self::resolve_poll_token`] returns `None`.
    async fn clear_poll_token(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<()>;

    /// Lists the recorded status-manifest artifact rows for a submission.
    async fn list_submit_files(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<Vec<SubmitFileRow>>;

    /// Deletes the `bulk_submit_files` rows for a submission (idempotent).
    ///
    /// **Note:** the persistence layer holds no reference to the output store, so
    /// removing the underlying NDJSON objects is orchestrated by the caller (REST
    /// DELETE handler / TTL cleanup task), which lists files via
    /// [`Self::list_submit_files`], deletes them from the output store, then calls
    /// this to drop the rows.
    async fn delete_submission_artifacts(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<()>;

    /// Counts submissions with work in flight for a tenant (per-tenant
    /// concurrency cap).
    ///
    /// A submission counts while it still has work pending: `in-progress`
    /// with no manifests yet (opened, awaiting its first kick-off), or
    /// `in-progress` or `complete` with at least one non-terminal manifest.
    /// `complete` only says that no further requests are expected; a manifest
    /// queued by the closing kick-off itself is still claimed and ingested, so
    /// it keeps the place until it finishes. A drained submission — open per
    /// the spec so `replacesManifestUrl` can still land, but with every
    /// manifest terminal — holds no slot: the cap bounds concurrent
    /// ingestion, and a submitter that never sends the closing
    /// `submissionStatus=completed` must not leak its tenant's slots forever
    /// (#850). A new manifest on a drained submission makes it count again.
    async fn count_active_submissions(&self, tenant: &TenantContext) -> StorageResult<u64>;

    /// Counts submissions with work in flight across *all* tenants, by the
    /// same rule as [`Self::count_active_submissions`] — used to enforce the
    /// server-wide cap on kick-offs whose tenant is not validated by
    /// authentication.
    async fn count_active_submissions_all_tenants(&self) -> StorageResult<u64>;

    /// Lists submissions due for cleanup, across all tenants, for the periodic
    /// cleanup task (bounded by `limit`, oldest `updated_at` first).
    ///
    /// A submission is listed only when `updated_at < now - ttl` **and** it is
    /// either `aborted`, or `complete` / `in-progress` with no `pending` /
    /// `processing` manifest (finished, or abandoned). A submission with
    /// unfinished manifests is never listed: the worker heartbeat does not
    /// move `updated_at`, so age alone does not mean idle. That holds for
    /// `complete` too -- it says the submitter will send no further manifests,
    /// not that the registered ones are done, and a large manifest can ingest
    /// for longer than the TTL. Nor is a submission listed, `aborted` ones
    /// included, while a manifest of it owes a search-index rebuild
    /// ([`Self::mark_manifest_index_pending`]): the marker goes with the manifest,
    /// and a restart would then not resume the rebuild (#4342).
    /// Each entry carries the stored status so [`sweep_expired_submissions`]
    /// can abort the abandoned ones (which resets `updated_at`, giving them one
    /// more TTL of grace) and purge the terminal ones.
    async fn list_expired_submissions(
        &self,
        now: DateTime<Utc>,
        ttl: Duration,
        limit: u32,
    ) -> StorageResult<Vec<ExpiredSubmission>>;

    /// Permanently deletes a terminal submission and everything hanging off it:
    /// the submission row/record, its manifests, entry receipts, change records,
    /// per-file progress and submit-file rows (#2280).
    ///
    /// Re-checks atomically that the submission is still terminal, that
    /// `updated_at < cutoff` and that it has no `pending` / `processing`
    /// manifest and none that owes a search-index rebuild; returns `Ok(false)` (and deletes nothing) when it is not, or
    /// when it no longer exists. Idempotent. Callers must delete the
    /// output-store objects first ([`sweep_expired_submissions`] does): once the
    /// record is gone nothing can find those objects any more.
    async fn purge_submission(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
        cutoff: DateTime<Utc>,
    ) -> StorageResult<bool>;

    /// Records that this manifest's resources were ingested with indexing
    /// deferred, so the search-index rebuild they still owe survives a restart
    /// (#1125). `resource_types` are the types the rebuild covers; a backend
    /// may store them or derive them again in
    /// [`Self::list_manifests_awaiting_reindex`]. The default does nothing: a
    /// backend that cannot record it behaves exactly as before, and says so
    /// through [`Self::records_index_pending`].
    ///
    /// The worker does not call this: it has the marker written by
    /// [`Self::publish_manifest_artifacts`]. This marks a manifest outside a
    /// publication.
    async fn mark_manifest_index_pending(
        &self,
        lease: &ManifestLease,
        resource_types: &[String],
    ) -> StorageResult<()> {
        let _ = (lease, resource_types);
        Ok(())
    }

    /// Whether this store keeps the #1125 marker, i.e. overrides
    /// [`Self::mark_manifest_index_pending`] and
    /// [`Self::list_manifests_awaiting_reindex`]. A store that does not can
    /// still ingest with indexing deferred, but a restart before the rebuild
    /// ends leaves the manifest unsearchable until an operator runs
    /// `$reindex`; startup warns about it (#1283).
    fn records_index_pending(&self) -> bool {
        false
    }

    /// Clears the marker [`Self::mark_manifest_index_pending`] set, once the
    /// rebuild has run.
    async fn clear_manifest_index_pending(
        &self,
        tenant: &TenantContext,
        manifest_id: &str,
    ) -> StorageResult<()> {
        let (_, _) = (tenant, manifest_id);
        Ok(())
    }

    /// Manifests that still owe a rebuild, oldest first — what a restarted
    /// server has to re-fire. The default returns nothing.
    async fn list_manifests_awaiting_reindex(
        &self,
        limit: u32,
    ) -> StorageResult<Vec<PendingReindex>> {
        let _ = limit;
        Ok(Vec::new())
    }

    /// The progress of the tenant's automatic rebuild, if any is stored and
    /// this build can read it (#4342). See
    /// [`crate::search::reindex_checkpoint`] for what a store that overrides
    /// the checkpoint methods has to guarantee. The defaults store nothing,
    /// so an interrupted rebuild starts over.
    async fn load_reindex_checkpoint(
        &self,
        tenant: &TenantContext,
    ) -> StorageResult<Option<ReindexCheckpoint>> {
        let _ = tenant;
        Ok(None)
    }

    /// Stores `checkpoint` as the tenant's, and returns whether it did.
    ///
    /// With `continues: None` it replaces the old one, whoever owned it; this is
    /// the only checkpoint call that creates a row, and it returns `false` only
    /// if the store keeps no checkpoints. With `Some(run_id)` the checkpoint was
    /// read from that run, and takes over from it only if the run still owns it:
    /// one that was invalidated since must not come back. It must never insert.
    async fn begin_reindex_checkpoint(
        &self,
        tenant: &TenantContext,
        checkpoint: &ReindexCheckpoint,
        continues: Option<&str>,
    ) -> StorageResult<bool> {
        let (_, _, _) = (tenant, checkpoint, continues);
        Ok(false)
    }

    /// Overwrites the progress of the tenant's checkpoint if `run_id` still
    /// owns it. `false` means it does not (taken over, purged or invalidated)
    /// and nothing was written; it must never insert.
    async fn save_reindex_checkpoint(
        &self,
        tenant: &TenantContext,
        run_id: &str,
        progress: &CheckpointProgress,
    ) -> StorageResult<bool> {
        let (_, _, _) = (tenant, run_id, progress);
        Ok(false)
    }

    /// Deletes the tenant's checkpoint if `run_id` still owns it.
    async fn clear_reindex_checkpoint(
        &self,
        tenant: &TenantContext,
        run_id: &str,
    ) -> StorageResult<()> {
        let (_, _) = (tenant, run_id);
        Ok(())
    }

    /// Deletes the checkpoints of every tenant that has no manifest awaiting
    /// a rebuild, and returns how many. Startup calls it: nothing will ever
    /// resume those.
    async fn clear_orphaned_reindex_checkpoints(&self) -> StorageResult<u64> {
        Ok(0)
    }

    /// Records a transaction time on the submission when its status manifest is first
    /// finalized (idempotent — only sets if currently unset).
    async fn ensure_transaction_time(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<DateTime<Utc>>;
}

/// A submission selected by [`SubmitWorkerStorage::list_expired_submissions`].
#[derive(Debug, Clone)]
pub struct ExpiredSubmission {
    /// Owning tenant.
    pub tenant: TenantContext,
    /// Submission identifier.
    pub id: SubmissionId,
    /// Stored status: `InProgress` here means abandoned (no unfinished manifest).
    pub status: SubmissionStatus,
}

/// Outcome counters of one [`sweep_expired_submissions`] pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SweepReport {
    /// Abandoned `in-progress` submissions that were aborted (purged a TTL later).
    pub aborted: u64,
    /// Terminal submissions deleted entirely.
    pub purged: u64,
    /// Submissions that changed between listing and purge and were left alone.
    pub skipped: u64,
    /// Submissions with at least one failed step (retried on the next pass).
    pub failed: u64,
}

/// Maximum batches drained by one [`sweep_expired_submissions`] pass.
const SWEEP_MAX_PAGES: u32 = 100;

/// Cleans up expired submissions: drains `list_expired_submissions` in batches
/// of `batch` until a short batch comes back, no progress was made, or
/// [`SWEEP_MAX_PAGES`] is reached (so a row that always fails cannot loop forever).
///
/// * `in-progress` (abandoned): abort, delete output objects and submit-file
///   rows, clear the poll token. The abort moves `updated_at` to now, so the
///   submission is purged one TTL later.
/// * terminal: delete the output objects first and only if that succeeded
///   [`SubmitWorkerStorage::purge_submission`] (files before the record, or the
///   objects become unreachable).
///
/// Every error is logged with `warn!` and counted in [`SweepReport::failed`].
pub async fn sweep_expired_submissions(
    jobs: &dyn BulkSubmitJobStore,
    output: &dyn ExportOutputStore,
    now: DateTime<Utc>,
    ttl: Duration,
    batch: u32,
) -> SweepReport {
    let mut report = SweepReport::default();
    let cutoff =
        now - chrono::Duration::from_std(ttl).unwrap_or_else(|_| chrono::Duration::seconds(86_400));
    for _ in 0..SWEEP_MAX_PAGES {
        let expired = match jobs.list_expired_submissions(now, ttl, batch).await {
            Ok(v) => v,
            Err(e) => {
                tracing::error!("submit cleanup scan failed: {e}");
                report.failed += 1;
                break;
            }
        };
        let full = expired.len() as u32 >= batch;
        let mut progressed = false;
        for ExpiredSubmission { tenant, id, status } in expired {
            let job_id = crate::core::submission_output_job_id(&id);
            if status == SubmissionStatus::InProgress {
                if let Err(e) = jobs.abort_submission(&tenant, &id, "expired").await {
                    // Raced to a terminal state: handled as such on a later page/pass.
                    if !matches!(
                        e,
                        StorageError::BulkSubmit(BulkSubmitError::AlreadyComplete { .. })
                    ) {
                        tracing::warn!("submit cleanup: abort of {id} failed: {e}");
                        report.failed += 1;
                        continue;
                    }
                }
                let mut ok = true;
                if let Err(e) = output.delete_job_outputs(&tenant, &job_id).await {
                    tracing::warn!("submit cleanup: deleting outputs of {id} failed: {e}");
                    ok = false;
                }
                if let Err(e) = jobs.delete_submission_artifacts(&tenant, &id).await {
                    tracing::warn!("submit cleanup: deleting artifacts of {id} failed: {e}");
                    ok = false;
                }
                if let Err(e) = jobs.clear_poll_token(&tenant, &id).await {
                    tracing::warn!("submit cleanup: clearing poll token of {id} failed: {e}");
                    ok = false;
                }
                if ok {
                    report.aborted += 1;
                    progressed = true;
                } else {
                    report.failed += 1;
                }
                continue;
            }
            if let Err(e) = output.delete_job_outputs(&tenant, &job_id).await {
                tracing::warn!("submit cleanup: deleting outputs of {id} failed: {e}");
                report.failed += 1;
                continue;
            }
            // Idempotent; the poll token is normally already gone.
            if let Err(e) = jobs.clear_poll_token(&tenant, &id).await {
                tracing::debug!("submit cleanup: clearing poll token of {id}: {e}");
            }
            match jobs.purge_submission(&tenant, &id, cutoff).await {
                Ok(true) => {
                    report.purged += 1;
                    progressed = true;
                }
                Ok(false) => report.skipped += 1,
                Err(e) => {
                    tracing::warn!("submit cleanup: purge of {id} failed: {e}");
                    report.failed += 1;
                }
            }
        }
        if !full || !progressed {
            break;
        }
    }
    report
}

/// Marker trait composing the submit job-state surfaces a worker + REST layer needs.
///
/// Only the SQLite and Postgres backends implement this; it is held as an
/// `Arc<dyn BulkSubmitJobStore>` and selected at bootstrap by `HFS_BULK_SUBMIT_BACKEND`.
pub trait BulkSubmitJobStore:
    BulkSubmitProvider
    + StreamingBulkSubmitProvider
    + BulkSubmitRollbackProvider
    + SubmitWorkerStorage
    + SubmitClaimStrategy
{
}

impl<T> BulkSubmitJobStore for T where
    T: BulkSubmitProvider
        + StreamingBulkSubmitProvider
        + BulkSubmitRollbackProvider
        + SubmitWorkerStorage
        + SubmitClaimStrategy
{
}

/// Rebuilds deferred search indexes once a manifest finishes ingesting
/// (bulk fast-load, #903). Implemented over the reindex machinery by the
/// server wiring; fire-and-forget from the worker's perspective.
#[derive(Clone, Debug, Default)]
pub struct DeferredReindexContext {
    /// Submission whose completed manifest requested the rebuild.
    pub submission_id: Option<String>,
    /// Completed manifest that requested the rebuild.
    pub manifest_id: Option<String>,
    /// A lower bound of the `last_updated` of every resource the manifest
    /// wrote: its registration time less a safety margin (#945 L3, see
    /// [`deferred_reindex_since`]). A hook that honours it rebuilds only
    /// resources of the requested types stored since then, instead of the
    /// types whole, tenant-wide. `None` asks for the whole types, as before.
    pub ingested_since: Option<DateTime<Utc>>,
    /// The rebuilds this one is resumed with, if a restarted server does.
    pub resumed: Option<ResumedRebuilds>,
}

/// The rebuilds one start resumes, over all tenants. The stop may have taken the
/// counters the store keeps its planner statistics by, so they are refreshed
/// whatever the size of the rebuilds, but only once, after the last of them: the
/// tables are the same for every tenant (#4342).
#[derive(Clone, Debug)]
pub struct ResumedRebuilds(Arc<std::sync::atomic::AtomicUsize>);

impl ResumedRebuilds {
    /// `manifests` is how many of them [`fire_deferred_reindex`] is called for.
    pub fn new(manifests: usize) -> Self {
        Self(Arc::new(manifests.into()))
    }

    /// Notes that the rebuild of one manifest is over, and returns whether it was
    /// the last.
    pub(crate) fn finish_one(&self) -> bool {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel) == 1
    }
}

/// How the deferred rebuild after a manifest is scoped to what the manifest
/// wrote (#945 L3), instead of walking its resource types tenant-wide: a
/// 5,000-resource increment into a tenant holding millions used to cost a
/// walk over the millions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeferredReindexScoping {
    /// Subtracted from the manifest's registration time to get the
    /// `last_updated` floor a time-scoped rebuild starts at
    /// (`HFS_BULK_SUBMIT_REINDEX_SINCE_MARGIN`). Every resource the manifest
    /// wrote is stamped by the ingesting process's clock, after the manifest
    /// was registered; the margin absorbs clock skew between the node that
    /// registered it and the one that ingested it.
    pub since_margin: Duration,
    /// Up to this many entries, the manifest's receipts name the resources
    /// its rebuild fetches one by one (`HFS_BULK_SUBMIT_REINDEX_IDS_MAX`):
    /// exact on every backend, S3 included, which has no time index. Above
    /// it — or at `0` — the rebuild is scoped by time instead.
    pub ids_max: u64,
}

/// `HFS_BULK_SUBMIT_REINDEX_SINCE_MARGIN`'s default: 15 minutes.
pub const DEFAULT_REINDEX_SINCE_MARGIN: Duration = Duration::from_secs(15 * 60);

/// `HFS_BULK_SUBMIT_REINDEX_IDS_MAX`'s default. The same order of magnitude
/// as the retry cap of the automatic coordinator, and for the same reason:
/// every named resource is held in memory until its generation runs.
pub const DEFAULT_REINDEX_IDS_MAX: u64 = 50_000;

impl Default for DeferredReindexScoping {
    fn default() -> Self {
        Self {
            since_margin: DEFAULT_REINDEX_SINCE_MARGIN,
            ids_max: DEFAULT_REINDEX_IDS_MAX,
        }
    }
}

/// The `last_updated` floor of the rebuild a manifest owes (#945 L3): its
/// registration time less `margin`. Saturates at the registration time when
/// the margin cannot be represented.
pub fn deferred_reindex_since(added_at: DateTime<Utc>, margin: Duration) -> DateTime<Utc> {
    chrono::Duration::from_std(margin)
        .ok()
        .and_then(|margin| added_at.checked_sub_signed(margin))
        .unwrap_or(added_at)
}

/// Receipts read per page while collecting a manifest's resources.
const LEDGER_PAGE: u32 = 1000;

/// The resources a manifest wrote, from its receipts (#945 L3): every
/// `success` entry's `(type, id)`, deduplicated and sorted. `Ok(None)` when
/// the manifest has more than `ids_max` entries (or `ids_max` is `0`), so
/// the caller scopes the rebuild by time instead of holding every id, when
/// the manifest's authoritative `total_entries` exceeds `counts.total` (for
/// example, a manifest ingested under `errors_only` and resumed under `all`),
/// and when the counts report successes that no receipt names. An
/// entry that was skipped as unchanged is a `success` too and is included:
/// it costs one needless rebuild of a resource that was already indexed,
/// never a missed one.
pub async fn deferred_reindex_ledger_ids<J>(
    jobs: &J,
    tenant: &TenantContext,
    submission: &SubmissionId,
    manifest_id: &str,
    ids_max: u64,
) -> StorageResult<Option<Vec<crate::search::ResourceRef>>>
where
    J: BulkSubmitProvider + ?Sized,
{
    if ids_max == 0 {
        return Ok(None);
    }
    let counts = jobs
        .get_entry_counts(tenant, submission, manifest_id)
        .await?;
    if counts.total > ids_max {
        return Ok(None);
    }
    // Authoritative manifest entry total catches receipts omitted by an
    // earlier `errors_only` run even after restarting under `all` mode
    // (where `get_entry_counts` only counts stored rows in `bulk_entry_results`).
    if let Some(manifest) = jobs.get_manifest(tenant, submission, manifest_id).await?
        && manifest.total_entries > counts.total
    {
        return Ok(None);
    }
    let mut resources = std::collections::BTreeSet::new();
    let mut success_receipts_seen: u64 = 0;
    let mut continuation = None;
    loop {
        let page = jobs
            .get_entry_results_page(
                tenant,
                submission,
                manifest_id,
                Some(BulkEntryOutcome::Success),
                LEDGER_PAGE,
                continuation.as_ref(),
            )
            .await?;
        for entry in page.entries {
            success_receipts_seen = success_receipts_seen.saturating_add(1);
            if let Some(id) = entry.result.resource_id {
                resources.insert(crate::search::ResourceRef::new(
                    entry.result.resource_type,
                    id,
                ));
            }
        }
        // The count said the manifest fits; a ledger that keeps growing past
        // it is not one to hold in memory.
        if resources.len() as u64 > ids_max {
            return Ok(None);
        }
        match page.next {
            Some(next) => continuation = Some(next),
            None => break,
        }
    }
    // Preserve the empty-ledger return value (`Ok(Some([]))`, which falls back
    // to type/time scoping and logs the standard info line) when no resource
    // ids were found. When SOME success receipts were stored (e.g. a success
    // carrying an `OperationOutcome` under `errors_only`, or a mode switch
    // mid-manifest) but fewer than `counts.success`, the ledger is incomplete
    // and must return `Ok(None)` so the caller rebuilds by type and time
    // instead of reindexing only the partial subset.
    if !resources.is_empty() && success_receipts_seen < counts.success {
        return Ok(None);
    }
    Ok(Some(resources.into_iter().collect()))
}

/// Fires the rebuild a finished manifest owes, scoped to what it wrote
/// (#945 L3). Shared by the worker, right after the manifest's files, and by
/// the startup resume of a rebuild an earlier run left outstanding (#1125),
/// so both decide the same way:
///
/// * a manifest of at most `scoping.ids_max` entries names its resources
///   from its receipts and the hook rebuilds exactly those — on every
///   backend, by point lookup;
/// * otherwise the hook gets the manifest's types with a floor of
///   `added_at - scoping.since_margin`, and a source that can page by
///   `last_updated` rebuilds only what was stored since then; one that
///   cannot (S3) rebuilds the types whole, as before.
///
/// A ledger that cannot be read, or that names nothing, falls back to the
/// time-scoped types: the receipts are an optimisation, never the only
/// record that a rebuild is owed.
///
/// `resumed` is [`DeferredReindexContext::resumed`].
#[allow(clippy::too_many_arguments)]
pub async fn fire_deferred_reindex<J>(
    jobs: &J,
    hook: &dyn DeferredReindexHook,
    tenant: &TenantContext,
    submission: &SubmissionId,
    manifest_id: &str,
    types: Vec<String>,
    added_at: Option<DateTime<Utc>>,
    scoping: DeferredReindexScoping,
    resumed: Option<&ResumedRebuilds>,
) where
    J: BulkSubmitProvider + ?Sized,
{
    let context = DeferredReindexContext {
        submission_id: Some(submission.to_string()),
        manifest_id: Some(manifest_id.to_string()),
        ingested_since: added_at
            .map(|added_at| deferred_reindex_since(added_at, scoping.since_margin)),
        resumed: resumed.cloned(),
    };
    match deferred_reindex_ledger_ids(jobs, tenant, submission, manifest_id, scoping.ids_max).await
    {
        Ok(Some(resources)) if !resources.is_empty() => {
            tracing::info!(
                submission = %submission,
                manifest = %manifest_id,
                resources = resources.len(),
                types = ?types,
                "bulk fast-load: rebuilding search index entries for the resources the manifest wrote"
            );
            hook.reindex_resources_with_context(tenant, resources, context)
                .await;
            return;
        }
        Ok(Some(_)) => tracing::info!(
            submission = %submission,
            manifest = %manifest_id,
            "bulk fast-load: the manifest's receipts name no resource; rebuilding its types since it was registered"
        ),
        Ok(None) => {}
        Err(error) => tracing::warn!(
            submission = %submission,
            manifest = %manifest_id,
            error = %error,
            "bulk fast-load: could not read the manifest's receipts; rebuilding its types since it was registered"
        ),
    }
    tracing::info!(
        submission = %submission,
        manifest = %manifest_id,
        types = ?types,
        since = ?context.ingested_since.map(|since| since.to_rfc3339()),
        "bulk fast-load: rebuilding deferred search indexes"
    );
    hook.reindex_types_with_context(tenant, types, context)
        .await;
}

/// Receives automatic reindex requests after deferred bulk ingestion.
#[async_trait]
pub trait DeferredReindexHook: Send + Sync {
    /// Kicks a reindex of the given resource types for the tenant.
    async fn reindex_types(&self, tenant: &TenantContext, resource_types: Vec<String>);

    /// Kicks a reindex and supplies bulk-submit identifiers for diagnostics.
    ///
    /// Existing hook implementations need not retain or interpret this
    /// context. The default preserves the original hook contract.
    async fn reindex_types_with_context(
        &self,
        tenant: &TenantContext,
        resource_types: Vec<String>,
        _context: DeferredReindexContext,
    ) {
        self.reindex_types(tenant, resource_types).await;
    }

    /// Kicks a reindex of individual resources: the ones an ingest-time
    /// index sink could not index (#939). The default widens to their types,
    /// which every existing hook already handles.
    async fn reindex_resources_with_context(
        &self,
        tenant: &TenantContext,
        resources: Vec<crate::search::ResourceRef>,
        context: DeferredReindexContext,
    ) {
        let types: std::collections::BTreeSet<String> = resources
            .into_iter()
            .map(|resource| resource.resource_type)
            .collect();
        self.reindex_types_with_context(tenant, types.into_iter().collect(), context)
            .await;
    }

    /// Waits while so much named work is queued that more should not be read
    /// yet. For a restarted server, which may find any number of manifests
    /// pending; the worker never waits.
    async fn wait_for_room(&self) {}
}

/// Turns each committed ingestion batch into [`WriteEvent::Counts`] for the
/// worker's [`WriteObserver`] (#1078).
///
/// Attached to the options every `output` file ingests with, so the engine
/// reports each batch the moment it commits: the live counts follow an import
/// batch by batch instead of jumping once per file, and a batch that committed
/// stays reported when its file later fails, the ingest is cancelled, or the
/// worker's lease is lost. A reclaimed manifest re-walks its files from the
/// top, but the entries re-ingested there carry ids that already exist, so the
/// engine reports them as updates — the resources are not counted twice.
struct BatchCountsReporter {
    observer: Arc<dyn WriteObserver>,
}

#[async_trait]
impl BatchCommitObserver for BatchCountsReporter {
    async fn batch_committed(&self, batch: &BatchCommitted<'_>) {
        // (created, updated) per resource type; only successes wrote.
        let mut per_type = std::collections::BTreeMap::<&str, (u64, u64)>::new();
        for result in batch.results.iter().filter(|r| r.is_success()) {
            let tally = per_type.entry(result.resource_type.as_str()).or_default();
            if result.created {
                tally.0 += 1;
            } else {
                tally.1 += 1;
            }
        }
        let at = Utc::now();
        for (resource_type, (created, updated)) in per_type {
            self.observer.on_write(&WriteEvent::Counts {
                tenant: batch.tenant.tenant_id().clone(),
                resource_type: resource_type.to_string(),
                created,
                updated,
                deleted: 0,
                origin: WriteOrigin::BulkSubmit,
                at,
            });
        }
    }
}

/// The default in-process submit worker.
///
/// Binds a [`BulkSubmitJobStore`] (job state + claim + worker storage + ingestion
/// engine), a [`SubmitInputFetcher`] (remote manifest + NDJSON fetch), and an
/// [`ExportOutputStore`] (where status-manifest artifacts go), and drives a claimed
/// manifest to completion: fetch → ingest each `output` file via the existing
/// `process_ndjson_stream` engine → sync ingested resources to secondary search
/// indexes ([`SubmitWorkerStorage::sync_ingested`], #1007) → emit `output`/`error`
/// artifacts → finish.
pub struct DefaultSubmitWorker<Js: ?Sized, Fetcher: ?Sized, Os: ?Sized> {
    jobs: Arc<Js>,
    fetcher: Arc<Fetcher>,
    output: Arc<Os>,
    #[allow(dead_code)]
    worker_id: WorkerId,
    /// Bulk fast-load (#903): ingest without search indexing, then reindex.
    defer_indexing: bool,
    /// Rebuilds the deferred indexes after each finished manifest. Without a
    /// hook, deferred mode still ingests and logs that $reindex is owed.
    reindex_hook: Option<Arc<dyn DeferredReindexHook>>,
    /// How that rebuild is scoped to what the manifest wrote (#945 L3).
    reindex_scoping: DeferredReindexScoping,
    /// Told what each committed batch and each successful `deleted`-file
    /// removal wrote (dashboard live counts, #1078).
    write_observer: Option<Arc<dyn WriteObserver>>,
    /// How many of a manifest's `output` files to ingest at once (#fan-out).
    /// `1` keeps the historical sequential behavior. Higher values overlap
    /// per-file fetch, parse, and write, which a concurrent-writer backend
    /// (PostgreSQL) turns into near-linear throughput; SQLite's single writer
    /// caps the gain but still benefits from overlapped fetch and extraction.
    file_concurrency: usize,
    /// Runs each admitted output file in its own Tokio task. Kept optional so
    /// library callers whose fetcher or output store borrows local state keep
    /// the inline path and its non-`'static` bounds.
    owned_file_executor: Option<Arc<dyn OwnedFileExecutor>>,
    /// Entries per ingest transaction (`HFS_BULK_SUBMIT_BATCH_SIZE`, #1127).
    /// `None` keeps the engine's default.
    batch_size: Option<u32>,
    /// Wall-clock budget for fetching the remote manifest
    /// (`HFS_BULK_SUBMIT_MANIFEST_FETCH_TIMEOUT`): the one request of a run
    /// that the idle read timeout cannot bound, since a body that keeps
    /// producing bytes never idles.
    manifest_fetch_timeout: Duration,
    /// Wall-clock budget for sizing a manifest's output files before the
    /// ingest (`HFS_BULK_SUBMIT_SIZING_TIMEOUT`). A slow answer to a size
    /// probe is not an error, so nothing else bounds the phase.
    sizing_timeout: Duration,
    /// Claims one manifest may use in a row without making progress
    /// (`HFS_BULK_SUBMIT_MAX_ATTEMPTS`). A claim past it fails the manifest
    /// instead of running it.
    max_attempts: u32,
    /// Wall-clock time one run may spend on input files that could not be
    /// opened or whose stream failed after it opened
    /// (`HFS_BULK_SUBMIT_FAILED_FETCH_BUDGET`). Once it is spent the
    /// remaining files are not fetched.
    failed_fetch_budget: Duration,
    /// Most files one manifest may list, `output` and `deleted` together
    /// (`HFS_BULK_SUBMIT_MAX_MANIFEST_FILES`). A manifest listing more
    /// fails before any of its files is fetched.
    max_manifest_files: u64,
    /// Wall-clock ceiling on one run of a manifest, from the start of the run
    /// (`HFS_BULK_SUBMIT_MAX_MANIFEST_SECS`). `None`, the default, is no
    /// ceiling. Past it the file being read is stopped and the remaining
    /// files are not fetched.
    max_manifest_time: Option<Duration>,
    /// Longest NDJSON line buffered before parsing
    /// (`HFS_BULK_SUBMIT_MAX_LINE_BYTES`). `None` keeps the engine's default.
    max_line_bytes: Option<u64>,
    /// Batches of one output file written concurrently
    /// (`HFS_BULK_SUBMIT_BATCH_WRITERS`). `None` keeps the engine's default
    /// of one; the engine caps it (SQLite: always one).
    batch_writers: Option<u32>,
    /// Leave content-identical resources untouched instead of writing a new
    /// version (`HFS_BULK_SUBMIT_SKIP_UNCHANGED`, #1127).
    skip_unchanged: bool,
    /// Which per-entry receipts are stored (`HFS_BULK_SUBMIT_RECEIPT_MODE`).
    receipt_mode: crate::core::BulkSubmitReceiptMode,
    /// Whether per-entry rollback change records are recorded
    /// (`HFS_BULK_SUBMIT_RECORD_CHANGES`).
    record_changes: bool,
    /// Tripped on graceful shutdown; see [`Self::with_shutdown`].
    shutdown: tokio_util::sync::CancellationToken,
}

/// Services captured by the opt-in executor for independent file tasks.
///
/// The adapter itself is sized even when one of the services behind its
/// `Arc`s is a trait object.
struct OwnedFileServices<Js: ?Sized, Fetcher: ?Sized, Os: ?Sized> {
    jobs: Arc<Js>,
    fetcher: Arc<Fetcher>,
    output: Arc<Os>,
}

trait OwnedFileExecutor: Send + Sync {
    fn process(
        &self,
        context: OwnedFileContext,
    ) -> Pin<Box<dyn Future<Output = StorageResult<()>> + Send + 'static>>;
}

impl<Js, Fetcher, Os> OwnedFileExecutor for OwnedFileServices<Js, Fetcher, Os>
where
    Js: BulkSubmitJobStore + ?Sized + 'static,
    Fetcher: SubmitInputFetcher + ?Sized + 'static,
    Os: ExportOutputStore + ?Sized + 'static,
{
    fn process(
        &self,
        context: OwnedFileContext,
    ) -> Pin<Box<dyn Future<Output = StorageResult<()>> + Send + 'static>> {
        let jobs = Arc::clone(&self.jobs);
        let fetcher = Arc::clone(&self.fetcher);
        let output = Arc::clone(&self.output);
        Box::pin(async move {
            process_output_file(
                jobs.as_ref(),
                fetcher.as_ref(),
                output.as_ref(),
                context.as_borrowed(),
            )
            .await
        })
    }
}

/// Immutable run inputs and mutable state shared by every output file.
///
/// Independent tasks clone this one allocation when a file is admitted. The
/// manifest's file list remains parent-owned, so queued files do not acquire a
/// per-file context before the scheduler has capacity for them.
struct OwnedFileRunContext {
    lease: ManifestLease,
    manifest_url: String,
    request_headers: Vec<(String, String)>,
    oauth_metadata_urls: Vec<String>,
    /// See [`ManifestWorkerView::owner_subject`].
    owner_subject: Option<String>,
    encryption_key: Option<Value>,
    requires_access_token: bool,
    options: BulkProcessingOptions,
    /// FHIR version the submission ingests against: an output file's declared
    /// `type` must be one of its resource types.
    fhir_version: FhirVersion,
    file_count: u64,
    completed_files: std::collections::HashSet<String>,
    resume_lines: std::collections::HashMap<String, u64>,
    presized: bool,
    failed: AtomicU64,
    file_level_failed: AtomicU64,
    opened: AtomicU64,
    totals_known: AtomicBool,
    progress: ByteProgress,
    error_records: tokio::sync::Mutex<Vec<SubmitFileRecord>>,
    file_failures: std::sync::Mutex<Vec<(String, String)>>,
    fetch_budget: FailedFetchBudget,
    deadline: RunDeadline,
    lease_control: LeaseControl,
}

/// The wall-clock time one run of a manifest has spent on input files that
/// could not be fetched, against the budget for it
/// (`HFS_BULK_SUBMIT_FAILED_FETCH_BUDGET`).
///
/// A file that could not be opened is charged the time the open took; a file
/// whose stream failed after it opened is charged the whole time from the
/// start of its fetch to the failure (#3572). A file read to its end is never
/// charged, so a manifest whose files arrive is never stopped by it however
/// long they take. Fetches that overlap each charge their own time, so the
/// run ends no later than a sequential one would. The part of an open that
/// the fetcher reports as queued behind other submissions
/// ([`SubmitInputFetcher::open_file_stream_timed`]) is not charged (#3796).
struct FailedFetchBudget {
    budget: Duration,
    spent_millis: AtomicU64,
    skipped: AtomicU64,
}

impl FailedFetchBudget {
    fn new(budget: Duration) -> Self {
        Self {
            budget,
            spent_millis: AtomicU64::new(0),
            skipped: AtomicU64::new(0),
        }
    }

    /// Charges the time one failed fetch took.
    fn charge(&self, elapsed: Duration) {
        let millis = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        // `fetch_update` is deprecated from Rust 1.98 in favour of
        // `try_update`, which is unstable on the 1.90 MSRV.
        #[allow(deprecated)]
        let _ = self
            .spent_millis
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |spent| {
                Some(spent.saturating_add(millis))
            });
    }

    /// Why the next file is not fetched, once the budget is spent. Each
    /// refusal is counted for [`Self::skipped_note`].
    fn refusal(&self) -> Option<String> {
        let spent = Duration::from_millis(self.spent_millis.load(Ordering::Relaxed));
        if spent < self.budget {
            return None;
        }
        self.skipped.fetch_add(1, Ordering::Relaxed);
        Some(format!(
            "not fetched: input files of this manifest that could not be fetched took {} s, \
             which uses the {} s budget (HFS_BULK_SUBMIT_FAILED_FETCH_BUDGET)",
            spent.as_secs(),
            self.budget.as_secs()
        ))
    }

    /// The sentence the manifest's terminal message carries when files were
    /// left unfetched.
    fn skipped_note(&self) -> Option<String> {
        match self.skipped.load(Ordering::Relaxed) {
            0 => None,
            skipped => Some(format!(
                "{skipped} file(s) were not fetched: failed fetches used the {} s budget \
                 (HFS_BULK_SUBMIT_FAILED_FETCH_BUDGET)",
                self.budget.as_secs()
            )),
        }
    }
}

/// The error of a run that reached its wall-clock ceiling. It is shown to the
/// submitter.
fn run_ceiling_message(ceiling: Duration) -> String {
    format!(
        "the run of this manifest reached its {} s ceiling (HFS_BULK_SUBMIT_MAX_MANIFEST_SECS)",
        ceiling.as_secs()
    )
}

/// The wall-clock ceiling on one run of a manifest
/// (`HFS_BULK_SUBMIT_MAX_MANIFEST_SECS`), counted from the start of the run
/// (#3529).
///
/// The minimum stream rate bounds how slowly an origin may send, not for how
/// long: a body that never ends, or a manifest of many slow files, holds the
/// worker for as long as the origin likes. Past the ceiling the request in
/// flight is stopped ([`Self::reached`], [`Self::bound`]) and the files not
/// yet started are not fetched ([`Self::refusal`]). Without a ceiling nothing
/// here ever stops a run.
struct RunDeadline {
    limit: Option<(tokio::time::Instant, Duration)>,
    skipped: AtomicU64,
}

impl RunDeadline {
    /// A ceiling of `ceiling` on a run that starts now. A ceiling too long
    /// to represent is no ceiling.
    fn starting_now(ceiling: Option<Duration>) -> Self {
        Self {
            limit: ceiling.and_then(|ceiling| {
                tokio::time::Instant::now()
                    .checked_add(ceiling)
                    .map(|at| (at, ceiling))
            }),
            skipped: AtomicU64::new(0),
        }
    }

    /// Resolves, with the error to report, once the ceiling has passed.
    /// Never resolves without a ceiling.
    async fn reached(&self) -> String {
        match self.limit {
            Some((at, ceiling)) => {
                tokio::time::sleep_until(at).await;
                run_ceiling_message(ceiling)
            }
            None => std::future::pending().await,
        }
    }

    /// Why the next file is not fetched, once the ceiling has passed. Each
    /// refusal is counted for [`Self::skipped_note`].
    fn refusal(&self) -> Option<String> {
        let (at, ceiling) = self.limit?;
        if tokio::time::Instant::now() < at {
            return None;
        }
        self.skipped.fetch_add(1, Ordering::Relaxed);
        Some(format!("not fetched: {}", run_ceiling_message(ceiling)))
    }

    /// The sentence the manifest's terminal message carries when files were
    /// left unfetched.
    fn skipped_note(&self) -> Option<String> {
        let (_, ceiling) = self.limit?;
        match self.skipped.load(Ordering::Relaxed) {
            0 => None,
            skipped => Some(format!(
                "{skipped} file(s) were not fetched: {}",
                run_ceiling_message(ceiling)
            )),
        }
    }

    /// Makes `reader` fail with a read error once the ceiling has passed,
    /// whether the stream is stalled or still producing bytes.
    fn bound(
        &self,
        reader: Box<dyn tokio::io::AsyncBufRead + Send + Unpin>,
    ) -> Box<dyn tokio::io::AsyncBufRead + Send + Unpin> {
        match self.limit {
            Some((at, ceiling)) => Box::new(DeadlineReader {
                inner: reader,
                at,
                ceiling,
                timer: Box::pin(tokio::time::sleep_until(at)),
            }),
            None => reader,
        }
    }
}

/// An [`AsyncBufRead`](tokio::io::AsyncBufRead) that ends in a read error
/// once a [`RunDeadline`] has passed.
///
/// The ingest sees the same thing as when an origin drops the connection:
/// the batches already read are written, and the file fails as one that
/// could not be read to its end. No write is cancelled.
struct DeadlineReader {
    inner: Box<dyn tokio::io::AsyncBufRead + Send + Unpin>,
    at: tokio::time::Instant,
    ceiling: Duration,
    /// Wakes a read that is waiting on the origin when the ceiling passes.
    timer: Pin<Box<tokio::time::Sleep>>,
}

impl DeadlineReader {
    fn passed(&self) -> bool {
        tokio::time::Instant::now() >= self.at
    }

    fn error(&self) -> std::io::Error {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            run_ceiling_message(self.ceiling),
        )
    }
}

impl tokio::io::AsyncRead for DeadlineReader {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if this.passed() {
            return std::task::Poll::Ready(Err(this.error()));
        }
        match std::pin::Pin::new(&mut this.inner).poll_read(cx, buf) {
            std::task::Poll::Pending => {
                if this.timer.as_mut().poll(cx).is_ready() {
                    std::task::Poll::Ready(Err(this.error()))
                } else {
                    std::task::Poll::Pending
                }
            }
            ready => ready,
        }
    }
}

impl tokio::io::AsyncBufRead for DeadlineReader {
    fn poll_fill_buf(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<&[u8]>> {
        let this = self.get_mut();
        if this.passed() {
            return std::task::Poll::Ready(Err(this.error()));
        }
        match std::pin::Pin::new(&mut this.inner).poll_fill_buf(cx) {
            std::task::Poll::Pending => {
                if this.timer.as_mut().poll(cx).is_ready() {
                    std::task::Poll::Ready(Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        run_ceiling_message(this.ceiling),
                    )))
                } else {
                    std::task::Poll::Pending
                }
            }
            ready => ready,
        }
    }

    fn consume(self: std::pin::Pin<&mut Self>, amt: usize) {
        std::pin::Pin::new(&mut self.get_mut().inner).consume(amt);
    }
}

/// The small, per-file value moved into an independent task.
struct OwnedFileContext {
    run: Arc<OwnedFileRunContext>,
    file: RemoteFile,
    input_index: usize,
    error_part_index: u32,
}

/// Borrowed view used by the common file processor.
struct BorrowedFileContext<'a> {
    run: &'a OwnedFileRunContext,
    file: &'a RemoteFile,
    error_part_index: u32,
}

impl OwnedFileContext {
    fn new(run: Arc<OwnedFileRunContext>, file: RemoteFile, input_index: usize) -> Self {
        let error_part_index = u32::try_from(input_index)
            .expect("artifact count validation bounds output indexes")
            .checked_add(MANIFEST_FETCH_ERROR_PART_INDEX + 1)
            .expect("artifact count validation bounds output part indexes");
        Self {
            run,
            file,
            input_index,
            error_part_index,
        }
    }

    fn as_borrowed(&self) -> BorrowedFileContext<'_> {
        debug_assert_eq!(
            self.error_part_index,
            u32::try_from(self.input_index).unwrap() + MANIFEST_FETCH_ERROR_PART_INDEX + 1
        );
        BorrowedFileContext {
            run: &self.run,
            file: &self.file,
            error_part_index: self.error_part_index,
        }
    }
}

/// A pass-through [`AsyncBufRead`] that adds every consumed byte to a shared
/// counter — the live half of the status endpoint's percentage.
struct CountingReader {
    inner: Box<dyn tokio::io::AsyncBufRead + Send + Unpin>,
    consumed: Arc<std::sync::atomic::AtomicU64>,
}

impl tokio::io::AsyncRead for CountingReader {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let poll = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        if let std::task::Poll::Ready(Ok(())) = &poll {
            let read = buf.filled().len() - before;
            self.consumed.fetch_add(read as u64, Ordering::Relaxed);
        }
        poll
    }
}

impl tokio::io::AsyncBufRead for CountingReader {
    fn poll_fill_buf(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<&[u8]>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_fill_buf(cx)
    }

    fn consume(mut self: std::pin::Pin<&mut Self>, amt: usize) {
        self.consumed.fetch_add(amt as u64, Ordering::Relaxed);
        std::pin::Pin::new(&mut self.inner).consume(amt);
    }
}

/// Renews a [`ManifestLease`] from a dedicated task for as long as it is alive.
///
/// The renewal must not share a future with the ingestion: a fast local stream
/// keeps the ingest future Ready-heavy enough that a sibling `select!` timer arm
/// is polled too rarely to ever fire, the lease silently expires mid-file, and
/// the manifest is reclaimed and restarted from its first file — an unbounded
/// loop, invisible in the counts because re-ingested entries upsert
/// idempotently. A separately spawned task renews on schedule no matter how the
/// ingest future behaves.
///
/// The keeper's task also flushes the shared byte progress every few seconds,
/// best-effort. On backends whose batch bookkeeping persists the counters
/// itself (SQLite) this is only a fallback — a standalone write can starve
/// for tens of seconds behind back-to-back batch transactions there, and the
/// value it finally lands is as old as the wait. All byte writes are
/// monotonic (`MAX`), so a stale flush can never walk progress backwards.
/// The heartbeat alone decides lease health.
///
/// A lease that cannot be renewed before it expires is fatal to the run that
/// holds it (#969). A heartbeat starved behind the ingest loop's writes used to
/// be retried indefinitely, so the manifest stayed claimable — eligible for
/// `claim_next_manifest` by a second worker — while this one kept committing
/// batches: silent duplicate ingestion on a cluster. Each renewal is now bounded
/// by what is left of the lease, and once `lease_expiry` passes unrenewed the
/// keeper declares the lease lost, which aborts the run mid-file.
///
/// On the same schedule the keeper re-reads the submission's status and trips
/// the ingest's [`CancelToken`] once it stops being ingestable (#968). The
/// keeper is the only part of a running job that touches the database on a
/// fixed schedule no matter what the ingest is doing, which makes it the one
/// place an abort can be noticed promptly; nothing else in the loop would look
/// until the current file ended.
///
/// Dropping the keeper stops the renewal task.
struct LeaseKeeper {
    control: LeaseControl,
    handle: tokio::task::JoinHandle<()>,
}

/// Cloneable control shared with independent file tasks. The keeper alone
/// owns the heartbeat task; children can only observe cancellation and lease
/// loss, or publish a conclusive fenced-write loss.
#[derive(Clone)]
struct LeaseControl {
    /// Held rather than only subscribed to, so `run_job` can declare the lease
    /// lost too when a fenced write answers `LeaseLost`.
    lost: tokio::sync::watch::Sender<bool>,
    cancel: CancelToken,
    /// Newest expiry the worker renewed to outside the keeper's task, in Unix
    /// milliseconds (see [`LeaseKeeper::note_renewed`]).
    renewed_until: Arc<AtomicI64>,
}

/// The slice of a job store the [`LeaseKeeper`] uses.
///
/// Narrow on purpose: a keeper that must be handed a whole [`BulkSubmitJobStore`]
/// can only be exercised against a real backend, and the failure this guards —
/// a heartbeat that never lands — is exactly the one a real backend will not
/// reproduce on demand.
#[async_trait]
trait LeaseRenewal: Send + Sync {
    /// Renews the lease, returning its new expiry.
    async fn heartbeat(&self, lease: &ManifestLease) -> Result<DateTime<Utc>, LeaseError>;

    /// Persists byte progress, best-effort — failures are not lease-relevant.
    async fn flush_bytes(&self, lease: &ManifestLease, consumed: u64, total: u64);

    /// Re-reads the status of the submission the lease belongs to (#968).
    ///
    /// Here rather than on the ingest path because the keeper is the only part
    /// of a running job that reaches storage on a fixed schedule, so it is the
    /// only place an abort can be noticed promptly. The three outcomes are kept
    /// apart deliberately — found, missing, and unreadable mean different
    /// things to [`watch_submission`], and only the first can stop a job.
    async fn submission_status(
        &self,
        lease: &ManifestLease,
    ) -> StorageResult<Option<SubmissionStatus>>;
}

/// Adapts a job store to the keeper's narrow surface.
struct JobStoreRenewal<Js: ?Sized>(Arc<Js>);

#[async_trait]
impl<Js> LeaseRenewal for JobStoreRenewal<Js>
where
    Js: BulkSubmitJobStore + ?Sized + 'static,
{
    async fn heartbeat(&self, lease: &ManifestLease) -> Result<DateTime<Utc>, LeaseError> {
        self.0.heartbeat(lease).await
    }

    async fn flush_bytes(&self, lease: &ManifestLease, consumed: u64, total: u64) {
        let _ = self.0.update_manifest_bytes(lease, consumed, total).await;
    }

    async fn submission_status(
        &self,
        lease: &ManifestLease,
    ) -> StorageResult<Option<SubmissionStatus>> {
        self.0
            .get_submission_status(&lease.tenant, &lease.submission_id)
            .await
    }
}

impl LeaseKeeper {
    fn spawn<R>(
        jobs: Arc<R>,
        lease: ManifestLease,
        progress: ByteProgress,
        cancel: CancelToken,
    ) -> Self
    where
        R: LeaseRenewal + ?Sized + 'static,
    {
        const FLUSH_EVERY: Duration = Duration::from_secs(3);
        /// Pause between renewal attempts after a storage error. Short, because
        /// the whole retry window is capped by the lease's remaining life.
        const RETRY_AFTER: Duration = Duration::from_millis(500);
        let (lost, _) = tokio::sync::watch::channel(false);
        let flag = lost.clone();
        let watched = cancel.clone();
        let renewed_until = Arc::new(AtomicI64::new(lease.lease_expiry.timestamp_millis()));
        let renewed_elsewhere = Arc::clone(&renewed_until);
        let handle = tokio::spawn(async move {
            let mut expiry = lease.lease_expiry;
            let mut last_flushed: u64 = 0;
            loop {
                expiry = latest_expiry(expiry, &renewed_elsewhere);
                let remaining = (expiry - Utc::now())
                    .to_std()
                    .unwrap_or(Duration::from_secs(1));
                let wait = (remaining / 3).clamp(Duration::from_secs(1), Duration::from_secs(60));
                let heartbeat_at = tokio::time::Instant::now() + wait;
                loop {
                    let now = tokio::time::Instant::now();
                    if now >= heartbeat_at {
                        break;
                    }
                    tokio::time::sleep(FLUSH_EVERY.min(heartbeat_at - now)).await;
                    let total = progress.total.load(Ordering::Relaxed);
                    let consumed = progress.consumed.load(Ordering::Relaxed);
                    if total > 0 && consumed != last_flushed {
                        last_flushed = consumed;
                        jobs.flush_bytes(&lease, consumed, total).await;
                    }
                    // Watch for an abort on the flush cadence rather than the
                    // (up to a minute) heartbeat cadence: a lease renewal is
                    // cheap to defer, a user waiting for Abort to do something
                    // is not. One indexed row read every few seconds per
                    // running manifest.
                    if !watched.is_cancelled() {
                        watch_submission(jobs.as_ref(), &lease, &watched).await;
                    }
                }
                // Renew, retrying only for as long as the lease still covers
                // the writes the ingest loop is making in parallel. A renewal
                // that has not landed by `expiry` is indistinguishable from a
                // lost one: the manifest is claimable either way.
                let mut renewed = None;
                #[cfg(perf_phases)]
                let mut first_heartbeat_attempt = true;
                loop {
                    expiry = latest_expiry(expiry, &renewed_elsewhere);
                    let left = (expiry - Utc::now())
                        .to_std()
                        .unwrap_or(Duration::from_secs(0));
                    if left.is_zero() {
                        break;
                    }
                    #[cfg(perf_phases)]
                    if first_heartbeat_attempt {
                        crate::perf::record_duration(
                            crate::perf::Phase::SubmitHeartbeatScheduleDelay,
                            heartbeat_at.elapsed(),
                        );
                        first_heartbeat_attempt = false;
                    }
                    let heartbeat = async {
                        let _rpc = crate::perf::span(crate::perf::Phase::SubmitHeartbeatRpc);
                        jobs.heartbeat(&lease).await
                    };
                    match tokio::time::timeout(left, heartbeat).await {
                        Ok(Ok(new_expiry)) => {
                            tracing::debug!(
                                submission = %lease.submission_id,
                                manifest = %lease.manifest_id,
                                worker = %lease.worker_id,
                                fencing_token = lease.fencing_token,
                                held_until = %new_expiry,
                                now = %Utc::now(),
                                "bulk-submit lease renewed"
                            );
                            renewed = Some(new_expiry);
                            break;
                        }
                        // Already reclaimed by another worker. The run aborts,
                        // but never silently: a lost lease means the manifest is
                        // re-walked from its first file (#1127).
                        Ok(Err(LeaseError::LeaseLost { .. })) => {
                            if watched.is_cancelled() {
                                // An abort moved the manifest out of
                                // `processing`; that is not a reclaim.
                                tracing::info!(
                                    submission = %lease.submission_id,
                                    manifest = %lease.manifest_id,
                                    "bulk-submit lease released by abort"
                                );
                            } else {
                                tracing::warn!(
                                    submission = %lease.submission_id,
                                    manifest = %lease.manifest_id,
                                    worker = %lease.worker_id,
                                    fencing_token = lease.fencing_token,
                                    held_until = %expiry,
                                    now = %Utc::now(),
                                    "bulk-submit lease lost: another worker reclaimed the \
                                     manifest; abandoning this run"
                                );
                            }
                            flag.send_replace(true);
                            return;
                        }
                        Ok(Err(LeaseError::Storage(e))) => {
                            tracing::debug!(
                                submission = %lease.submission_id,
                                manifest = %lease.manifest_id,
                                error = %e,
                                "bulk-submit lease heartbeat failed; retrying"
                            );
                            tokio::time::sleep(RETRY_AFTER.min(left)).await;
                        }
                        // Starved behind the ingest loop's writer for the rest
                        // of the lease.
                        Err(_elapsed) => {
                            tracing::warn!(
                                submission = %lease.submission_id,
                                manifest = %lease.manifest_id,
                                worker = %lease.worker_id,
                                waited_ms = u64::try_from(left.as_millis()).unwrap_or(u64::MAX),
                                "bulk-submit lease heartbeat timed out: no answer before the \
                                 lease expired"
                            );
                            break;
                        }
                    }
                }
                // The worker may have renewed the lease itself meanwhile (before
                // a WAL checkpoint, #1127); a renewal that landed there counts.
                let renewed = renewed.or_else(|| {
                    let latest = latest_expiry(expiry, &renewed_elsewhere);
                    (latest > Utc::now()).then_some(latest)
                });
                let Some(new_expiry) = renewed else {
                    tracing::warn!(
                        submission = %lease.submission_id,
                        manifest = %lease.manifest_id,
                        worker = %lease.worker_id,
                        "bulk-submit lease could not be renewed before it expired; \
                         abandoning the manifest so it can be reclaimed"
                    );
                    flag.send_replace(true);
                    return;
                };
                expiry = new_expiry;
            }
        });
        Self {
            control: LeaseControl {
                lost,
                cancel,
                renewed_until,
            },
            handle,
        }
    }

    /// Records a renewal the worker made outside the keeper's own task, so
    /// the keeper measures its deadline from the newest expiry and does not
    /// declare a freshly renewed lease lost (#1127).
    #[cfg(test)]
    fn note_renewed(&self, expiry: DateTime<Utc>) {
        self.control.note_renewed(expiry);
    }

    /// Whether the job in flight should wind down: either the lease is gone or
    /// the submission stopped being ingestable (#968). Both exit the same way —
    /// leave the manifest alone and let whoever owns its outcome record it.
    fn should_stop(&self) -> bool {
        self.control.should_stop()
    }

    /// Whether the stop is an abort rather than a lost lease. The two exit
    /// identically but read very differently in an operator's log.
    fn cancelled(&self) -> bool {
        self.control.cancelled()
    }

    /// Resolves once the lease is lost, and never otherwise. Raced against the
    /// ingest so a loss aborts mid-file rather than only between files.
    ///
    /// Lease loss only: an abort needs no race here, because its token is
    /// checked between batches *inside* the ingest, so the files wind
    /// themselves down and the fan-out ends normally (#968). Resolving this on
    /// a cancel too would report an aborted run as one whose lease was lost.
    async fn lost(&self) {
        self.control.lost().await;
    }

    fn control(&self) -> LeaseControl {
        self.control.clone()
    }
}

impl LeaseControl {
    fn note_renewed(&self, expiry: DateTime<Utc>) {
        self.renewed_until
            .fetch_max(expiry.timestamp_millis(), Ordering::Relaxed);
    }

    fn should_stop(&self) -> bool {
        *self.lost.borrow() || self.cancel.is_cancelled()
    }

    fn cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    fn lease_lost(&self) -> bool {
        *self.lost.borrow()
    }

    fn declare_lost(&self) {
        self.lost.send_replace(true);
    }

    async fn lost(&self) {
        let mut rx = self.lost.subscribe();
        while !*rx.borrow_and_update() {
            if rx.changed().await.is_err() {
                // Only reachable if the sender is dropped, which cannot happen
                // while `self` is alive.
                return;
            }
        }
    }
}

impl Drop for LeaseKeeper {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// Trips `cancel` when the submission behind `lease` has stopped being
/// ingestable, so an abort reaches the manifest already in flight and not only
/// future claims (#968).
///
/// The admitted set mirrors `claim_next_manifest`'s: `complete` means the
/// submitter will send no further manifests, not that the registered ones
/// should be dropped, so only `aborted` stops the ingest. A submission that
/// reads back as missing is left alone — the lease machinery already covers
/// deletion, and a transient read is not worth throwing away a running job
/// over. Storage errors likewise never cancel: an unreachable database must
/// not look like an abort.
async fn watch_submission<R>(jobs: &R, lease: &ManifestLease, cancel: &CancelToken)
where
    R: LeaseRenewal + ?Sized,
{
    match jobs.submission_status(lease).await {
        Ok(Some(status))
            if !matches!(
                status,
                SubmissionStatus::InProgress | SubmissionStatus::Complete
            ) =>
        {
            tracing::info!(
                submission = %lease.submission_id,
                manifest = %lease.manifest_id,
                %status,
                "bulk-submit submission is no longer ingestable; stopping the manifest in flight"
            );
            cancel.cancel();
        }
        Ok(_) => {}
        Err(e) => {
            tracing::debug!(
                submission = %lease.submission_id,
                manifest = %lease.manifest_id,
                error = %e,
                "bulk-submit submission status check failed; retrying"
            );
        }
    }
}

/// Trips a run's [`CancelToken`] when the server starts shutting down, so the
/// ingest stops at its next batch boundary (#1531). Dropping the bridge stops
/// the task.
struct ShutdownBridge(tokio::task::JoinHandle<()>);

impl ShutdownBridge {
    fn spawn(shutdown: tokio_util::sync::CancellationToken, cancel: CancelToken) -> Self {
        Self(tokio::spawn(async move {
            shutdown.cancelled().await;
            cancel.cancel();
        }))
    }
}

impl Drop for ShutdownBridge {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Logs a claimed manifest winding down before its natural end.
///
/// A cancelled manifest is deliberately left untouched: `abort_submission`
/// already moved it out of `processing`, and marking it here would either
/// fight that write or fabricate a terminal state for work that simply
/// stopped. Its partial counts stay recorded.
fn log_wind_down(lease: &ManifestLease, cancelled: bool) {
    if cancelled {
        tracing::info!(
            submission = %lease.submission_id,
            manifest = %lease.manifest_id,
            "bulk-submit manifest stopped by abort; partial counts kept, no result artifacts written"
        );
    } else {
        warn_lease_lost(lease, "winding down between steps");
    }
}

/// Default for [`DefaultSubmitWorker::with_manifest_fetch_timeout`].
pub const DEFAULT_MANIFEST_FETCH_TIMEOUT: Duration = Duration::from_secs(600);

/// Default for [`DefaultSubmitWorker::with_failed_fetch_budget`].
pub const DEFAULT_FAILED_FETCH_BUDGET: Duration = Duration::from_secs(1800);

/// Default for [`DefaultSubmitWorker::with_max_manifest_files`].
pub const DEFAULT_MAX_MANIFEST_FILES: u64 = 10_000;

/// The error of a manifest that lists more files than the cap allows. It is
/// shown to the submitter.
fn manifest_file_cap_message(listed: u64, max: u64) -> String {
    format!(
        "manifest lists {listed} files (output + deleted), more than the {max} allowed \
         (HFS_BULK_SUBMIT_MAX_MANIFEST_FILES)"
    )
}

/// Default for [`DefaultSubmitWorker::with_sizing_timeout`].
pub const DEFAULT_SIZING_TIMEOUT: Duration = Duration::from_secs(60);

/// Default for [`DefaultSubmitWorker::with_max_attempts`].
pub const DEFAULT_MAX_MANIFEST_ATTEMPTS: u32 = 3;

/// The terminal message of a manifest claimed past the attempt cap. It is
/// shown to the submitter, so it names no worker, host or backend.
pub fn abandoned_manifest_message(attempts: u32) -> String {
    let unit = if attempts == 1 { "attempt" } else { "attempts" };
    format!("manifest abandoned after {attempts} {unit}: each run of it ended without finishing")
}

/// Logs a run abandoned because its lease is gone. A lost lease is never
/// silent: whoever reclaims the manifest walks it again from its first file,
/// which on a large corpus costs hours (#1127).
/// The terminal message of a manifest whose run panicked; the payload is in
/// the server log.
const MANIFEST_PANIC_TEXT: &str =
    "internal error while processing the manifest; the server log has the detail";

fn warn_lease_lost(lease: &ManifestLease, step: &str) {
    tracing::warn!(
        submission = %lease.submission_id,
        manifest = %lease.manifest_id,
        worker = %lease.worker_id,
        fencing_token = lease.fencing_token,
        step,
        "bulk-submit run abandoned: its lease is no longer held"
    );
}

/// The later of the keeper's own expiry and any renewal recorded through
/// [`LeaseKeeper::note_renewed`].
fn latest_expiry(expiry: DateTime<Utc>, renewed_until: &AtomicI64) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(renewed_until.load(Ordering::Relaxed))
        .map_or(expiry, |renewed| renewed.max(expiry))
}

impl<Js, Fetcher, Os> DefaultSubmitWorker<Js, Fetcher, Os>
where
    Js: BulkSubmitJobStore + ?Sized + 'static,
    Fetcher: SubmitInputFetcher + ?Sized,
    Os: ExportOutputStore + ?Sized,
{
    /// Creates a new worker bound to the given job store, fetcher, and output store.
    pub fn new(jobs: Arc<Js>, fetcher: Arc<Fetcher>, output: Arc<Os>, worker_id: WorkerId) -> Self {
        Self {
            jobs,
            fetcher,
            output,
            worker_id,
            defer_indexing: false,
            reindex_hook: None,
            reindex_scoping: DeferredReindexScoping::default(),
            write_observer: None,
            file_concurrency: 1,
            owned_file_executor: None,
            batch_size: None,
            manifest_fetch_timeout: DEFAULT_MANIFEST_FETCH_TIMEOUT,
            sizing_timeout: DEFAULT_SIZING_TIMEOUT,
            max_attempts: DEFAULT_MAX_MANIFEST_ATTEMPTS,
            failed_fetch_budget: DEFAULT_FAILED_FETCH_BUDGET,
            max_manifest_files: DEFAULT_MAX_MANIFEST_FILES,
            max_manifest_time: None,
            max_line_bytes: None,
            batch_writers: None,
            skip_unchanged: false,
            receipt_mode: crate::core::BulkSubmitReceiptMode::default(),
            record_changes: true,
            shutdown: tokio_util::sync::CancellationToken::new(),
        }
    }

    /// Stops a running manifest when `shutdown` is cancelled, and hands its
    /// lease back rather than letting it lapse (#1531).
    ///
    /// Shutdown uses the same cooperative stop as an abort (#968): the
    /// ingest stops after its current batch commits, in-flight files finish
    /// that batch, and no receipts or terminal state are written. Then
    /// [`SubmitClaimStrategy::release`] returns the manifest to `pending`, so
    /// another instance can claim it right away instead of waiting out the
    /// lease. A manifest already publishing its result finishes instead.
    pub fn with_shutdown(mut self, shutdown: tokio_util::sync::CancellationToken) -> Self {
        self.shutdown = shutdown;
        self
    }

    /// Sets how many entries each ingest transaction commits
    /// (`HFS_BULK_SUBMIT_BATCH_SIZE`). Values below 1 are treated as 1.
    ///
    /// Before #1127 the server parsed the knob and never passed it on, so every
    /// run used the engine default. Honouring it does not change that default.
    pub fn with_batch_size(mut self, batch_size: u32) -> Self {
        self.batch_size = Some(batch_size.max(1));
        self
    }

    /// Sets the wall-clock budget for fetching the remote manifest
    /// (`HFS_BULK_SUBMIT_MANIFEST_FETCH_TIMEOUT`). Past it the manifest fails
    /// with a fetch error and the worker moves on.
    pub fn with_manifest_fetch_timeout(mut self, timeout: Duration) -> Self {
        self.manifest_fetch_timeout = timeout.max(Duration::from_secs(1));
        self
    }

    /// Sets how long one run of a manifest may spend on input files that
    /// could not be fetched (`HFS_BULK_SUBMIT_FAILED_FETCH_BUDGET`).
    ///
    /// The time each failed fetch took is added up across the manifest's
    /// `output` and `deleted` files: the open of a file that could not be
    /// opened, and the whole time from the start of the fetch to the failure
    /// of a file whose stream failed after it opened. Once the sum reaches
    /// the budget the files not yet started are not fetched: each is recorded
    /// as a failed file whose error names the setting. The manifest was
    /// already going to end `failed`. Files read to their end are never
    /// charged, whatever their size, and neither is the time an open spent
    /// queued for the encrypted-file memory budget (#3796).
    pub fn with_failed_fetch_budget(mut self, budget: Duration) -> Self {
        self.failed_fetch_budget = budget;
        self
    }

    /// Sets the most files one manifest may list, `output` and `deleted`
    /// together (`HFS_BULK_SUBMIT_MAX_MANIFEST_FILES`). Values below 1 are
    /// treated as 1.
    ///
    /// A manifest listing more fails with one error artifact naming the
    /// setting, before any of its files is sized or fetched (#3570). Each
    /// file that fails or is skipped writes its own error artifact and
    /// progress update, so this is also the most of those one manifest can
    /// cause.
    pub fn with_max_manifest_files(mut self, max_manifest_files: u64) -> Self {
        self.max_manifest_files = max_manifest_files.max(1);
        self
    }

    /// Sets the wall-clock ceiling on one run of a manifest, counted from the
    /// start of the run (`HFS_BULK_SUBMIT_MAX_MANIFEST_SECS`). `None`, the
    /// default, sets no ceiling.
    ///
    /// The minimum stream rate bounds how slowly an origin may send, not for
    /// how long, so an origin sending just above it holds the worker for as
    /// long as it likes (#3529). Past the ceiling the request in flight is
    /// stopped: a file being read fails as one that could not be read to its
    /// end, after the batches already read from it are written. The files
    /// not yet started are not fetched: each is recorded as a failed file
    /// whose error names the setting. The manifest ends `failed` and is not
    /// run again. What it stored stays stored, and its search sync, receipts
    /// and error artifacts are still written, which the ceiling does not
    /// bound.
    pub fn with_max_manifest_time(mut self, ceiling: Option<Duration>) -> Self {
        self.max_manifest_time = ceiling;
        self
    }

    /// Sets the wall-clock budget for sizing a manifest's output files
    /// (`HFS_BULK_SUBMIT_SIZING_TIMEOUT`). Past it the worker stops probing
    /// sizes, treats the byte total as unknown, and goes on to the ingest,
    /// which learns each file's size as it opens it. The manifest does not
    /// fail.
    pub fn with_sizing_timeout(mut self, timeout: Duration) -> Self {
        self.sizing_timeout = timeout;
        self
    }

    /// Sets how many claims one manifest may use in a row without making
    /// progress (`HFS_BULK_SUBMIT_MAX_ATTEMPTS`). Values below 1 are treated
    /// as 1.
    ///
    /// A run that crashes the worker, hangs, or otherwise loses its lease
    /// leaves the manifest to be claimed again. The claim past this cap fails
    /// the manifest with an error artifact, before anything is fetched,
    /// instead of running it again. A graceful-shutdown release does not
    /// count (see [`SubmitClaimStrategy::release`]), and neither does a run
    /// that made progress (see
    /// [`SubmitWorkerStorage::record_output_file_done`]).
    pub fn with_max_attempts(mut self, max_attempts: u32) -> Self {
        self.max_attempts = max_attempts.max(1);
        self
    }

    /// Sets the longest NDJSON line the ingest buffers before parsing it
    /// (`HFS_BULK_SUBMIT_MAX_LINE_BYTES`). Values below 1 are treated as 1.
    pub fn with_max_line_bytes(mut self, max_line_bytes: u64) -> Self {
        self.max_line_bytes = Some(max_line_bytes.max(1));
        self
    }

    /// The line ceiling in force for this worker.
    fn max_line_bytes(&self) -> usize {
        usize::try_from(
            self.max_line_bytes
                .unwrap_or(crate::core::bulk_submit::DEFAULT_MAX_LINE_BYTES),
        )
        .unwrap_or(usize::MAX)
        .max(1)
    }

    /// Sets how many batches of one output file the ingest writes
    /// concurrently (`HFS_BULK_SUBMIT_BATCH_WRITERS`); see
    /// [`BulkProcessingOptions::batch_writers`]. Values below 1 are treated
    /// as 1. The engine bounds it: SQLite always runs one.
    pub fn with_batch_writers(mut self, batch_writers: u32) -> Self {
        self.batch_writers = Some(batch_writers.max(1));
        self
    }

    /// Makes a replayed manifest skip resources whose content is identical to
    /// what is already stored, instead of writing them as new versions
    /// (`HFS_BULK_SUBMIT_SKIP_UNCHANGED`, #1127). Off by default.
    pub fn with_skip_unchanged(mut self, skip_unchanged: bool) -> Self {
        self.skip_unchanged = skip_unchanged;
        self
    }

    /// Sets which per-entry receipts are stored
    /// (`HFS_BULK_SUBMIT_RECEIPT_MODE`).
    pub fn with_receipt_mode(mut self, receipt_mode: crate::core::BulkSubmitReceiptMode) -> Self {
        self.receipt_mode = receipt_mode;
        self
    }

    /// Sets whether per-entry rollback change records are recorded
    /// (`HFS_BULK_SUBMIT_RECORD_CHANGES`).
    pub fn with_record_changes(mut self, record_changes: bool) -> Self {
        self.record_changes = record_changes;
        self
    }

    /// Sets how many of a manifest's `output` files ingest concurrently
    /// (see [`Self::file_concurrency`]). Values below 1 are treated as 1.
    pub fn with_file_concurrency(mut self, concurrency: usize) -> Self {
        self.file_concurrency = concurrency.max(1);
        self
    }

    /// Enables bulk fast-load: entries ingest without search-index/FTS
    /// writes, and the hook (when set) rebuilds them per finished manifest.
    pub fn with_deferred_indexing(
        mut self,
        defer: bool,
        hook: Option<Arc<dyn DeferredReindexHook>>,
    ) -> Self {
        self.defer_indexing = defer;
        self.reindex_hook = hook;
        self
    }

    /// Sets how the deferred rebuild after a manifest is scoped to what the
    /// manifest wrote (#945 L3; see [`DeferredReindexScoping`]).
    pub fn with_deferred_reindex_scoping(mut self, scoping: DeferredReindexScoping) -> Self {
        self.reindex_scoping = scoping;
        self
    }

    /// Sets the observer told what the worker writes (#1078).
    ///
    /// Every committed ingestion batch reports one [`WriteEvent::Counts`] per
    /// resource type with successful entries (`origin`
    /// [`WriteOrigin::BulkSubmit`], `created` / `updated` split by whether the
    /// committing write created the resource), as soon as the batch commits —
    /// so committed work is reported even when its file later fails or the
    /// lease is lost. A reclaimed manifest re-ingests ids that already exist,
    /// which report as updates, so a reclaim does not double count creates.
    /// Every successful removal from a `deleted` file reports `deleted: 1` for
    /// its type. `None` reports nothing.
    pub fn with_write_observer(mut self, observer: Option<Arc<dyn WriteObserver>>) -> Self {
        self.write_observer = observer;
        self
    }

    /// Drives a single claimed manifest to a terminal state.
    ///
    /// Returns `Ok(())` for both successful ingestion and *recorded* manifest-level
    /// failures (a bad remote manifest fails only that manifest, not the worker).
    /// Only `LeaseError::LeaseLost` aborts early; storage errors propagate.
    ///
    /// A panic in the run fails the manifest, fenced, with a fixed message and
    /// returns: an unwinding `run_job` used to end the worker loop's task for
    /// the life of the process, and the reclaimed manifest then panicked the
    /// next worker, until none was left.
    pub async fn run_job(&self, lease: ManifestLease) -> StorageResult<()> {
        use futures::FutureExt;

        // Set while the run owes the store an `end_bulk_ingest`. It lives out
        // here because a panic unwinds the run before it can close the window.
        let ingest_window_opened = AtomicBool::new(false);
        match std::panic::AssertUnwindSafe(
            self.run_job_unguarded(lease.clone(), &ingest_window_opened),
        )
        .catch_unwind()
        .await
        {
            Ok(result) => result,
            Err(payload) => {
                if ingest_window_opened.swap(false, Ordering::AcqRel)
                    && let Err(error) = self.jobs.end_bulk_ingest().await
                {
                    tracing::warn!(
                        submission = %lease.submission_id,
                        manifest = %lease.manifest_id,
                        %error,
                        "bulk-submit: failed to close index defer window after panic"
                    );
                }
                let _ = crate::core::bulk_export_worker::panicked_job_error(
                    "bulk-submit",
                    &format_args!("{}/{}", lease.submission_id, lease.manifest_id),
                    payload.as_ref(),
                );
                match self.jobs.fail_manifest(&lease, MANIFEST_PANIC_TEXT).await {
                    Ok(()) => Ok(()),
                    Err(LeaseError::LeaseLost { .. }) => {
                        warn_lease_lost(&lease, "failing a manifest whose run panicked");
                        Ok(())
                    }
                    Err(LeaseError::Storage(e)) => Err(e),
                }
            }
        }
    }

    /// The body of [`Self::run_job`], without its panic guard.
    /// `ingest_window_opened` is true while a [`SubmitWorkerStorage::begin_bulk_ingest`]
    /// window is open, for the guard to close if the run panics.
    async fn run_job_unguarded(
        &self,
        lease: ManifestLease,
        ingest_window_opened: &AtomicBool,
    ) -> StorageResult<()> {
        let deadline = RunDeadline::starting_now(self.max_manifest_time);
        let view = match self.jobs.get_manifest_for_worker(&lease).await {
            Ok(v) => v,
            Err(LeaseError::LeaseLost { .. }) => {
                warn_lease_lost(&lease, "reading the claimed manifest");
                return Ok(());
            }
            Err(LeaseError::Storage(e)) => return Err(e),
        };
        match self.jobs.mark_manifest_processing(&lease).await {
            Ok(()) => {}
            Err(LeaseError::LeaseLost { .. }) => {
                warn_lease_lost(&lease, "marking the manifest processing");
                return Ok(());
            }
            Err(LeaseError::Storage(e)) => return Err(e),
        }

        let Some(manifest_url) = view.manifest_url.clone() else {
            // Nothing to fetch (status-only submission). Publish its empty
            // terminal generation with the live lease.
            let keeper = LeaseKeeper::spawn(
                Arc::new(JobStoreRenewal(Arc::clone(&self.jobs))),
                lease.clone(),
                ByteProgress::default(),
                CancelToken::new(),
            );
            let _ = self
                .publish_collected_artifacts(
                    &lease,
                    keeper,
                    Vec::new(),
                    ManifestPublicationStatus::Completed,
                    None,
                )
                .await?;
            return Ok(());
        };

        let progress = ByteProgress::default();
        // Abort is cooperative and means "stop soon": the keeper trips this
        // token when the submission stops being ingestable, the ingest loops
        // check it between batches, and this job checks it between files. Every
        // per-file clone of `opts` shares the one token (#968).
        let cancel = CancelToken::new();
        // The lease must stay heartbeated *through* a file, not only between
        // files, and independently of how often the ingest future yields; the
        // keeper renews from its own task until dropped.
        //
        // Spawned here rather than after pre-sizing (#953): fetching the remote
        // manifest and HEAD-ing its output files can take minutes on a
        // file-heavy corpus, and that whole window used to pass without a
        // single heartbeat. The keeper only *flushes bytes* once
        // `progress.total` is non-zero, so starting it early adds heartbeats
        // and nothing else.
        //
        // It also starts the abort watch that much earlier, which those same
        // minutes are the reason to want: an operator who gives up during
        // `reading manifest` or `sizing` now has the token tripped before the
        // first file is opened, so the ingest stops at its first batch check
        // instead of running the whole corpus first (#968).
        let keeper = LeaseKeeper::spawn(
            Arc::new(JobStoreRenewal(Arc::clone(&self.jobs))),
            lease.clone(),
            progress.clone(),
            cancel.clone(),
        );
        // Shutdown stops the ingest at its next batch boundary, as an abort
        // would. `wind_down` tells the two apart afterwards (#1531).
        let _shutdown_bridge = ShutdownBridge::spawn(self.shutdown.clone(), cancel.clone());

        if lease.attempt > self.max_attempts {
            let attempts = self.max_attempts;
            tracing::warn!(
                submission = %lease.submission_id,
                manifest = %lease.manifest_id,
                attempts,
                "bulk-submit manifest abandoned: every run of it ended without finishing"
            );
            return self
                .fail_before_ingest(
                    &lease,
                    keeper,
                    &manifest_url,
                    &abandoned_manifest_message(attempts),
                    abandoned_manifest_message(attempts),
                )
                .await;
        }

        // The stored fetch credentials could not be opened (sealed under a key
        // this process does not hold). Fetching without them would fail at the
        // provider with a less clear error, on every reclaim.
        if let Some(message) = view.fetch_secrets_error.clone() {
            return self
                .fail_before_ingest(&lease, keeper, &manifest_url, &message, message.clone())
                .await;
        }

        // 1. Fetch the remote Bulk Export Manifest.
        self.report_phase(&lease, ManifestPhase::ReadingManifest, 0, 0)
            .await;
        // Bounded by the fetch budget, and abandoned the moment the lease is
        // lost or the submission aborted: neither the read timeout nor the
        // batch-boundary checks reach this request.
        let fetched = tokio::select! {
            biased;
            _ = keeper.lost() => {
                warn_lease_lost(&lease, "fetching the manifest");
                return Ok(());
            }
            message = deadline.reached() => {
                Err(StorageError::BulkSubmit(BulkSubmitError::InputStream {
                    message,
                    source: None,
                }))
            }
            fetched = tokio::time::timeout(
                self.manifest_fetch_timeout,
                self.fetcher.fetch_manifest(
                    lease.tenant.tenant_id(),
                    view.owner_subject.as_deref(),
                    &manifest_url,
                    &view.file_request_headers,
                    &view.oauth_metadata_urls,
                    view.file_encryption_key.as_ref(),
                ),
            ) => fetched.unwrap_or_else(|_elapsed| {
                Err(StorageError::BulkSubmit(BulkSubmitError::InputStream {
                    message: format!(
                        "manifest fetch exceeded {} s (HFS_BULK_SUBMIT_MANIFEST_FETCH_TIMEOUT)",
                        self.manifest_fetch_timeout.as_secs()
                    ),
                    source: None,
                }))
            }),
        };
        let manifest = match fetched {
            Ok(m) => m,
            Err(e) => {
                let failure_message = e.to_string();
                return self
                    .fail_before_ingest(
                        &lease,
                        keeper,
                        &manifest_url,
                        &format!("failed to fetch manifest: {failure_message}"),
                        failure_message,
                    )
                    .await;
            }
        };

        let listed_files = u64::try_from(manifest.output.len())
            .unwrap_or(u64::MAX)
            .saturating_add(u64::try_from(manifest.deleted.len()).unwrap_or(u64::MAX));
        if listed_files > self.max_manifest_files {
            let message = manifest_file_cap_message(listed_files, self.max_manifest_files);
            tracing::warn!(
                submission = %lease.submission_id,
                manifest = %lease.manifest_id,
                files = listed_files,
                max = self.max_manifest_files,
                "bulk-submit manifest lists more files than HFS_BULK_SUBMIT_MAX_MANIFEST_FILES allows; none is fetched"
            );
            return self
                .fail_before_ingest(&lease, keeper, &manifest_url, &message, message.clone())
                .await;
        }

        // Apply the pre-coordinated `import` directives the Data Provider sent at
        // kickoff. `metadata` carries no processing semantics of its own — it is
        // retained with the manifest and surfaced here for operators.
        let import_mode = ImportMode::from_directives(&view.import_directives);
        if !view.metadata.is_empty() {
            tracing::info!(
                submission = %lease.submission_id,
                manifest = %lease.manifest_id,
                metadata = ?view.metadata,
                "ingesting manifest with submission metadata"
            );
        }
        let opts = BulkProcessingOptions::new()
            .with_import_mode(import_mode)
            .with_defer_indexing(self.defer_indexing)
            .with_skip_unchanged(self.skip_unchanged)
            .with_receipt_mode(self.receipt_mode)
            .with_record_changes(self.record_changes)
            .with_byte_progress(progress.clone())
            .with_cancel(cancel.clone());
        let opts = match self.batch_size {
            Some(batch_size) => opts.with_batch_size(batch_size),
            None => opts,
        };
        let opts = match self.max_line_bytes {
            Some(max_line_bytes) => opts.with_max_line_bytes(max_line_bytes),
            None => opts,
        };
        let opts = match self.batch_writers {
            Some(batch_writers) => opts.with_batch_writers(batch_writers),
            None => opts,
        };
        // Per-batch write reporting (#1078): the engine calls it the moment
        // each batch commits, independently of how the file or run ends.
        let opts = match &self.write_observer {
            Some(observer) => opts.with_batch_observer(Arc::new(BatchCountsReporter {
                observer: Arc::clone(observer),
            })),
            None => opts,
        };
        let file_count = manifest.output.len() as u64;
        // Reserve 0 for the aggregated entry-error artifact and 1 for the
        // manifest-fetch failure. Per-file output/deleted indexes follow their
        // input ordinal so concurrent completion order cannot renumber them.
        let output_len = u64::try_from(manifest.output.len()).ok();
        let deleted_len = u64::try_from(manifest.deleted.len()).ok();
        let artifact_count = output_len
            .and_then(|output| deleted_len.and_then(|deleted| output.checked_add(deleted)))
            .and_then(|files| files.checked_add(u64::from(MANIFEST_FETCH_ERROR_PART_INDEX + 1)));
        match artifact_count {
            Some(count) if count <= i32::MAX as u64 => {}
            Some(count) => {
                return Err(internal_error(format!(
                    "bulk submit manifest has too many artifacts: {count}"
                )));
            }
            None => {
                return Err(internal_error(
                    "bulk submit manifest has too many artifacts".to_string(),
                ));
            }
        }
        // Files an earlier run of this manifest walked to their end are
        // neither sized nor fetched again (#1610); they still count as done
        // in the phase counters so the status endpoint sees the full total.
        let completed_files: std::collections::HashSet<String> = view
            .completed_output_files
            .iter()
            .filter(|url| manifest.output.iter().any(|file| &file.url == *url))
            .cloned()
            .collect();
        if !completed_files.is_empty() {
            tracing::info!(
                submission = %lease.submission_id,
                manifest = %lease.manifest_id,
                skipped = completed_files.len(),
                files = manifest.output.len(),
                "bulk-submit resumes a reclaimed manifest: output files an earlier run walked to their end are skipped"
            );
        }
        // Pre-size the byte denominator: every output file's advertised size
        // up front, so the percentage never recomputes against a partial
        // total — learned lazily per file, each newly opened file yanked the
        // bar backwards on multi-file manifests (#874). Encrypted files are
        // skipped (wire length ≠ decrypted length); any unknown size falls
        // back to lazy accumulation below, and so does a pre-size that
        // outlasts its budget: a slow answer to a HEAD is not an error, so
        // without the budget the origin decides how long this phase holds
        // the worker.
        //
        // The HEADs run `file_concurrency` at a time, like the ingest fan-out
        // below: serially, a manifest with hundreds of outputs spent hundreds
        // of sequential round trips here before the first byte was read (#953).
        let mut presized = false;
        if view.file_encryption_key.is_none() && !manifest.output.is_empty() {
            self.report_phase(&lease, ManifestPhase::Sizing, 0, file_count)
                .await;
            let sum = AtomicU64::new(0);
            let all_known = AtomicBool::new(true);
            let sized = AtomicU64::new(0);
            let sum_ref = &sum;
            let all_known_ref = &all_known;
            let sized_ref = &sized;
            let view_ref = &view;
            let lease_ref = &lease;
            let manifest_ref = &manifest;
            let completed_ref = &completed_files;

            // Indexed like the ingest fan-out below, so the closure's argument
            // stays owned and the future may borrow `manifest.output[i]`.
            let mut sizing = futures::stream::iter(0..manifest.output.len())
                .map(|i| async move {
                    // One unknown size poisons the total anyway, so stop
                    // spending round trips on the queued remainder. The
                    // in-flight ones still finish; their results are discarded.
                    if !all_known_ref.load(Ordering::Relaxed) {
                        return;
                    }
                    let file = &manifest_ref.output[i];
                    // A file whose type is refused is never fetched, so it
                    // is not probed either.
                    if completed_ref.contains(&file.url)
                        || refused_file_type(file, view_ref.fhir_version).is_some()
                    {
                        let done = sized_ref.fetch_add(1, Ordering::Relaxed) + 1;
                        self.report_phase(lease_ref, ManifestPhase::Sizing, done, file_count)
                            .await;
                        return;
                    }
                    match self
                        .fetcher
                        .file_size(
                            lease_ref.tenant.tenant_id(),
                            view_ref.owner_subject.as_deref(),
                            &file.url,
                            &view_ref.file_request_headers,
                            manifest_ref.requires_access_token,
                            &view_ref.oauth_metadata_urls,
                        )
                        .await
                    {
                        Ok(Some(len)) => {
                            sum_ref.fetch_add(len, Ordering::Relaxed);
                        }
                        _ => {
                            all_known_ref.store(false, Ordering::Relaxed);
                            return;
                        }
                    }
                    // A fenced UPDATE per HEAD, which is cheap next to the
                    // network round trip it follows — and it is the only thing
                    // the status endpoint can report during this window.
                    let done = sized_ref.fetch_add(1, Ordering::Relaxed) + 1;
                    self.report_phase(lease_ref, ManifestPhase::Sizing, done, file_count)
                        .await;
                })
                .buffer_unordered(self.file_concurrency.max(1));
            let mut over_budget = false;
            let mut past_ceiling = false;
            let lost = tokio::select! {
                biased;
                _ = keeper.lost() => true,
                _ = deadline.reached() => {
                    past_ceiling = true;
                    false
                }
                drained = tokio::time::timeout(self.sizing_timeout, async {
                    while sizing.next().await.is_some() {}
                }) => {
                    over_budget = drained.is_err();
                    false
                }
            };
            drop(sizing);
            if lost {
                warn_lease_lost(&lease, "sizing the output files");
                return Ok(());
            }
            if past_ceiling {
                all_known.store(false, Ordering::Relaxed);
            }
            if over_budget {
                all_known.store(false, Ordering::Relaxed);
                tracing::warn!(
                    submission = %lease.submission_id,
                    manifest = %lease.manifest_id,
                    sized = sized.load(Ordering::Relaxed),
                    files = file_count,
                    budget_secs = self.sizing_timeout.as_secs(),
                    "bulk-submit stopped sizing the output files: the phase exceeded HFS_BULK_SUBMIT_SIZING_TIMEOUT; the ingest goes on and learns each file's size as it opens it"
                );
            }

            // A zero sum (every file empty, or a source misreporting sizes)
            // presizes nothing — the lazy path below stays the authority.
            let sum = sum.load(Ordering::Relaxed);
            if all_known.load(Ordering::Relaxed) && sum > 0 {
                progress.total.store(sum, Ordering::Relaxed);
                presized = true;
            }
        }
        // Percentages need every file's size; one sizeless file (e.g. a
        // gzip-decompressed stream) poisons the total for the whole manifest
        // and the status endpoint falls back to manifest-count progress.
        // Files whose download has *started*, for the `downloading file N of M`
        // report. Approximate by construction when `file_concurrency > 1` —
        // several files are in flight at once — which is fine for a coarse
        // "it is moving" signal that the byte counters take over from.

        // A run that defers indexing lets the store drop, for the ingest, an
        // index it would rather rebuild once at the end. How much the run is
        // about to write decides whether that pays off: the counts the manifest
        // declares, when every file still to ingest has one; failing that the
        // presized bytes, at about 1 KiB a resource; otherwise unknown.
        if self.defer_indexing && !manifest.output.is_empty() {
            let estimated_resources: Option<u64> = manifest
                .output
                .iter()
                .filter(|f| !completed_files.contains(&f.url))
                .try_fold(0u64, |acc, f| acc.checked_add(f.count?))
                .or_else(|| {
                    if presized {
                        Some((progress.total.load(Ordering::Relaxed) / 1024).max(1))
                    } else {
                        None
                    }
                });
            match self.jobs.begin_bulk_ingest(estimated_resources).await {
                Ok(true) => {
                    ingest_window_opened.store(true, Ordering::Release);
                }
                Ok(false) => {}
                // The window only saves write cost, so the ingest goes on
                // without it.
                Err(error) => {
                    tracing::warn!(
                        submission = %lease.submission_id,
                        manifest = %lease.manifest_id,
                        %error,
                        "bulk-submit: could not open index defer window; continuing with indexes active"
                    );
                }
            }
        }

        // 2. Ingest the `output` files. Up to `file_concurrency` at a time run
        // concurrently (fan-out): each file's fetch, parse, and write overlaps
        // the others', which a concurrent-writer backend turns into throughput.
        // The manifest's files carry disjoint resource types, so their entry
        // receipts and rollback records never collide. A file's own failures
        // are recorded and counted without aborting the manifest, exactly as
        // the sequential loop did, and only a storage error on the bookkeeping
        // path aborts the job.
        //
        // This tally is run-local and feeds the status artifacts only. The
        // manifest's persisted counters are cumulative across runs and belong
        // to the ingestion engine's per-batch bookkeeping (#969).
        let lease_control = keeper.control();
        let file_run = Arc::new(OwnedFileRunContext {
            lease: lease.clone(),
            manifest_url: manifest_url.clone(),
            request_headers: view.file_request_headers.clone(),
            oauth_metadata_urls: view.oauth_metadata_urls.clone(),
            owner_subject: view.owner_subject.clone(),
            encryption_key: view.file_encryption_key.clone(),
            requires_access_token: manifest.requires_access_token,
            options: opts,
            fhir_version: view.fhir_version,
            file_count,
            completed_files,
            resume_lines: view.file_resume_lines.iter().cloned().collect(),
            presized,
            failed: AtomicU64::new(0),
            file_level_failed: AtomicU64::new(0),
            opened: AtomicU64::new(0),
            totals_known: AtomicBool::new(true),
            progress: progress.clone(),
            error_records: tokio::sync::Mutex::new(Vec::new()),
            file_failures: std::sync::Mutex::new(Vec::new()),
            fetch_budget: FailedFetchBudget::new(self.failed_fetch_budget),
            deadline,
            lease_control,
        });
        // The share of `failed_at` that is *file*-level: a file that never
        // opened, or one whose stream broke part-way. Each already writes its
        // own `failed to fetch/ingest file ...` artifact and produces no entry
        // receipts, so it must not also be counted into the summary
        // OperationOutcome `write_result_artifact_pages` writes for entries the
        // engine counted but never persisted (#1127). Kept separate rather than
        // held out of `failed_at`, because the manifest counters and the
        // terminal status still have to see these failures.
        // File-level fetch/ingest failures write their own finalized artifacts.
        // No staged row exists; all finalized records are collected and handed
        // to one publication call after the whole run.
        // Every input file that could not be ingested to its end, as
        // `(redacted url, cause)`. Any entry fails the manifest (#1127): a file
        // cut short mid-stream leaves its committed batches in storage and
        // silently drops the rest, which must never read `completed`.
        //
        // The ingest runs as one block so that every way out of it, an error
        // included, passes the `end_bulk_ingest` below before the run returns.
        let ingest_files_result: StorageResult<IngestFilesOutcome> = async {
            if self.file_concurrency > 1
                && let Some(executor) = &self.owned_file_executor
            {
                match run_independent_file_tasks(
                    Arc::clone(executor),
                    manifest.output.clone(),
                    Arc::clone(&file_run),
                    self.file_concurrency,
                )
                .await?
                {
                    IndependentCompletion::Completed => {}
                    IndependentCompletion::Cancelled => {
                        return Ok(IngestFilesOutcome::Cancelled);
                    }
                    IndependentCompletion::LeaseLost => {
                        return Ok(IngestFilesOutcome::LeaseLost(
                            "draining independent output-file tasks",
                        ));
                    }
                }
            } else {
                let mut ingest = futures::stream::iter(manifest.output.iter().cloned().enumerate())
                    .map(|(input_index, file)| {
                        let context =
                            OwnedFileContext::new(Arc::clone(&file_run), file, input_index);
                        async move {
                            process_output_file(
                                self.jobs.as_ref(),
                                self.fetcher.as_ref(),
                                self.output.as_ref(),
                                context.as_borrowed(),
                            )
                            .await
                        }
                    })
                    .buffer_unordered(self.file_concurrency.max(1));
                let drain = async {
                    while let Some(result) = ingest.next().await {
                        result?;
                    }
                    Ok::<(), StorageError>(())
                };
                let completed = tokio::select! {
                    biased;
                    _ = keeper.lost() => false,
                    result = drain => {
                        result?;
                        true
                    }
                };
                drop(ingest);
                if !completed {
                    return Ok(IngestFilesOutcome::LeaseLost(
                        "draining inline output-file futures",
                    ));
                }
            }
            // A cancelled ingest winds its files down and still "completes"; stop
            // before reporting the files downloaded.
            if keeper.should_stop() {
                return Ok(IngestFilesOutcome::Cancelled);
            }
            // Every output file has been consumed to its end. The counters keep
            // outranking the phase at the status endpoint, so this is rendered as
            // a suffix on the progress line rather than in place of it (#1218).
            self.report_phase(&lease, ManifestPhase::Downloaded, file_count, file_count)
                .await;
            let failed = file_run.failed.load(Ordering::Relaxed);
            // Carried to the receipt step so the summary OperationOutcome can
            // discount the failures that already have an artifact of their own.
            let file_level_failures = file_run.file_level_failed.load(Ordering::Relaxed);

            // 2b. Process `deleted` files — transaction Bundles / resource refs to
            // remove. Successful deletions across every deleted file share one
            // part-0 receipt; a deleted-file fetch failure gets a source-ordinal
            // error artifact and does not abort the remaining files.
            let mut records = file_run.error_records.lock().await.clone();
            let mut deleted_refs = Vec::new();
            for (input_index, file) in manifest.deleted.iter().enumerate() {
                if keeper.should_stop() {
                    return Ok(IngestFilesOutcome::Cancelled);
                }
                if let Some(reason) = file_run
                    .deadline
                    .refusal()
                    .or_else(|| file_run.fetch_budget.refusal())
                {
                    let url = redact_url(&file.url);
                    let deleted_error = self
                        .write_manifest_error(
                            &lease,
                            &manifest_url,
                            manifest.output.len() as u32 + input_index as u32 + 2,
                            &format!("skipped deleted file {url}: {reason}"),
                        )
                        .await?;
                    records.push(deleted_error);
                    push_failure(&file_run.file_failures, url, reason);
                    continue;
                }
                let fetch_started = tokio::time::Instant::now();
                let (opened, queued) = tokio::select! {
                    biased;
                    message = file_run.deadline.reached() => {
                        (
                            Err(StorageError::BulkSubmit(BulkSubmitError::InputStream {
                                message,
                                source: None,
                            })),
                            Duration::ZERO,
                        )
                    }
                    opened = self.fetcher.open_file_stream_timed(
                        lease.tenant.tenant_id(),
                        view.owner_subject.as_deref(),
                        &file.url,
                        &view.file_request_headers,
                        manifest.requires_access_token,
                        &view.oauth_metadata_urls,
                        view.file_encryption_key.as_ref(),
                    ) => opened,
                };
                match opened {
                    Ok((reader, _)) => {
                        if let Err(e) = self
                            .process_deleted_stream(
                                &lease,
                                file_run.deadline.bound(reader),
                                &mut deleted_refs,
                            )
                            .await
                        {
                            file_run
                                .fetch_budget
                                .charge(fetch_started.elapsed().saturating_sub(queued));
                            let cause = error_chain(&e);
                            let url = redact_url(&file.url);
                            tracing::warn!(
                                submission = %lease.submission_id,
                                manifest = %lease.manifest_id,
                                url = %url,
                                error = %cause,
                                "bulk-submit deleted file failed part-way; the manifest will fail"
                            );
                            let deleted_error = self
                                .write_manifest_error(
                                    &lease,
                                    &manifest_url,
                                    manifest.output.len() as u32 + input_index as u32 + 2,
                                    &format!("failed to read deleted file {url}: {cause}"),
                                )
                                .await?;
                            records.push(deleted_error);
                            push_failure(&file_run.file_failures, url, cause);
                        }
                    }
                    Err(e) => {
                        file_run
                            .fetch_budget
                            .charge(fetch_started.elapsed().saturating_sub(queued));
                        let cause = error_chain(&e);
                        let url = redact_url(&file.url);
                        tracing::warn!(
                            submission = %lease.submission_id,
                            manifest = %lease.manifest_id,
                            url = %url,
                            error = %cause,
                            "bulk-submit could not open a deleted file; the manifest will fail"
                        );
                        let deleted_error = self
                            .write_manifest_error(
                                &lease,
                                &manifest_url,
                                manifest.output.len() as u32 + input_index as u32 + 2,
                                &format!("failed to fetch deleted file {url}: {cause}"),
                            )
                            .await?;
                        records.push(deleted_error);
                        push_failure(&file_run.file_failures, url, cause);
                    }
                }
            }
            if !deleted_refs.is_empty() {
                let deleted_record = self
                    .write_deleted_artifact(&lease, &manifest_url, &deleted_refs)
                    .await?;
                records.push(deleted_record);
            }
            Ok(IngestFilesOutcome::Completed {
                failed,
                file_level_failures,
                records,
            })
        }
        .await;

        // A failed rebuild does not fail the manifest: its resources are
        // written, and what was dropped stays recorded for the next run end,
        // startup heal, or on-demand export.
        if ingest_window_opened.swap(false, Ordering::AcqRel)
            && let Err(error) = self.jobs.end_bulk_ingest().await
        {
            tracing::warn!(
                submission = %lease.submission_id,
                manifest = %lease.manifest_id,
                %error,
                "bulk-submit: could not rebuild deferred ingest indexes; the next bulk ingest end, startup heal, or on-demand export will retry"
            );
        }

        let (mut failed, file_level_failures, mut records) = match ingest_files_result? {
            IngestFilesOutcome::Completed {
                failed,
                file_level_failures,
                records,
            } => (failed, file_level_failures, records),
            IngestFilesOutcome::Cancelled => {
                self.wind_down(&lease, keeper).await;
                return Ok(());
            }
            IngestFilesOutcome::LeaseLost(step) => {
                warn_lease_lost(&lease, step);
                return Ok(());
            }
        };

        // 2c. Push this manifest's ingested resources into the deployment's
        // secondary search indexes, before the receipt is written (#1007): a
        // resource a secondary rejects after retries must not read `success`
        // in the receipt or the status counts. Same wind-down gate as the
        // receipt step below: a lost lease or an abort must not sync into a
        // manifest another worker (or the abort itself) already owns.
        if keeper.should_stop() {
            self.wind_down(&lease, keeper).await;
            return Ok(());
        }
        let sync = match self.jobs.sync_ingested(&lease).await {
            Ok(report) => report,
            Err(LeaseError::LeaseLost { .. }) => {
                warn_lease_lost(&lease, "syncing ingested resources to search");
                return Ok(());
            }
            Err(LeaseError::Storage(e)) => return Err(e),
        };
        if sync.unindexed > 0 && sync.repair_scheduled {
            // Stored, and rebuilt by the deferred reindex below: reported as a
            // `warning`, so they are not failed entries either (#1666).
            tracing::warn!(
                submission = %lease.submission_id,
                manifest = %lease.manifest_id,
                unindexed = sync.unindexed,
                synced = sync.synced,
                "bulk-submit: a secondary rejected ingested resources after retries; \
                 they are reported as warnings and the deferred reindex rebuilds them"
            );
        } else if sync.unindexed > 0 {
            tracing::warn!(
                submission = %lease.submission_id,
                manifest = %lease.manifest_id,
                unindexed = sync.unindexed,
                synced = sync.synced,
                "bulk-submit: a secondary rejected ingested resources after retries; \
                 their entry results are now processing-error"
            );
            // `processed_entries` is not corrected: it is cumulative across
            // runs and over-reporting is the safe direction (see
            // `SubmitWorkerStorage::add_manifest_progress`'s docs).
            // `failed_entries` must still grow, so the status counts and this
            // manifest's own receipt agree.
            if let Err(e) = self
                .jobs
                .add_manifest_progress(&lease, 0, sync.unindexed, 0)
                .await
            {
                return fenced_write_outcome(&file_run.lease_control, e);
            }
        }
        // Counted either way: the receipt writer compares this with the
        // `processing-error` rows it finds to spot failures the engine did not
        // persist, and these rows are `processing-error` whatever their
        // severity.
        failed += sync.unindexed;
        for d in &sync.drift {
            tracing::warn!(
                submission = %lease.submission_id,
                manifest = %lease.manifest_id,
                resource_type = %d.resource_type,
                backend_id = %d.backend_id,
                primary_count = d.primary_count,
                search_count = d.search_count,
                "bulk-submit: primary and search index disagree on this resource type's count"
            );
        }

        // 3. Emit per-type `output` receipts and an aggregated `error` artifact.
        // A wound-down job writes neither these nor a terminal manifest status:
        // the receipts would claim a manifest that never finished, and an
        // aborted manifest's outcome is already recorded by the abort (#968).
        if keeper.should_stop() {
            self.wind_down(&lease, keeper).await;
            return Ok(());
        }
        // Receipts spool to disk and replay part by part, so the lease has to
        // cover the whole step: a reclaimed manifest must not keep writing
        // artifacts a second worker is about to produce as well.
        let receipts = tokio::select! {
            biased;
            _ = keeper.lost() => None,
            receipts = self.write_result_artifacts(
                &lease,
                &manifest_url,
                view.fhir_version,
                failed,
                file_level_failures,
                &sync.drift,
            ) => Some(receipts?),
        };
        let Some(receipts) = receipts else {
            tracing::warn!(
                submission = %lease.submission_id,
                manifest = %lease.manifest_id,
                worker = %lease.worker_id,
                "bulk-submit run abandoned while writing result receipts: its lease \
                 is no longer held"
            );
            return Ok(());
        };
        records.extend(receipts);

        // 4. Publish all finalized artifacts and the terminal state together
        // where the storage engine supports it. A manifest with any input file
        // that could not be read to its end is `failed`, never `completed`
        // (#1127): its receipts and error artifacts are published all the same,
        // so what did commit stays visible, but the status must not tell the
        // operator the import succeeded.
        let file_failures = std::mem::take(
            &mut *file_run
                .file_failures
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let terminal = match manifest_failure_message(&file_failures, input_file_count(&manifest)) {
            Some(error_message) => {
                let error_message = match file_run.deadline.skipped_note() {
                    Some(note) => format!("{error_message}. {note}"),
                    None => error_message,
                };
                let error_message = match file_run.fetch_budget.skipped_note() {
                    Some(note) => format!("{error_message}. {note}"),
                    None => error_message,
                };
                tracing::warn!(
                    submission = %lease.submission_id,
                    manifest = %lease.manifest_id,
                    failed_files = file_failures.len(),
                    error = %error_message,
                    "bulk-submit manifest failed: not every input file could be ingested"
                );
                ManifestPublicationStatus::Failed { error_message }
            }
            None => ManifestPublicationStatus::Completed,
        };
        // The rebuild the manifest owes is recorded with its terminal state. It
        // owes one only if something here will run it: without a hook the
        // operator is told to run `$reindex` instead.
        let owed = deferred_reindex_scope(self.defer_indexing, &manifest.output, &sync)
            .filter(|_| self.reindex_hook.is_some())
            .map(|scope| scope.types())
            .filter(|types| !types.is_empty());
        let published = self
            .publish_collected_artifacts(&lease, keeper, records, terminal, owed.as_deref())
            .await?;
        crate::perf::log_submit_runtime_metrics();

        // 5. Fast-load (#903): the manifest ingested without search indexing —
        // rebuild the indexes for its resource types now. Fire-and-forget:
        // the manifest is already terminal, and the hook drives the same
        // machinery $reindex does. A failed manifest still reindexes: what it
        // did commit must be searchable.
        if published {
            self.reindex_deferred(&lease, &manifest.output, &sync).await;
        }
        Ok(())
    }

    /// Ends a run that stopped before its natural end.
    ///
    /// If the stop came from shutdown, and the lease is still held, the lease
    /// is handed back so the manifest can be claimed again at once (#1531).
    /// Otherwise this only logs: an aborted manifest already belongs to the
    /// abort, and a lost lease to whoever reclaimed it.
    async fn wind_down(&self, lease: &ManifestLease, keeper: LeaseKeeper) {
        let cancelled = keeper.cancelled();
        let lease_lost = keeper.control.lease_lost();
        // Renewals stop before the lease is handed back: a heartbeat that
        // lands after the release finds the lease gone and reports it stolen.
        drop(keeper);
        if !(cancelled && !lease_lost && self.shutdown.is_cancelled()) {
            log_wind_down(lease, cancelled);
            return;
        }
        // Fenced on the manifest still being `processing`: if an abort landed
        // alongside the shutdown, the release is a no-op and the abort stands.
        match self.jobs.release(lease.clone()).await {
            Ok(true) => tracing::info!(
                submission = %lease.submission_id,
                manifest = %lease.manifest_id,
                worker = %lease.worker_id,
                "bulk-submit manifest stopped for shutdown; lease released and the \
                 manifest re-queued, its files are walked again by the next claim"
            ),
            Ok(false) => tracing::info!(
                submission = %lease.submission_id,
                manifest = %lease.manifest_id,
                worker = %lease.worker_id,
                "bulk-submit manifest stopped for shutdown; its lease was no longer held"
            ),
            Err(e) => tracing::warn!(
                submission = %lease.submission_id,
                manifest = %lease.manifest_id,
                worker = %lease.worker_id,
                error = %e,
                "bulk-submit manifest stopped for shutdown, but releasing its lease \
                 failed; the manifest waits for the lease to expire"
            ),
        }
    }

    /// Reads back this manifest's entry results and writes `output` receipts
    /// (grouped by resource type) plus a single aggregated `error` artifact,
    /// spooling them to disk instead of holding the receipt set in memory (#982).
    ///
    /// `drift` adds one `warning` OperationOutcome per [`IndexDrift`] to the
    /// `error` artifact, naming the `$reindex` repair. A drift is a tenant-wide
    /// count disagreement, not a failed entry: it does not affect
    /// `failed_count` or any `output` line.
    ///
    /// `file_level_failures` is the part of `failed_count` contributed by whole
    /// input files that could not be fetched or could not be read to their end.
    /// Those already carry their own error artifact and never produce entry
    /// receipts, so they are excluded from the uncaptured-entry summary (#1127).
    async fn write_result_artifacts(
        &self,
        lease: &ManifestLease,
        manifest_url: &str,
        _fhir_version: FhirVersion,
        failed_count: u64,
        file_level_failures: u64,
        drift: &[IndexDrift],
    ) -> StorageResult<Vec<SubmitFileRecord>> {
        let pages = entry_result_pages(|continuation| async move {
            self.jobs
                .get_entry_results_page(
                    &lease.tenant,
                    &lease.submission_id,
                    &lease.manifest_id,
                    None,
                    1000,
                    continuation.as_ref(),
                )
                .await
        });
        let spools = ReceiptSpools::new()?;
        self.write_result_artifact_pages(
            spools,
            lease,
            manifest_url,
            failed_count.saturating_sub(file_level_failures),
            drift,
            pages,
        )
        .await
    }

    /// Streams the entry-result pages into spools, then replays them into parts.
    ///
    /// The spools are owned by the caller so a test can watch the directory a
    /// run spools into; production callers hand in a fresh temp directory.
    ///
    /// `entry_failure_count` counts *entry*-level failures only; whole-file
    /// failures are netted out by the caller (see [`Self::write_result_artifacts`]).
    async fn write_result_artifact_pages(
        &self,
        mut spools: ReceiptSpools,
        lease: &ManifestLease,
        manifest_url: &str,
        entry_failure_count: u64,
        drift: &[IndexDrift],
        pages: impl futures::Stream<Item = StorageResult<EntryResultPage>>,
    ) -> StorageResult<Vec<SubmitFileRecord>> {
        use futures::TryStreamExt;
        let mut severity: std::collections::BTreeMap<String, u64> =
            std::collections::BTreeMap::new();
        let mut redacted_file = RedactedFileUrl::default();

        // One page at a time: every entry is consumed, serialized, and dropped
        // before the next page is fetched, so no page's receipts outlive it.
        futures::pin_mut!(pages);
        while let Some(page) = pages.try_next().await? {
            for paged in page.entries {
                let stored_identity = paged.stored_identity;
                let mut entry = paged.result;
                match entry.outcome {
                    BulkEntryOutcome::Success => {
                        if let Some(id) = &entry.resource_id {
                            let line =
                                json!({"reference": format!("{}/{}", entry.resource_type, id)})
                                    .to_string();
                            spools.push_output(&entry.resource_type, &line).await?;
                        }
                    }
                    BulkEntryOutcome::ValidationError | BulkEntryOutcome::ProcessingError => {
                        // The stored outcome carries the error; a result without
                        // one still gets a receipt in the same shape.
                        let stored = entry.operation_outcome.take();
                        let oo = with_input_attribution(
                            match stored {
                                Some(oo) => oo,
                                None => default_error_outcome(&entry),
                            },
                            stored_identity.as_ref(),
                            &mut redacted_file,
                        );
                        tally_severity(&oo, &mut severity);
                        spools.push_error(&oo.to_string()).await?;
                    }
                    BulkEntryOutcome::Skipped => {}
                }
            }
        }

        // The streaming engine counts parse / wrong-type failures but does not
        // persist them as per-line entry results. Surface any such uncaptured
        // failures as a summary OperationOutcome so the status manifest's `error`
        // array reflects them (partial success).
        //
        // Whole-file failures are already out of `entry_failure_count`: each has
        // its own `failed to fetch/ingest file ...` artifact and no entry
        // receipts to match against, so counting them here produced a second,
        // misleading "could not be parsed" artifact for a file that simply broke
        // mid-body (#1127). Only their own share is netted out, so a file that
        // failed part-way after committing batches still reports whatever
        // genuine entry failures the engine did not persist.
        let recorded_errors = spools.error_rows();
        if entry_failure_count > recorded_errors {
            let uncaptured = entry_failure_count - recorded_errors;
            let oo = json!({
                "resourceType": "OperationOutcome",
                "issue": [{
                    "severity": "error",
                    "code": "processing",
                    "diagnostics": format!(
                        "{uncaptured} submitted resource(s) could not be parsed or did not \
                         match the declared resource type"
                    )
                }]
            });
            tally_severity(&oo, &mut severity);
            spools.push_error(&oo.to_string()).await?;
        }

        // One `warning` OperationOutcome per index drift (#1007): a tenant-wide
        // count disagreement, not a failed entry, so it neither touches
        // `failed_count` nor removes anything already collected in the output
        // spools. Pushed before the spools close, same as every other error line.
        for d in drift {
            let oo = json!({
                "resourceType": "OperationOutcome",
                "issue": [{
                    "severity": "warning",
                    "code": "incomplete",
                    "diagnostics": format!(
                        "Search index drift for {rt} (tenant-wide, not only this manifest): \
                         primary holds {pc} resources, {backend} holds {sc}. Run \
                         POST /{rt}/$reindex to rebuild. Without Elasticsearch \
                         refresh=wait_for a small difference can be writes not yet visible; \
                         confirm with GET /{rt}?_summary=count.",
                        rt = d.resource_type,
                        pc = d.primary_count,
                        backend = d.backend_id,
                        sc = d.search_count,
                    )
                }]
            });
            tally_severity(&oo, &mut severity);
            spools.push_error(&oo.to_string()).await?;
        }

        // Replay publishes the spool counters, so every writer has to be closed
        // first.
        spools.close_writers().await?;

        let mut records = Vec::new();

        // Replay one `output` part per observed resource type, alphabetically,
        // with a dense part index: a type that produced no success receipt has no
        // spool and consumes no index.
        for (idx, (resource_type, spool)) in spools.take_outputs().into_iter().enumerate() {
            let key = submit_artifact_key(
                &lease.tenant,
                &lease.submission_id,
                &lease.manifest_id,
                "output",
                Some(resource_type.as_str()),
                idx as u32,
                lease.fencing_token,
            );
            let (line_count, byte_count) = self.replay_receipt_spool(&spools, &key, &spool).await?;
            records.push(SubmitFileRecord {
                manifest_url: Some(manifest_url.to_string()),
                file_type: "output".to_string(),
                resource_type: Some(resource_type),
                part_index: idx as u32,
                file_path: key.resource_type,
                line_count,
                byte_count,
                count_severity: None,
            });
            // The bytes are never replayed twice: dropping the file now keeps the
            // disk peak lower while the remaining parts and any store scratch
            // coexist.
            spools.remove(&spool).await;
        }

        // Write a single aggregated `error` part (if any), last.
        if let Some(spool) = spools.take_error() {
            let key = submit_artifact_key(
                &lease.tenant,
                &lease.submission_id,
                &lease.manifest_id,
                "error",
                Some("OperationOutcome"),
                0,
                lease.fencing_token,
            );
            let (line_count, byte_count) = self.replay_receipt_spool(&spools, &key, &spool).await?;
            let count_severity = Value::Object(
                severity
                    .into_iter()
                    .map(|(k, v)| (k, Value::from(v)))
                    .collect(),
            );
            records.push(SubmitFileRecord {
                manifest_url: Some(manifest_url.to_string()),
                file_type: "error".to_string(),
                resource_type: Some("OperationOutcome".to_string()),
                part_index: 0,
                file_path: key.resource_type,
                line_count,
                byte_count,
                count_severity: Some(count_severity),
            });
            spools.remove(&spool).await;
        }
        Ok(records)
    }

    /// Copies one receipt spool into a finalized output part.
    ///
    /// The spool already holds exactly the serialized rows — one trailing
    /// newline each — so replay is a fixed-size byte copy into the part writer's
    /// sink: no row is re-serialized, parsed, or rematerialized, which is what
    /// keeps an oversized OperationOutcome from being allocated a second time.
    /// The part's counters come from the spool bookkeeping that counted those
    /// bytes. A spool that does not replay exactly that many bytes fails the
    /// manifest rather than publishing counts that disagree with the artifact.
    async fn replay_receipt_spool(
        &self,
        spools: &ReceiptSpools,
        key: &ExportPartKey,
        spool: &Spool,
    ) -> StorageResult<(u64, u64)> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut reader = spools.open_reader(spool).await?;
        let mut writer = self.output.open_writer(key).await?;
        let mut chunk = vec![0_u8; SPOOL_BUFFER_BYTES];
        let mut copied: u64 = 0;
        loop {
            let read = reader.read(&mut chunk).await.map_err(|e| {
                crate::error::StorageError::Backend(crate::error::BackendError::Internal {
                    backend_name: "bulk-submit-output".to_string(),
                    message: format!("read receipt spool: {e}"),
                    source: None,
                })
            })?;
            if read == 0 {
                break;
            }
            writer
                .writer
                .write_all(&chunk[..read])
                .await
                .map_err(artifact_write_error)?;
            copied += read as u64;
        }
        if copied != spool.bytes {
            return Err(internal_error(format!(
                "receipt spool for {} part {} replayed {copied} bytes, expected {}",
                key.file_type, key.part_index, spool.bytes
            )));
        }
        writer.line_count = spool.lines;
        writer.byte_count = spool.bytes;
        let finalized = self.output.finalize_part(key, writer).await?;
        Ok((finalized.line_count, finalized.size_bytes))
    }

    /// Applies deletions from a `deleted` NDJSON stream (transaction Bundles or
    /// bare resources), collecting `Type/id` references actually removed.
    async fn process_deleted_stream(
        &self,
        lease: &ManifestLease,
        reader: Box<dyn tokio::io::AsyncBufRead + Send + Unpin>,
        refs: &mut Vec<String>,
    ) -> std::io::Result<()> {
        use crate::core::bulk_submit_stream::{LineRead, read_line_capped};
        let mut reader = reader;
        let max_line_bytes = self.max_line_bytes();
        let mut buf = Vec::new();
        // A read error used to end the loop exactly like end-of-file, so a
        // deleted file cut short mid-stream went unnoticed (#1127).
        loop {
            buf.clear();
            match read_line_capped(&mut reader, &mut buf, max_line_bytes).await? {
                LineRead::Eof => break,
                LineRead::TooLong => continue,
                LineRead::Line(_) => {}
            }
            let Ok(line) = std::str::from_utf8(&buf) else {
                continue;
            };
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(val) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if val.get("resourceType").and_then(|v| v.as_str()) == Some("Bundle") {
                if let Some(entries) = val.get("entry").and_then(|e| e.as_array()) {
                    for e in entries {
                        if let Some(url) = e
                            .get("request")
                            .and_then(|r| r.get("url"))
                            .and_then(|u| u.as_str())
                            && let Some((ty, id)) = url.split_once('/')
                            && self.jobs.delete(&lease.tenant, ty, id).await.is_ok()
                        {
                            self.report_deleted(lease, ty);
                            refs.push(format!("{ty}/{id}"));
                        }
                    }
                }
            } else if let (Some(ty), Some(id)) = (
                val.get("resourceType").and_then(|v| v.as_str()),
                val.get("id").and_then(|v| v.as_str()),
            ) && self.jobs.delete(&lease.tenant, ty, id).await.is_ok()
            {
                self.report_deleted(lease, ty);
                refs.push(format!("{ty}/{id}"));
            }
        }
        Ok(())
    }

    /// Reports one live resource of `resource_type` removed by a `deleted`
    /// file (#1078). `delete` only succeeds against a live resource, so each
    /// call is one real removal, reported the moment it happened.
    fn report_deleted(&self, lease: &ManifestLease, resource_type: &str) {
        if let Some(observer) = &self.write_observer {
            observer.on_write(&WriteEvent::Counts {
                tenant: lease.tenant.tenant_id().clone(),
                resource_type: resource_type.to_string(),
                created: 0,
                updated: 0,
                deleted: 1,
                origin: WriteOrigin::BulkSubmit,
                at: Utc::now(),
            });
        }
    }

    /// Writes the `deleted` receipt artifact listing removed resource references.
    async fn write_deleted_artifact(
        &self,
        lease: &ManifestLease,
        manifest_url: &str,
        refs: &[String],
    ) -> StorageResult<SubmitFileRecord> {
        let lines: Vec<String> = refs
            .iter()
            .map(|r| json!({ "reference": r }).to_string())
            .collect();
        let key = submit_artifact_key(
            &lease.tenant,
            &lease.submission_id,
            &lease.manifest_id,
            "deleted",
            Some("Bundle"),
            0,
            lease.fencing_token,
        );
        let (line_count, byte_count) = self.write_part(&key, &lines).await?;
        Ok(SubmitFileRecord {
            manifest_url: Some(manifest_url.to_string()),
            file_type: "deleted".to_string(),
            resource_type: Some("Bundle".to_string()),
            part_index: 0,
            file_path: key.resource_type,
            line_count,
            byte_count,
            count_severity: None,
        })
    }

    /// Publishes the coarse pre-ingest phase for the status endpoint (#953).
    ///
    /// Best-effort by design: the phase is a cosmetic hint, so *no* failure
    /// here may change what the job does. That includes `LeaseLost` — a lost
    /// lease is already detected authoritatively by the [`LeaseKeeper`]'s
    /// heartbeat and checked at each file boundary, and letting a decorative
    /// write also decide control flow would add a way to abandon a healthy
    /// job without adding any way to notice a dead one.
    async fn report_phase(
        &self,
        lease: &ManifestLease,
        phase: ManifestPhase,
        files_done: u64,
        files_total: u64,
    ) {
        if let Err(e) = self
            .jobs
            .update_manifest_phase(lease, phase, files_done, files_total)
            .await
        {
            tracing::debug!(
                submission = %lease.submission_id,
                manifest = %lease.manifest_id,
                %phase,
                error = %e,
                "could not record bulk-submit pre-ingest phase"
            );
        }
    }

    /// Fails the manifest before this run ingested anything: one error
    /// artifact carrying `artifact_text`, then the terminal `failed` state
    /// with `error_message`.
    ///
    /// The artifact is best effort. When the output store cannot take it, the
    /// failure is logged and the manifest still goes terminal, with no
    /// artifact: left `processing`, it would be claimed again once its lease
    /// lapsed, and every claim would end the same way.
    async fn fail_before_ingest(
        &self,
        lease: &ManifestLease,
        keeper: LeaseKeeper,
        manifest_url: &str,
        artifact_text: &str,
        error_message: String,
    ) -> StorageResult<()> {
        // Whatever a prior run of this manifest already ingested must stay
        // searchable even though this run fails outright — sync it before the
        // manifest goes terminal, while the lease (and this heartbeat) still
        // covers the write. Best-effort: the manifest fails either way, and a
        // miss here is repaired by $reindex.
        if let Err(e) = self.jobs.sync_ingested(lease).await {
            tracing::warn!(
                submission = %lease.submission_id,
                manifest = %lease.manifest_id,
                error = %e,
                "bulk-submit: failed to sync ingested resources before failing the manifest"
            );
        }
        let files = match self
            .write_manifest_error(
                lease,
                manifest_url,
                MANIFEST_FETCH_ERROR_PART_INDEX,
                artifact_text,
            )
            .await
        {
            Ok(error_file) => vec![error_file],
            Err(e) => {
                tracing::warn!(
                    submission = %lease.submission_id,
                    manifest = %lease.manifest_id,
                    error = %e,
                    "bulk-submit: could not write the manifest's error artifact; failing the manifest without it"
                );
                Vec::new()
            }
        };
        let _ = self
            .publish_collected_artifacts(
                lease,
                keeper,
                files,
                ManifestPublicationStatus::Failed { error_message },
                None,
            )
            .await?;
        Ok(())
    }

    async fn write_manifest_error(
        &self,
        lease: &ManifestLease,
        manifest_url: &str,
        part_index: u32,
        message: &str,
    ) -> StorageResult<SubmitFileRecord> {
        let oo = json!({
            "resourceType": "OperationOutcome",
            "issue": [{
                "severity": "error",
                "code": "processing",
                "diagnostics": message
            }]
        })
        .to_string();
        let key = submit_artifact_key(
            &lease.tenant,
            &lease.submission_id,
            &lease.manifest_id,
            "error",
            Some("OperationOutcome"),
            part_index,
            lease.fencing_token,
        );
        let part = self.write_part(&key, std::slice::from_ref(&oo)).await?;
        Ok(SubmitFileRecord {
            manifest_url: Some(manifest_url.to_string()),
            file_type: "error".to_string(),
            resource_type: Some("OperationOutcome".to_string()),
            part_index,
            file_path: key.resource_type,
            line_count: part.0,
            byte_count: part.1,
            count_severity: Some(json!({"error": 1})),
        })
    }

    /// Writes NDJSON `lines` to a new output-store part, returning `(line_count, byte_count)`.
    async fn write_part(&self, key: &ExportPartKey, lines: &[String]) -> StorageResult<(u64, u64)> {
        let mut writer = self.output.open_writer(key).await?;
        for line in lines {
            writer
                .write_line(line)
                .await
                .map_err(artifact_write_error)?;
        }
        let finalized = self.output.finalize_part(key, writer).await?;
        Ok((finalized.line_count, finalized.size_bytes))
    }

    /// Publishes all collected finalized artifacts with the live lease.
    ///
    /// The keeper owns the heartbeat until publication has returned, then is
    /// dropped before any deferred indexing. A publication already committed
    /// by this same generation is quiet and does not trigger reindexing.
    async fn publish_collected_artifacts(
        &self,
        lease: &ManifestLease,
        keeper: LeaseKeeper,
        files: Vec<SubmitFileRecord>,
        terminal: ManifestPublicationStatus,
        index_pending: Option<&[String]>,
    ) -> StorageResult<bool> {
        let outcome = self
            .jobs
            .publish_manifest_artifacts(lease, &files, terminal, index_pending)
            .await;
        drop(keeper);
        match outcome {
            Ok(ManifestPublicationResult::Published) => Ok(true),
            Ok(ManifestPublicationResult::AlreadyPublished) => Ok(false),
            Err(LeaseError::Storage(e)) => Err(e),
            Err(LeaseError::LeaseLost { .. }) => {
                warn_lease_lost(lease, "publishing the manifest's terminal state");
                Ok(false)
            }
        }
    }

    /// Rebuilds search indexes for the manifest's resource types after
    /// deferred ingestion. Fire-and-forget: only publication storage errors
    /// may affect the run.
    async fn reindex_deferred(
        &self,
        lease: &ManifestLease,
        output_files: &[RemoteFile],
        sync: &IngestSyncReport,
    ) {
        let Some(scope) = deferred_reindex_scope(self.defer_indexing, output_files, sync) else {
            return;
        };
        let types = scope.types();
        if sync.indexed_during_ingest && scope.is_empty() {
            tracing::info!(
                submission = %lease.submission_id,
                manifest = %lease.manifest_id,
                "bulk-submit indexed every resource during ingest; no deferred reindex needed"
            );
            return;
        }
        match (&self.reindex_hook, types.is_empty()) {
            (Some(hook), false) => {
                // The publication already recorded that the rebuild is owed: a
                // crash from here to its end leaves the marker, and startup
                // re-fires it.
                // Indexed during ingest: only what the sink rejected is
                // missing, and the sink names each resource — rebuilding
                // their whole types would re-walk millions of rows for a
                // handful of documents (#939).
                if let DeferredReindexScope::Resources(resources) = scope {
                    let context = DeferredReindexContext {
                        submission_id: Some(lease.submission_id.to_string()),
                        manifest_id: Some(lease.manifest_id.clone()),
                        ingested_since: None,
                        resumed: None,
                    };
                    tracing::info!(
                        submission = %lease.submission_id,
                        manifest = %lease.manifest_id,
                        resources = resources.len(),
                        types = ?types,
                        "bulk fast-load: rebuilding search index entries for the resources \
                         the index rejected during ingest"
                    );
                    hook.reindex_resources_with_context(&lease.tenant, resources, context)
                        .await;
                    return;
                }
                // The manifest row's registration time bounds every
                // `last_updated` the manifest stamped (#945 L3); without it
                // the rebuild walks the types whole, as it always did.
                let added_at = match self
                    .jobs
                    .get_manifest(&lease.tenant, &lease.submission_id, &lease.manifest_id)
                    .await
                {
                    Ok(Some(manifest)) => Some(manifest.added_at),
                    Ok(None) => None,
                    Err(e) => {
                        tracing::warn!(
                            submission = %lease.submission_id,
                            manifest = %lease.manifest_id,
                            error = %e,
                            "could not read the manifest's registration time; the search-index rebuild walks its types whole"
                        );
                        None
                    }
                };
                fire_deferred_reindex(
                    self.jobs.as_ref(),
                    hook.as_ref(),
                    &lease.tenant,
                    &lease.submission_id,
                    &lease.manifest_id,
                    types,
                    added_at,
                    self.reindex_scoping,
                    None,
                )
                .await;
            }
            _ if sync.indexed_during_ingest => {
                tracing::warn!(
                    submission = %lease.submission_id,
                    manifest = %lease.manifest_id,
                    types = ?types,
                    "bulk-submit: the search index rejected resources during ingest and no \
                     reindex hook is wired — run $reindex for these types to make them searchable"
                );
            }
            _ => {
                tracing::warn!(
                    submission = %lease.submission_id,
                    manifest = %lease.manifest_id,
                    "bulk fast-load ingested without indexing and no reindex hook is wired — run $reindex to make the data searchable"
                );
            }
        }
    }
}

impl<Js, Fetcher, Os> DefaultSubmitWorker<Js, Fetcher, Os>
where
    Js: BulkSubmitJobStore + ?Sized + 'static,
    Fetcher: SubmitInputFetcher + ?Sized + 'static,
    Os: ExportOutputStore + ?Sized + 'static,
{
    /// Runs admitted output files in independent Tokio tasks.
    ///
    /// This is opt-in because spawning requires owned, `'static` services.
    /// Callers that wrap borrowed services can keep using the inline scheduler.
    /// A configured file concurrency of one also remains inline.
    pub fn with_independent_file_tasks(mut self) -> Self {
        self.owned_file_executor = Some(Arc::new(OwnedFileServices {
            jobs: Arc::clone(&self.jobs),
            fetcher: Arc::clone(&self.fetcher),
            output: Arc::clone(&self.output),
        }));
        self
    }
}

async fn report_file_phase<Js: BulkSubmitJobStore + ?Sized>(
    jobs: &Js,
    lease: &ManifestLease,
    phase: ManifestPhase,
    files_done: u64,
    files_total: u64,
) {
    if let Err(e) = jobs
        .update_manifest_phase(lease, phase, files_done, files_total)
        .await
    {
        tracing::debug!(
            submission = %lease.submission_id,
            manifest = %lease.manifest_id,
            %phase,
            error = %e,
            "could not record bulk-submit pre-ingest phase"
        );
    }
}

async fn write_file_error<Os: ExportOutputStore + ?Sized>(
    output: &Os,
    lease: &ManifestLease,
    manifest_url: &str,
    part_index: u32,
    message: &str,
) -> StorageResult<SubmitFileRecord> {
    let outcome = json!({
        "resourceType": "OperationOutcome",
        "issue": [{
            "severity": "error",
            "code": "processing",
            "diagnostics": message
        }]
    })
    .to_string();
    let key = submit_artifact_key(
        &lease.tenant,
        &lease.submission_id,
        &lease.manifest_id,
        "error",
        Some("OperationOutcome"),
        part_index,
        lease.fencing_token,
    );
    let mut writer = output.open_writer(&key).await?;
    writer
        .write_line(&outcome)
        .await
        .map_err(artifact_write_error)?;
    let finalized = output.finalize_part(&key, writer).await?;
    Ok(SubmitFileRecord {
        manifest_url: Some(manifest_url.to_string()),
        file_type: "error".to_string(),
        resource_type: Some("OperationOutcome".to_string()),
        part_index,
        file_path: key.resource_type,
        line_count: finalized.line_count,
        byte_count: finalized.size_bytes,
        count_severity: Some(json!({"error": 1})),
    })
}

async fn renew_file_lease<Js: BulkSubmitJobStore + ?Sized>(
    jobs: &Js,
    lease: &ManifestLease,
    control: &LeaseControl,
) -> bool {
    match tokio::time::timeout(lease.lease_duration, jobs.heartbeat(lease)).await {
        Ok(Ok(expiry)) => {
            control.note_renewed(expiry);
            true
        }
        Ok(Err(LeaseError::LeaseLost { .. })) => {
            warn_lease_lost(lease, "renewing before a WAL checkpoint");
            control.declare_lost();
            false
        }
        Ok(Err(LeaseError::Storage(e))) => {
            tracing::warn!(
                submission = %lease.submission_id,
                manifest = %lease.manifest_id,
                error = %e,
                "bulk-submit could not renew the lease before a WAL checkpoint; the keeper keeps renewing"
            );
            true
        }
        Err(_elapsed) => {
            tracing::warn!(
                submission = %lease.submission_id,
                manifest = %lease.manifest_id,
                waited_ms = u64::try_from(lease.lease_duration.as_millis()).unwrap_or(u64::MAX),
                "bulk-submit lease renewal before a WAL checkpoint timed out; the keeper keeps renewing"
            );
            true
        }
    }
}

/// Longest declared `type` quoted back in a refusal: the value is the
/// provider's, and the error artifact and the log need only enough to find it.
const MAX_QUOTED_TYPE_CHARS: usize = 64;

/// Why an output file is refused before it is fetched, or `None` when it may
/// be ingested: the `type` the manifest declares for it must be, exactly, a
/// resource type of the submission's FHIR version. Every entry of the file
/// must carry that type, so an unknown one would otherwise be stored as a
/// resource type of its own. A file that declares no type is refused too: a
/// Bulk Data manifest requires one, and the ingest would otherwise read the
/// file as the abstract type `Resource` and store entries that name it.
fn refused_file_type(file: &RemoteFile, fhir_version: FhirVersion) -> Option<String> {
    let Some(declared) = file.resource_type.as_deref() else {
        return Some(format!(
            "it declares no type; an output file must declare a FHIR {fhir_version} resource type"
        ));
    };
    if crate::search::ResourceTypeScope::version(fhir_version).contains(declared) {
        return None;
    }
    let mut quoted: String = declared.chars().take(MAX_QUOTED_TYPE_CHARS).collect();
    if quoted.len() < declared.len() {
        quoted.push('…');
    }
    Some(format!(
        "its type {quoted:?} is not a FHIR {fhir_version} resource type"
    ))
}

/// Processes one output file. Inline futures and independent tasks both use
/// this function so fetch, receipt, checkpoint, and fencing behavior cannot
/// drift between schedulers.
async fn process_output_file<Js, Fetcher, Os>(
    jobs: &Js,
    fetcher: &Fetcher,
    output: &Os,
    context: BorrowedFileContext<'_>,
) -> StorageResult<()>
where
    Js: BulkSubmitJobStore + ?Sized,
    Fetcher: SubmitInputFetcher + ?Sized,
    Os: ExportOutputStore + ?Sized,
{
    let run = context.run;
    if run.lease_control.should_stop() {
        return Ok(());
    }
    let resource_type = context
        .file
        .resource_type
        .clone()
        .unwrap_or_else(|| "Resource".into());
    let nth = run.opened.fetch_add(1, Ordering::Relaxed) + 1;
    report_file_phase(
        jobs,
        &run.lease,
        ManifestPhase::Downloading,
        nth,
        run.file_count,
    )
    .await;
    if run.completed_files.contains(&context.file.url) {
        tracing::info!(
            submission = %run.lease.submission_id,
            manifest = %run.lease.manifest_id,
            url = %redact_url(&context.file.url),
            "bulk-submit skips an output file an earlier run of this manifest walked to its end"
        );
        return Ok(());
    }
    if let Some(reason) = refused_file_type(context.file, run.fhir_version) {
        let url = redact_url(&context.file.url);
        tracing::warn!(
            submission = %run.lease.submission_id,
            manifest = %run.lease.manifest_id,
            url = %url,
            %reason,
            "bulk-submit refuses an output file without fetching it; the manifest will fail"
        );
        let file_error = write_file_error(
            output,
            &run.lease,
            &run.manifest_url,
            context.error_part_index,
            &format!("refused file {url}: {reason}"),
        )
        .await?;
        push_failure(&run.file_failures, url, reason);
        run.error_records.lock().await.push(file_error);
        run.failed.fetch_add(1, Ordering::Relaxed);
        run.file_level_failed.fetch_add(1, Ordering::Relaxed);
        if let Err(e) = jobs.add_manifest_progress(&run.lease, 0, 1, 0).await {
            return fenced_write_outcome(&run.lease_control, e);
        }
        return Ok(());
    }
    if let Some(reason) = run
        .deadline
        .refusal()
        .or_else(|| run.fetch_budget.refusal())
    {
        let url = redact_url(&context.file.url);
        tracing::debug!(
            submission = %run.lease.submission_id,
            manifest = %run.lease.manifest_id,
            url = %url,
            %reason,
            "bulk-submit does not fetch an input file; the manifest will fail"
        );
        let file_error = write_file_error(
            output,
            &run.lease,
            &run.manifest_url,
            context.error_part_index,
            &format!("skipped file {url}: {reason}"),
        )
        .await?;
        push_failure(&run.file_failures, url, reason);
        run.error_records.lock().await.push(file_error);
        run.failed.fetch_add(1, Ordering::Relaxed);
        run.file_level_failed.fetch_add(1, Ordering::Relaxed);
        if let Err(e) = jobs.add_manifest_progress(&run.lease, 0, 1, 0).await {
            return fenced_write_outcome(&run.lease_control, e);
        }
        return Ok(());
    }
    let fetch_started = tokio::time::Instant::now();
    let (opened, queued) = tokio::select! {
        biased;
        message = run.deadline.reached() => {
            (
                Err(StorageError::BulkSubmit(BulkSubmitError::InputStream {
                    message,
                    source: None,
                })),
                Duration::ZERO,
            )
        }
        opened = fetcher.open_file_stream_timed(
            run.lease.tenant.tenant_id(),
            run.owner_subject.as_deref(),
            &context.file.url,
            &run.request_headers,
            run.requires_access_token,
            &run.oauth_metadata_urls,
            run.encryption_key.as_ref(),
        ) => opened,
    };
    let (inner, file_bytes_total) = match opened {
        Ok(stream) => stream,
        Err(e) => {
            run.fetch_budget
                .charge(fetch_started.elapsed().saturating_sub(queued));
            let cause = error_chain(&e);
            let url = redact_url(&context.file.url);
            tracing::warn!(
                submission = %run.lease.submission_id,
                manifest = %run.lease.manifest_id,
                url = %url,
                error = %cause,
                "bulk-submit could not open an input file; the manifest will fail"
            );
            let file_error = write_file_error(
                output,
                &run.lease,
                &run.manifest_url,
                context.error_part_index,
                &format!("failed to fetch file {url}: {cause}"),
            )
            .await?;
            push_failure(&run.file_failures, url, cause);
            run.error_records.lock().await.push(file_error);
            run.failed.fetch_add(1, Ordering::Relaxed);
            run.file_level_failed.fetch_add(1, Ordering::Relaxed);
            if let Err(e) = jobs.add_manifest_progress(&run.lease, 0, 1, 0).await {
                return fenced_write_outcome(&run.lease_control, e);
            }
            return Ok(());
        }
    };
    if !run.presized {
        match file_bytes_total {
            Some(len) if run.totals_known.load(Ordering::Relaxed) => {
                run.progress.total.fetch_add(len, Ordering::Relaxed);
            }
            Some(_) => {}
            None => {
                run.totals_known.store(false, Ordering::Relaxed);
                run.progress.total.store(0, Ordering::Relaxed);
            }
        }
    }
    let stream: Box<dyn tokio::io::AsyncBufRead + Send + Unpin> = Box::new(CountingReader {
        inner: run.deadline.bound(inner),
        consumed: Arc::clone(&run.progress.consumed),
    });
    let resume_after_line = run
        .resume_lines
        .get(&context.file.url)
        .copied()
        .unwrap_or(0);
    if resume_after_line > 0 {
        tracing::info!(
            submission = %run.lease.submission_id,
            manifest = %run.lease.manifest_id,
            url = %redact_url(&context.file.url),
            resume_after_line,
            "bulk-submit resumes an output file past the lines an earlier run of this manifest committed"
        );
    }
    let file_options = run
        .options
        .clone()
        .with_file_url(&context.file.url)
        .with_resume_after_line(resume_after_line);
    match jobs
        .process_ndjson_stream(
            &run.lease.tenant,
            &run.lease.submission_id,
            &run.lease.manifest_id,
            &resource_type,
            stream,
            &file_options,
        )
        .await
    {
        Ok(result) => {
            run.failed
                .fetch_add(result.counts.error_count(), Ordering::Relaxed);
            if result.unbatched_errors > 0
                && let Err(e) = jobs
                    .add_manifest_progress(
                        &run.lease,
                        0,
                        result.unbatched_errors,
                        result.unbatched_errors,
                    )
                    .await
            {
                return fenced_write_outcome(&run.lease_control, e);
            }
            // An aborted stream (cancelled, shut down, or over its error
            // budget) stopped short of the end: the next run walks it again.
            if !result.aborted
                && let Err(e) = jobs
                    .record_output_file_done(&run.lease, &context.file.url)
                    .await
            {
                return fenced_write_outcome(&run.lease_control, e);
            }
        }
        Err(e) => {
            // A write failure is not a failed fetch (#3572).
            if matches!(
                e,
                StorageError::BulkSubmit(BulkSubmitError::InputStream { .. })
            ) {
                run.fetch_budget
                    .charge(fetch_started.elapsed().saturating_sub(queued));
            }
            let detail = error_chain(&e);
            let cause = ingest_failure_cause(&e, &detail);
            let url = redact_url(&context.file.url);
            tracing::warn!(
                submission = %run.lease.submission_id,
                manifest = %run.lease.manifest_id,
                url = %url,
                error = %detail,
                "bulk-submit input file failed part-way; its committed batches stay, the rest of the file was not ingested and the manifest will fail"
            );
            let file_error = write_file_error(
                output,
                &run.lease,
                &run.manifest_url,
                context.error_part_index,
                &format!("failed to ingest file {url}: {cause}"),
            )
            .await?;
            push_failure(&run.file_failures, url, cause);
            run.error_records.lock().await.push(file_error);
            run.failed.fetch_add(1, Ordering::Relaxed);
            run.file_level_failed.fetch_add(1, Ordering::Relaxed);
            if let Err(e) = jobs.add_manifest_progress(&run.lease, 0, 1, 0).await {
                return fenced_write_outcome(&run.lease_control, e);
            }
        }
    }

    if !run.lease_control.should_stop()
        && !renew_file_lease(jobs, &run.lease, &run.lease_control).await
    {
        return Ok(());
    }
    jobs.checkpoint_after_file().await;
    let total = run.progress.total.load(Ordering::Relaxed);
    if total > 0 {
        let _ = jobs
            .update_manifest_bytes(
                &run.lease,
                run.progress.consumed.load(Ordering::Relaxed),
                total,
            )
            .await;
    }
    Ok(())
}

enum IndependentStop {
    Cancelled,
    LeaseLost,
    Failed(StorageError),
    Panicked(String),
}

/// How the ingest of a manifest's `output` and `deleted` files ended, when no
/// storage error ended it.
enum IngestFilesOutcome {
    /// Every file was consumed. `failed` counts the failed entries,
    /// `file_level_failures` the share of them that are whole files, and
    /// `records` holds the artifacts written so far.
    Completed {
        failed: u64,
        file_level_failures: u64,
        records: Vec<SubmitFileRecord>,
    },
    /// The run was told to stop; the caller winds the manifest down.
    Cancelled,
    /// The lease was lost during the named step.
    LeaseLost(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IndependentCompletion {
    Completed,
    Cancelled,
    LeaseLost,
}

struct IndependentFileTasks {
    tasks: Option<tokio::task::JoinSet<StorageResult<()>>>,
    cancel: CancelToken,
}

impl IndependentFileTasks {
    fn new(cancel: CancelToken) -> Self {
        Self {
            tasks: Some(tokio::task::JoinSet::new()),
            cancel,
        }
    }

    fn tasks(&mut self) -> &mut tokio::task::JoinSet<StorageResult<()>> {
        self.tasks.as_mut().expect("task set is armed")
    }

    fn disarm(mut self) {
        let tasks = self.tasks.take().expect("task set is armed");
        debug_assert!(tasks.is_empty());
    }
}

impl Drop for IndependentFileTasks {
    fn drop(&mut self) {
        if let Some(tasks) = self.tasks.as_mut() {
            self.cancel.cancel();
            tasks.abort_all();
        }
    }
}

fn observe_independent_stop(
    control: &LeaseControl,
    stop: &mut Option<IndependentStop>,
    force_cleanup: &mut bool,
    lease_escalation_logged: &mut bool,
) {
    let cancelled = control.cancelled();
    let lease_lost = control.lease_lost();
    if stop.is_none() {
        if cancelled {
            *stop = Some(IndependentStop::Cancelled);
        } else if lease_lost {
            *stop = Some(IndependentStop::LeaseLost);
            *force_cleanup = true;
        }
    }
    if lease_lost && matches!(stop, Some(IndependentStop::Cancelled)) {
        if !*lease_escalation_logged {
            tracing::warn!(
                "bulk-submit independent file drain lost its lease after cancellation; forcing cleanup"
            );
            *lease_escalation_logged = true;
        }
        *force_cleanup = true;
    }
}

fn process_independent_join(
    joined: Result<StorageResult<()>, tokio::task::JoinError>,
    control: &LeaseControl,
    stop: &mut Option<IndependentStop>,
    force_cleanup: &mut bool,
    lease_escalation_logged: &mut bool,
) {
    // External causes always outrank the child result observed at this same
    // boundary. A later child failure can still escalate a cooperative abort.
    observe_independent_stop(control, stop, force_cleanup, lease_escalation_logged);
    match joined {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            if stop.is_none() {
                *stop = Some(IndependentStop::Failed(error));
            } else if matches!(stop, Some(IndependentStop::Cancelled)) {
                tracing::warn!(
                    error = %error,
                    "bulk-submit independent child failed while cancellation was draining; forcing cleanup"
                );
            }
            *force_cleanup = true;
        }
        Err(error) if *force_cleanup && error.is_cancelled() => {
            // Expected result of our own abort_all; the captured cause stays
            // authoritative and cleanup joins do not create a new one.
        }
        Err(error) => {
            let child_failure = error.to_string();
            if stop.is_none() {
                *stop = Some(IndependentStop::Panicked(child_failure));
            } else if matches!(stop, Some(IndependentStop::Cancelled)) {
                tracing::warn!(
                    error = %child_failure,
                    "bulk-submit independent child failed while cancellation was draining; forcing cleanup"
                );
            }
            *force_cleanup = true;
        }
    }
}

fn drain_ready_independent_joins(
    tasks: &mut IndependentFileTasks,
    active: &mut usize,
    control: &LeaseControl,
    stop: &mut Option<IndependentStop>,
    force_cleanup: &mut bool,
    lease_escalation_logged: &mut bool,
) {
    while let Some(joined) = tasks.tasks().try_join_next() {
        *active = active
            .checked_sub(1)
            .expect("a ready independent task must be active");
        process_independent_join(
            joined,
            control,
            stop,
            force_cleanup,
            lease_escalation_logged,
        );
    }
}

async fn run_independent_file_tasks(
    executor: Arc<dyn OwnedFileExecutor>,
    files: Vec<RemoteFile>,
    run: Arc<OwnedFileRunContext>,
    concurrency: usize,
) -> StorageResult<IndependentCompletion> {
    use tokio::time::MissedTickBehavior;

    let mut files = files.into_iter().enumerate();
    let control = &run.lease_control;
    let mut tasks = IndependentFileTasks::new(control.cancel.clone());
    let concurrency = concurrency.max(1);
    let mut active = 0_usize;
    let mut exhausted = false;
    let mut stop: Option<IndependentStop> = None;
    let mut force_cleanup = false;
    let mut abort_requested = false;
    let mut lease_escalation_logged = false;
    let mut interval = tokio::time::interval(Duration::from_millis(50));
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        observe_independent_stop(
            control,
            &mut stop,
            &mut force_cleanup,
            &mut lease_escalation_logged,
        );
        // A successful completion must not refill its slot while another
        // already-completed child is carrying a fatal result.
        drain_ready_independent_joins(
            &mut tasks,
            &mut active,
            control,
            &mut stop,
            &mut force_cleanup,
            &mut lease_escalation_logged,
        );
        observe_independent_stop(
            control,
            &mut stop,
            &mut force_cleanup,
            &mut lease_escalation_logged,
        );

        if force_cleanup && !abort_requested {
            control.cancel.cancel();
            tasks.tasks().abort_all();
            abort_requested = true;
        }

        if stop.is_none() && active < concurrency && !exhausted {
            match files.next() {
                Some((input_index, file)) => {
                    let context = OwnedFileContext::new(Arc::clone(&run), file, input_index);
                    let executor = Arc::clone(&executor);
                    tasks
                        .tasks()
                        .spawn(async move { executor.process(context).await });
                    active += 1;
                    continue;
                }
                None => exhausted = true,
            }
        }

        if active == 0 {
            break;
        }
        let joined = tokio::select! {
            biased;
            _ = interval.tick() => None,
            _ = control.lost(), if !force_cleanup => None,
            joined = tasks.tasks().join_next() => joined,
        };
        if let Some(joined) = joined {
            active -= 1;
            process_independent_join(
                joined,
                control,
                &mut stop,
                &mut force_cleanup,
                &mut lease_escalation_logged,
            );
        }
    }

    tasks.disarm();
    match stop {
        None => Ok(IndependentCompletion::Completed),
        Some(IndependentStop::Cancelled) => Ok(IndependentCompletion::Cancelled),
        Some(IndependentStop::LeaseLost) => Ok(IndependentCompletion::LeaseLost),
        Some(IndependentStop::Failed(error)) => Err(error),
        Some(IndependentStop::Panicked(error)) => Err(internal_error(format!(
            "independent bulk-submit file task failed: {error}"
        ))),
    }
}

/// Resolves what a failed fenced write means for the file being ingested.
///
/// A storage error aborts the whole job, as it always has. A lost lease is not
/// an error at all: the manifest belongs to someone else now, so the keeper is
/// told, which stops the sibling files too, and this one ends quietly (#969).
fn fenced_write_outcome(control: &LeaseControl, e: LeaseError) -> StorageResult<()> {
    match e {
        LeaseError::Storage(e) => Err(e),
        LeaseError::LeaseLost { .. } => {
            control.declare_lost();
            Ok(())
        }
    }
}

/// Which resource types a finished manifest still owes a search reindex, or
/// `None` when it owes none at all.
///
/// With index-during-ingest (#1127) the sink already wrote every batch, so
/// only the types a secondary rejected are rebuilt — possibly none. Otherwise
/// deferred indexing (#903) rebuilds every type the manifest ingested, and a
/// deployment that indexes inline owes nothing.
fn deferred_reindex_types(
    defer_indexing: bool,
    output_files: &[RemoteFile],
    sync: &IngestSyncReport,
) -> Option<Vec<String>> {
    let mut types: Vec<String> = if sync.indexed_during_ingest && !sync.earlier_run_undrained {
        sync.rejected_types.clone()
    } else if defer_indexing || sync.earlier_run_undrained {
        output_files
            .iter()
            .filter_map(|file| file.resource_type.clone())
            .collect()
    } else {
        return None;
    };
    types.sort();
    types.dedup();
    Some(types)
}

/// What the deferred reindex after a manifest rebuilds (#939).
#[derive(Debug, Clone, PartialEq, Eq)]
enum DeferredReindexScope {
    /// Whole resource types.
    Types(Vec<String>),
    /// Named resources: the ones an ingest-time sink could not index.
    Resources(Vec<crate::search::ResourceRef>),
}

impl DeferredReindexScope {
    fn is_empty(&self) -> bool {
        match self {
            Self::Types(types) => types.is_empty(),
            Self::Resources(resources) => resources.is_empty(),
        }
    }

    /// The distinct types covered, sorted.
    fn types(&self) -> Vec<String> {
        match self {
            Self::Types(types) => types.clone(),
            Self::Resources(resources) => resources
                .iter()
                .map(|resource| resource.resource_type.clone())
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect(),
        }
    }
}

/// Like [`deferred_reindex_types`], but an ingest-time sink that named the
/// resources it rejected gets exactly those back (#939): an index that
/// rejected 3,372 Provenance must not cost a walk over 11.5 M rows of their
/// types. A sink that only knew the types (an older report) keeps them.
fn deferred_reindex_scope(
    defer_indexing: bool,
    output_files: &[RemoteFile],
    sync: &IngestSyncReport,
) -> Option<DeferredReindexScope> {
    let types = deferred_reindex_types(defer_indexing, output_files, sync)?;
    if sync.indexed_during_ingest && !sync.earlier_run_undrained && !sync.rejected.is_empty() {
        let mut resources = sync.rejected.clone();
        resources.sort();
        resources.dedup();
        return Some(DeferredReindexScope::Resources(resources));
    }
    Some(DeferredReindexScope::Types(types))
}

/// The cause a submitter is given for a file whose ingest failed part-way: the
/// fixed [`StorageError::client_text`] for a backend or transaction fault,
/// whose detail stays in the log, and `chain` (the error with its sources,
/// URLs redacted) for anything else, which is about the submitted file.
fn ingest_failure_cause(error: &StorageError, chain: &str) -> String {
    match error {
        StorageError::Backend(_) | StorageError::Transaction(_) => {
            redact_urls_in(&error.client_text())
        }
        _ => chain.to_string(),
    }
}

/// Records one input file that could not be ingested to its end.
fn push_failure(failures: &std::sync::Mutex<Vec<(String, String)>>, url: String, cause: String) {
    failures
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push((url, cause));
}

/// How many input files a manifest lists, `output` and `deleted` together.
fn input_file_count(manifest: &crate::core::bulk_submit_input::RemoteManifest) -> usize {
    manifest.output.len() + manifest.deleted.len()
}

/// The terminal error message for a manifest whose input files did not all
/// ingest, or `None` when every file did (#1127).
///
/// Names the first failed file (already redacted) and its cause, so the
/// manifest's status carries the reason without opening the error artifacts,
/// which list every file.
fn manifest_failure_message(failures: &[(String, String)], file_count: usize) -> Option<String> {
    let (url, cause) = failures.first()?;
    let more = match failures.len() {
        1 => String::new(),
        n => format!(" (and {} more)", n - 1),
    };
    Some(format!(
        "{} of {file_count} input file(s) could not be ingested completely; the import is \
         partial. First: {url}: {cause}{more}",
        failures.len()
    ))
}

fn internal_error(message: impl Into<String>) -> StorageError {
    StorageError::Backend(crate::error::BackendError::Internal {
        backend_name: "bulk-submit".to_string(),
        message: message.into(),
        source: None,
    })
}

/// Maps a failure writing bytes into an output-store part.
fn artifact_write_error(e: std::io::Error) -> StorageError {
    StorageError::Backend(crate::error::BackendError::Internal {
        backend_name: "bulk-submit-output".to_string(),
        message: format!("write artifact: {e}"),
        source: None,
    })
}

/// Extension naming the input line an error receipt is for (#2184): the
/// manifest output file (query string redacted) and its 1-based line.
const BULK_SUBMIT_INPUT_EXTENSION_URL: &str =
    "https://helios.software/StructureDefinition/bulk-submit-input";

/// Redacts each receipt's input file URL once per run of receipts from the
/// same file, rather than once per receipt: pages are in file order, so a
/// manifest of thousands of failing lines redacts a handful of URLs.
#[derive(Default)]
struct RedactedFileUrl {
    raw: String,
    redacted: String,
}

impl RedactedFileUrl {
    fn get(&mut self, file_url: &str) -> &str {
        if self.raw != file_url {
            self.raw = file_url.to_string();
            self.redacted = redact_url(file_url);
        }
        &self.redacted
    }
}

/// Appends the [`BULK_SUBMIT_INPUT_EXTENSION_URL`] extension to an error
/// receipt, after any extension the stored outcome already carries.
///
/// A receipt without a stored identity, or with the empty file URL that rows
/// persisted before #457 kept, is left unattributed: a line number alone is
/// ambiguous across a manifest's files, and FHIR forbids an empty `valueUrl`.
fn with_input_attribution(
    mut outcome: Value,
    identity: Option<&crate::core::bulk_submit::EntryResultCursor>,
    redacted: &mut RedactedFileUrl,
) -> Value {
    let Some(identity) = identity.filter(|identity| !identity.file_url.is_empty()) else {
        return outcome;
    };
    let Some(object) = outcome.as_object_mut() else {
        return outcome;
    };
    let attribution = json!({
        "url": BULK_SUBMIT_INPUT_EXTENSION_URL,
        "extension": [
            {"url": "file", "valueUrl": redacted.get(&identity.file_url)},
            {"url": "line", "valuePositiveInt": identity.line_number}
        ]
    });
    match object.get_mut("extension") {
        Some(Value::Array(extensions)) => extensions.push(attribution),
        _ => {
            object.insert("extension".to_string(), json!([attribution]));
        }
    }
    outcome
}

/// Builds a fallback OperationOutcome when an entry result lacks one.
fn default_error_outcome(entry: &crate::core::bulk_submit::BulkEntryResult) -> Value {
    json!({
        "resourceType": "OperationOutcome",
        "issue": [{
            "severity": "error",
            "code": "processing",
            "diagnostics": format!(
                "{} error on {} line {}",
                entry.outcome, entry.resource_type, entry.line_number
            )
        }]
    })
}

/// Tallies issue severities from an OperationOutcome into `acc` (for `countSeverity`).
fn tally_severity(oo: &Value, acc: &mut std::collections::BTreeMap<String, u64>) {
    if let Some(issues) = oo.get("issue").and_then(|v| v.as_array()) {
        for issue in issues {
            let sev = issue
                .get("severity")
                .and_then(|v| v.as_str())
                .unwrap_or("error");
            *acc.entry(sev.to_string()).or_insert(0) += 1;
        }
    } else {
        *acc.entry("error".to_string()).or_insert(0) += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #2184: a receipt is attributed only when its identity names a file; the
    /// empty file URL rows persisted before #457 kept would be an invalid
    /// empty `valueUrl`. The redaction cache follows a change of file.
    #[test]
    fn input_attribution_skips_an_empty_file_url_and_tracks_file_changes() {
        let outcome = json!({"resourceType": "OperationOutcome", "issue": []});
        let identity = |file_url: &str, line_number| crate::core::bulk_submit::EntryResultCursor {
            file_url: file_url.to_string(),
            line_number,
        };
        let mut redacted = RedactedFileUrl::default();
        for unattributed in [None, Some(identity("", 3))] {
            assert_eq!(
                with_input_attribution(outcome.clone(), unattributed.as_ref(), &mut redacted),
                outcome
            );
        }
        let files: Vec<Value> = [
            identity("https://p/a.ndjson?sig=s3cret", 1),
            identity("https://p/a.ndjson?sig=s3cret", 2),
            identity("https://p/b.ndjson", 1),
        ]
        .iter()
        .map(|id| {
            let attributed = with_input_attribution(outcome.clone(), Some(id), &mut redacted);
            attributed["extension"][0]["extension"].clone()
        })
        .collect();
        assert_eq!(
            files,
            vec![
                json!([{"url": "file", "valueUrl": "https://p/a.ndjson?[redacted]"}, {"url": "line", "valuePositiveInt": 1}]),
                json!([{"url": "file", "valueUrl": "https://p/a.ndjson?[redacted]"}, {"url": "line", "valuePositiveInt": 2}]),
                json!([{"url": "file", "valueUrl": "https://p/b.ndjson"}, {"url": "line", "valuePositiveInt": 1}]),
            ]
        );
    }

    #[test]
    fn manifest_views_debug_redact_headers_keys_and_urls() {
        let headers = vec![("Authorization".to_string(), "Bearer hdr-s3cret".to_string())];
        let key = json!({"kty": "oct", "k": "jwe-s3cret"});
        let view = ManifestWorkerView {
            manifest_id: "manifest-1".to_string(),
            manifest_url: Some("https://provider.example/m.json?sig=url-s3cret".to_string()),
            fhir_base_url: None,
            output_format: None,
            file_request_headers: headers.clone(),
            oauth_metadata_urls: Vec::new(),
            file_encryption_key: Some(key.clone()),
            import_directives: Vec::new(),
            metadata: Vec::new(),
            last_processed_line: 0,
            file_resume_lines: vec![("https://p.example/a.ndjson?sig=res-s3cret".to_string(), 3)],
            completed_output_files: vec!["https://p.example/b.ndjson?sig=done-s3cret".to_string()],
            fhir_version: FhirVersion::default(),
            owner_subject: Some("client-a".to_string()),
            fetch_secrets_error: None,
        };
        let params = ManifestFetchParams {
            file_request_headers: &headers,
            file_encryption_key: Some(&key),
            ..Default::default()
        };
        for out in [format!("{view:?}"), format!("{params:?}")] {
            for secret in [
                "hdr-s3cret",
                "jwe-s3cret",
                "url-s3cret",
                "res-s3cret",
                "done-s3cret",
            ] {
                assert!(!out.contains(secret), "{secret} leaked: {out}");
            }
            assert!(out.contains("Authorization"), "{out}");
        }
        assert!(format!("{view:?}").contains("manifest-1"));
    }
    use crate::backends::local_fs::LocalFsOutputStore;
    use crate::backends::sqlite::SqliteBackend;
    use crate::core::ManifestStatus;
    use crate::core::bulk_submit::{
        BulkEntryResult, BulkSubmitProvider, EntryResultContinuation, EntryResultCursor,
        NdjsonEntry, PagedEntryResult, SubmissionManifest,
    };
    use crate::core::bulk_submit_input::{RemoteFile, RemoteManifest, submission_output_job_id};
    use crate::core::storage::ResourceStorage;
    use crate::tenant::{TenantContext, TenantId, TenantPermissions};
    use rusqlite::params;
    use std::time::Duration as StdDuration;

    mod scripted_pages {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/bulk_submit/scripted_pages.rs"
        ));
    }

    #[tokio::test]
    async fn artifact_consumer_reads_beyond_an_empty_page_with_continuation() {
        use tokio::io::AsyncReadExt;
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let output = Arc::new(LocalFsOutputStore::new(
            tmp.path().to_path_buf(),
            "http://localhost",
        ));
        let tenant = tenant();
        let sub = SubmissionId::generate("scripted-artifacts");
        backend
            .create_submission(&tenant, &sub, None)
            .await
            .unwrap();
        backend
            .add_manifest(&tenant, &sub, Some("http://provider/m.json"), None)
            .await
            .unwrap();
        let lease = backend
            .claim_next_manifest(&WorkerId::new("scripted"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .unwrap();
        let worker = DefaultSubmitWorker::new(
            backend.clone(),
            patient_fetcher(""),
            output.clone(),
            WorkerId::new("scripted"),
        );
        let (pages, calls) = scripted_pages::pages();
        let spool_dir = tempfile::tempdir().unwrap();
        let spool_path = spool_dir.path().to_path_buf();
        let records = worker
            .write_result_artifact_pages(
                ReceiptSpools::in_dir(spool_dir),
                &lease,
                "http://provider/m.json",
                0,
                &[],
                pages,
            )
            .await
            .unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert!(
            !spool_path.exists(),
            "receipt spools must not outlive the run that built them"
        );
        assert_eq!(records.len(), 1);
        backend
            .publish_manifest_artifacts(
                &lease,
                &records,
                crate::core::bulk_submit_publication::ManifestPublicationStatus::Completed,
            )
            .await
            .unwrap();
        let rows = backend.list_submit_files(&tenant, &sub).await.unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.line_count, 3);
        let key = ExportPartKey {
            tenant_id: tenant.tenant_id().as_str().to_string(),
            job_id: submission_output_job_id(&sub),
            resource_type: row.file_path.clone(),
            file_type: row.file_type.clone(),
            part_index: row.part_index,
            fencing_token: row.fencing_token,
        };
        let mut reader = output.open_reader(&key).await.unwrap();
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(row.byte_count, bytes.len() as u64);
        let references: Vec<Value> = std::str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            references,
            vec![
                json!({"reference":"Patient/after-empty"}),
                json!({"reference":"Patient/after-empty"}),
                json!({"reference":"Patient/exclusive-late"}),
            ]
        );
    }

    /// The consumer has to reach the spool between pages instead of passing the
    /// whole traversal into memory first: the second fetch fails unless the first
    /// page's oversized row has already put a full writer buffer's worth of bytes
    /// on disk. The previous in-memory construction spooled nothing at all.
    #[tokio::test]
    async fn receipts_reach_the_spool_before_the_next_page_is_fetched() {
        use tokio::io::AsyncReadExt;

        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let tenant = tenant();
        let sub = SubmissionId::generate("lazy-receipts");
        backend
            .create_submission(&tenant, &sub, None)
            .await
            .unwrap();
        backend
            .add_manifest(&tenant, &sub, Some("http://provider/lazy.json"), None)
            .await
            .unwrap();
        let lease = backend
            .claim_next_manifest(&WorkerId::new("lazy-receipts"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .unwrap();
        let output = Arc::new(LocalFsOutputStore::new(
            tmp.path().to_path_buf(),
            "http://localhost",
        ));
        let worker = DefaultSubmitWorker::new(
            backend.clone(),
            patient_fetcher(""),
            output.clone(),
            WorkerId::new("lazy-receipts"),
        );

        let oversized_id = "p".repeat(3 * SPOOL_BUFFER_BYTES + 4096);
        let oversized = json!({"reference": format!("Patient/{oversized_id}")}).to_string();
        let after = json!({"reference": "Patient/after-oversized"}).to_string();
        let spool_dir = tempfile::tempdir().unwrap();
        let spool_path = spool_dir.path().to_path_buf();
        // Both `BufWriter` and Tokio's file staging can retain a full buffer.
        // File::write_all may return while its blocking write is still pending,
        // so a row just larger than one buffer need not be visible on disk yet.
        // This row exceeds both buffers by more than another full buffer: at
        // least that much must have finished writing before the next fetch.
        // The tail and newline can still be buffered. Requiring the whole row
        // or flushing per page would change the production buffering to suit
        // the test.
        let expected_on_disk = SPOOL_BUFFER_BYTES as u64;
        let spooled_id = oversized_id.clone();
        let directory = spool_path.clone();
        let mut script = std::collections::VecDeque::from([
            (
                None,
                EntryResultPage {
                    entries: vec![PagedEntryResult {
                        result: BulkEntryResult::success(1, "Patient", spooled_id, true),
                        stored_identity: None,
                    }],
                    next: Some(EntryResultContinuation::Offset(1)),
                },
            ),
            (
                Some(EntryResultContinuation::Offset(1)),
                EntryResultPage {
                    entries: vec![PagedEntryResult {
                        result: BulkEntryResult::success(2, "Patient", "after-oversized", true),
                        stored_identity: None,
                    }],
                    next: None,
                },
            ),
        ]);
        let pages = entry_result_pages(move |continuation| {
            let (expected, page) = script.pop_front().expect("must not fetch after EOF");
            assert_eq!(continuation, expected, "the opaque token is passed back");
            let result: StorageResult<EntryResultPage> = match continuation {
                // Nothing can be on disk before the first page is handed over.
                None => Ok(page),
                // A continuation means a previous page was consumed, and its
                // receipts have to be on disk by now.
                Some(_) => {
                    // `fs::metadata` on the path, not `DirEntry::metadata`: on
                    // Windows the listing's size can lag a file still open for
                    // writing and read 0 despite the bytes being on disk.
                    let spooled: u64 = std::fs::read_dir(&directory)
                        .expect("the spool directory exists while receipts are building")
                        .map(|entry| std::fs::metadata(entry.unwrap().path()).unwrap().len())
                        .sum();
                    if spooled < expected_on_disk {
                        Err(internal_error(format!(
                            "the first page must be spooled before the second is fetched: \
                             {spooled} bytes on disk, expected at least {expected_on_disk}"
                        )))
                    } else {
                        Ok(page)
                    }
                }
            };
            std::future::ready(result)
        });

        let records = worker
            .write_result_artifact_pages(
                ReceiptSpools::in_dir(spool_dir),
                &lease,
                "http://provider/lazy.json",
                0,
                &[],
                pages,
            )
            .await
            .unwrap();
        assert!(
            !spool_path.exists(),
            "receipt spools must not outlive the run that built them"
        );
        assert_eq!(records.len(), 1);
        let record = &records[0];
        assert_eq!(
            (
                record.file_type.as_str(),
                record.resource_type.as_deref(),
                record.part_index
            ),
            ("output", Some("Patient"), 0)
        );
        assert_eq!(record.line_count, 2);
        assert_eq!(
            record.byte_count,
            (oversized.len() + after.len() + 2) as u64
        );

        let key = ExportPartKey {
            tenant_id: tenant.tenant_id().as_str().to_string(),
            job_id: submission_output_job_id(&sub),
            resource_type: record.file_path.clone(),
            file_type: record.file_type.clone(),
            part_index: record.part_index,
            fencing_token: lease.fencing_token,
        };
        let mut reader = output.open_reader(&key).await.unwrap();
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes.len() as u64, record.byte_count);
        assert_eq!(bytes, format!("{oversized}\n{after}\n").into_bytes());
    }

    /// One mixed run over two pages: both sort orders, every outcome that emits
    /// no receipt, a stored OperationOutcome, a fallback one, and the summary
    /// for failures the ingestion engine never persisted.
    #[tokio::test]
    async fn mixed_outcomes_publish_exact_parts_and_one_summary_error() {
        use tokio::io::AsyncReadExt;

        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let tenant = tenant();
        let sub = SubmissionId::generate("mixed-receipts");
        backend
            .create_submission(&tenant, &sub, None)
            .await
            .unwrap();
        backend
            .add_manifest(&tenant, &sub, Some("http://provider/mixed.json"), None)
            .await
            .unwrap();
        let lease = backend
            .claim_next_manifest(&WorkerId::new("mixed-receipts"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .unwrap();
        let output = Arc::new(LocalFsOutputStore::new(
            tmp.path().to_path_buf(),
            "http://localhost",
        ));
        let worker = DefaultSubmitWorker::new(
            backend.clone(),
            patient_fetcher(""),
            output.clone(),
            WorkerId::new("mixed-receipts"),
        );

        let stored = json!({
            "resourceType": "OperationOutcome",
            "issue": [{
                "severity": "warning",
                "code": "informational",
                "diagnostics": "stored outcome"
            }],
            "extension": [{"url": "https://example.org/unrelated", "valueString": "kept"}]
        });
        let legacy = json!({
            "resourceType": "OperationOutcome",
            "issue": [{
                "severity": "error",
                "code": "exception",
                "diagnostics": "legacy receipt without stored identity"
            }]
        });
        let fallback = BulkEntryResult {
            line_number: 5,
            resource_type: "Observation".to_string(),
            resource_id: None,
            created: false,
            unchanged: false,
            outcome: BulkEntryOutcome::ValidationError,
            operation_outcome: None,
        };
        let without_id = BulkEntryResult {
            line_number: 4,
            resource_type: "Patient".to_string(),
            resource_id: None,
            created: false,
            unchanged: false,
            outcome: BulkEntryOutcome::Success,
            operation_outcome: None,
        };
        let mut script = std::collections::VecDeque::from([
            (
                None,
                EntryResultPage {
                    entries: vec![
                        PagedEntryResult {
                            result: BulkEntryResult::success(1, "Patient", "kept", true),
                            stored_identity: None,
                        },
                        PagedEntryResult {
                            result: BulkEntryResult::success(2, "Observation", "obs", true),
                            stored_identity: None,
                        },
                        PagedEntryResult {
                            result: BulkEntryResult::skipped(3, "Patient", "duplicate"),
                            stored_identity: None,
                        },
                        PagedEntryResult {
                            result: without_id,
                            stored_identity: None,
                        },
                        PagedEntryResult {
                            result: fallback,
                            stored_identity: Some(EntryResultCursor {
                                file_url: "https://provider/Observation.ndjson?X-Amz-Signature=abc"
                                    .to_string(),
                                line_number: 5,
                            }),
                        },
                    ],
                    next: Some(EntryResultContinuation::Offset(1)),
                },
            ),
            (
                Some(EntryResultContinuation::Offset(1)),
                EntryResultPage {
                    entries: vec![
                        PagedEntryResult {
                            result: BulkEntryResult::processing_error(6, "Patient", stored.clone()),
                            stored_identity: Some(EntryResultCursor {
                                file_url: "https://provider/Patient.ndjson".to_string(),
                                line_number: 6,
                            }),
                        },
                        PagedEntryResult {
                            result: BulkEntryResult::processing_error(7, "Patient", legacy.clone()),
                            stored_identity: None,
                        },
                    ],
                    next: None,
                },
            ),
        ]);
        let pages = entry_result_pages(move |continuation| {
            let (expected, page) = script.pop_front().expect("must not fetch after EOF");
            assert_eq!(continuation, expected, "the opaque token is passed back");
            std::future::ready(Ok(page))
        });

        let spool_dir = tempfile::tempdir().unwrap();
        let spool_path = spool_dir.path().to_path_buf();
        // Two stored errors are recorded, three parse failures are not.
        let records = worker
            .write_result_artifact_pages(
                ReceiptSpools::in_dir(spool_dir),
                &lease,
                "http://provider/mixed.json",
                5,
                &[],
                pages,
            )
            .await
            .unwrap();
        assert!(!spool_path.exists());
        assert_eq!(
            records.len(),
            3,
            "Observation, Patient and the aggregated error"
        );

        // Alphabetical types, dense part index: Observation is part 0 even
        // though Patient's receipt was stored first.
        let expected_outputs = [
            (0, "Observation", "{\"reference\":\"Observation/obs\"}"),
            (1, "Patient", "{\"reference\":\"Patient/kept\"}"),
        ];
        for (index, resource_type, row) in expected_outputs {
            let record = &records[index];
            assert_eq!(record.file_type, "output");
            assert_eq!(record.resource_type.as_deref(), Some(resource_type));
            assert_eq!(record.part_index, index as u32);
            assert_eq!(record.count_severity, None);
            assert_eq!(record.line_count, 1);
            assert_eq!(record.byte_count, (row.len() + 1) as u64);
            let expected_key = submit_artifact_key(
                &tenant,
                &sub,
                &lease.manifest_id,
                "output",
                Some(resource_type),
                index as u32,
                lease.fencing_token,
            );
            assert_eq!(record.file_path, expected_key.resource_type);
            let key = ExportPartKey {
                tenant_id: tenant.tenant_id().as_str().to_string(),
                job_id: submission_output_job_id(&sub),
                resource_type: record.file_path.clone(),
                file_type: record.file_type.clone(),
                part_index: record.part_index,
                fencing_token: lease.fencing_token,
            };
            let mut reader = output.open_reader(&key).await.unwrap();
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes).await.unwrap();
            assert_eq!(bytes.len() as u64, record.byte_count);
            assert_eq!(bytes, format!("{row}\n").into_bytes());
        }

        let error = &records[2];
        assert_eq!(
            (
                error.file_type.as_str(),
                error.resource_type.as_deref(),
                error.part_index
            ),
            ("error", Some("OperationOutcome"), 0)
        );
        assert_eq!(error.line_count, 4);
        assert_eq!(
            error.count_severity,
            Some(json!({"error": 3, "warning": 1}))
        );
        let expected_key = submit_artifact_key(
            &tenant,
            &sub,
            &lease.manifest_id,
            "error",
            Some("OperationOutcome"),
            0,
            lease.fencing_token,
        );
        assert_eq!(error.file_path, expected_key.resource_type);
        let key = ExportPartKey {
            tenant_id: tenant.tenant_id().as_str().to_string(),
            job_id: submission_output_job_id(&sub),
            resource_type: error.file_path.clone(),
            file_type: error.file_type.clone(),
            part_index: error.part_index,
            fencing_token: lease.fencing_token,
        };
        let mut reader = output.open_reader(&key).await.unwrap();
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes.len() as u64, error.byte_count);
        let rows: Vec<Value> = std::str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let attribution = |file: &str, line: u64| {
            json!({
                "url": "https://helios.software/StructureDefinition/bulk-submit-input",
                "extension": [
                    {"url": "file", "valueUrl": file},
                    {"url": "line", "valuePositiveInt": line}
                ]
            })
        };
        let mut stored_with_attribution = stored;
        stored_with_attribution["extension"]
            .as_array_mut()
            .unwrap()
            .push(attribution("https://provider/Patient.ndjson", 6));
        assert_eq!(
            rows,
            vec![
                json!({"resourceType": "OperationOutcome", "issue": [{
                    "severity": "error",
                    "code": "processing",
                    "diagnostics": "validation-error error on Observation line 5"
                }],
                "extension": [
                    attribution("https://provider/Observation.ndjson?[redacted]", 5)
                ]}),
                stored_with_attribution,
                legacy,
                json!({"resourceType": "OperationOutcome", "issue": [{
                    "severity": "error",
                    "code": "processing",
                    "diagnostics": "2 submitted resource(s) could not be parsed or did not match the declared resource type"
                }]}),
            ]
        );
    }

    /// A manifest whose origin accepts the request and never answers fails
    /// within the fetch budget instead of holding the worker.
    #[tokio::test]
    async fn a_stalled_manifest_fetch_fails_within_its_budget() {
        struct StalledFetcher;

        #[async_trait]
        impl SubmitInputFetcher for StalledFetcher {
            async fn fetch_manifest(
                &self,
                _tenant: &crate::tenant::TenantId,
                _owner: Option<&str>,
                _url: &str,
                _headers: &[(String, String)],
                _oauth: &[String],
                _encryption_key: Option<&Value>,
            ) -> StorageResult<RemoteManifest> {
                std::future::pending().await
            }

            async fn open_file_stream(
                &self,
                _tenant: &crate::tenant::TenantId,
                _owner: Option<&str>,
                _url: &str,
                _headers: &[(String, String)],
                _requires_access_token: bool,
                _oauth: &[String],
                _encryption_key: Option<&Value>,
            ) -> StorageResult<(Box<dyn tokio::io::AsyncBufRead + Send + Unpin>, Option<u64>)>
            {
                unreachable!("no file is opened when the manifest never arrives")
            }

            async fn file_size(
                &self,
                _tenant: &crate::tenant::TenantId,
                _owner: Option<&str>,
                _url: &str,
                _headers: &[(String, String)],
                _requires_access_token: bool,
                _oauth: &[String],
            ) -> StorageResult<Option<u64>> {
                unreachable!("no file is sized when the manifest never arrives")
            }
        }

        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let tenant = tenant();
        let sub = SubmissionId::generate("stalled-fetch");
        backend
            .create_submission(&tenant, &sub, None)
            .await
            .unwrap();
        backend
            .add_manifest(&tenant, &sub, Some("http://provider/stalled.json"), None)
            .await
            .unwrap();
        let lease = backend
            .claim_next_manifest(&WorkerId::new("stalled-fetch"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .unwrap();
        let worker = DefaultSubmitWorker::new(
            backend.clone(),
            Arc::new(StalledFetcher),
            Arc::new(LocalFsOutputStore::new(
                tmp.path().to_path_buf(),
                "http://localhost",
            )),
            WorkerId::new("stalled-fetch"),
        )
        .with_manifest_fetch_timeout(StdDuration::from_secs(1));

        let started = std::time::Instant::now();
        tokio::time::timeout(StdDuration::from_secs(30), worker.run_job(lease))
            .await
            .expect("the run is bounded by the fetch budget, not by this test")
            .unwrap();
        assert!(started.elapsed() < StdDuration::from_secs(20));

        let manifests = backend.list_manifests(&tenant, &sub).await.unwrap();
        assert_eq!(manifests[0].status, ManifestStatus::Failed);
        let message: Option<String> = backend
            .get_connection()
            .unwrap()
            .query_row(
                "SELECT publication_error_message FROM bulk_manifests
                 WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3",
                params![
                    tenant.tenant_id().as_str(),
                    sub.submitter,
                    sub.submission_id
                ],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            message.as_deref().unwrap_or("").contains("exceeded"),
            "{message:?}"
        );
    }

    #[test]
    fn the_failed_fetch_budget_refuses_files_once_failed_opens_have_used_it() {
        let budget = FailedFetchBudget::new(StdDuration::from_secs(30));
        assert_eq!(budget.refusal(), None);
        assert_eq!(budget.skipped_note(), None);

        budget.charge(StdDuration::from_secs(29));
        assert_eq!(budget.refusal(), None);

        budget.charge(StdDuration::from_secs(1));
        let reason = budget.refusal().expect("the budget is spent");
        assert!(
            reason.contains("HFS_BULK_SUBMIT_FAILED_FETCH_BUDGET"),
            "{reason}"
        );
        assert!(budget.refusal().is_some());
        let note = budget.skipped_note().expect("two files were refused");
        assert!(note.starts_with("2 file(s) were not fetched"), "{note}");

        budget.charge(StdDuration::MAX);
        assert!(budget.refusal().is_some());
    }

    /// #3066: a manifest listing many input files that each take a while to
    /// fail holds the worker for the failed-fetch budget, not for the number
    /// of files times the time each one takes.
    #[tokio::test]
    async fn slow_failing_files_hold_a_worker_for_the_budget_not_per_file() {
        const OUTPUT_FILES: usize = 40;
        const DELETED_FILES: usize = 2;
        const OPEN_TAKES: StdDuration = StdDuration::from_millis(400);

        struct SlowFailingFiles {
            opened: std::sync::Mutex<Vec<String>>,
        }

        #[async_trait]
        impl SubmitInputFetcher for SlowFailingFiles {
            async fn fetch_manifest(
                &self,
                _tenant: &crate::tenant::TenantId,
                _owner: Option<&str>,
                _url: &str,
                _headers: &[(String, String)],
                _oauth: &[String],
                _encryption_key: Option<&Value>,
            ) -> StorageResult<RemoteManifest> {
                let files = |kind: &str, count: usize, resource_type: Option<&str>| {
                    (0..count)
                        .map(|i| RemoteFile {
                            resource_type: resource_type.map(str::to_string),
                            url: format!("http://provider/{kind}-{i}.ndjson"),
                            count: None,
                        })
                        .collect::<Vec<_>>()
                };
                Ok(RemoteManifest {
                    requires_access_token: false,
                    output: files("output", OUTPUT_FILES, Some("Patient")),
                    deleted: files("deleted", DELETED_FILES, None),
                })
            }

            async fn open_file_stream(
                &self,
                _tenant: &crate::tenant::TenantId,
                _owner: Option<&str>,
                url: &str,
                _headers: &[(String, String)],
                _requires_access_token: bool,
                _oauth: &[String],
                _encryption_key: Option<&Value>,
            ) -> StorageResult<(Box<dyn tokio::io::AsyncBufRead + Send + Unpin>, Option<u64>)>
            {
                self.opened.lock().unwrap().push(url.to_string());
                tokio::time::sleep(OPEN_TAKES).await;
                Err(StorageError::BulkSubmit(BulkSubmitError::InputStream {
                    message: "file fetch exceeded its budget".to_string(),
                    source: None,
                }))
            }

            async fn file_size(
                &self,
                _tenant: &crate::tenant::TenantId,
                _owner: Option<&str>,
                _url: &str,
                _headers: &[(String, String)],
                _requires_access_token: bool,
                _oauth: &[String],
            ) -> StorageResult<Option<u64>> {
                Ok(None)
            }
        }

        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let tenant = tenant();
        let sub = SubmissionId::generate("failed-fetch-budget");
        backend
            .create_submission(&tenant, &sub, None)
            .await
            .unwrap();
        backend
            .add_manifest(&tenant, &sub, Some("http://provider/slow.json"), None)
            .await
            .unwrap();
        let lease = backend
            .claim_next_manifest(
                &WorkerId::new("failed-fetch-budget"),
                StdDuration::from_secs(60),
            )
            .await
            .unwrap()
            .unwrap();
        let fetcher = Arc::new(SlowFailingFiles {
            opened: std::sync::Mutex::new(Vec::new()),
        });
        let worker = DefaultSubmitWorker::new(
            backend.clone(),
            fetcher.clone(),
            Arc::new(LocalFsOutputStore::new(
                tmp.path().to_path_buf(),
                "http://localhost",
            )),
            WorkerId::new("failed-fetch-budget"),
        )
        .with_failed_fetch_budget(StdDuration::from_secs(1));

        let started = std::time::Instant::now();
        worker.run_job(lease).await.unwrap();
        let elapsed = started.elapsed();

        let opened = fetcher.opened.lock().unwrap().clone();
        assert_eq!(
            opened,
            [
                "http://provider/output-0.ndjson",
                "http://provider/output-1.ndjson",
                "http://provider/output-2.ndjson",
            ],
            "three 400 ms failures use the 1 s budget; no later file is fetched"
        );
        assert!(
            elapsed < OPEN_TAKES * (OUTPUT_FILES as u32) / 2,
            "the run took {elapsed:?}"
        );

        let manifests = backend.list_manifests(&tenant, &sub).await.unwrap();
        assert_eq!(manifests[0].status, ManifestStatus::Failed);
        let message: Option<String> = backend
            .get_connection()
            .unwrap()
            .query_row(
                "SELECT publication_error_message FROM bulk_manifests
                 WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3",
                params![
                    tenant.tenant_id().as_str(),
                    sub.submitter,
                    sub.submission_id
                ],
                |row| row.get(0),
            )
            .unwrap();
        let message = message.unwrap_or_default();
        assert!(
            message.contains(&format!(
                "{} of {} input file(s)",
                OUTPUT_FILES + DELETED_FILES,
                OUTPUT_FILES + DELETED_FILES
            )),
            "{message}"
        );
        assert!(
            message.contains(&format!(
                "{} file(s) were not fetched",
                OUTPUT_FILES + DELETED_FILES - 3
            )) && message.contains("HFS_BULK_SUBMIT_FAILED_FETCH_BUDGET"),
            "{message}"
        );
    }

    /// Serves a fixed manifest and counts every request for one of its files.
    struct CountingFetcher {
        manifest: RemoteManifest,
        files: std::collections::HashMap<String, Vec<u8>>,
        opens: AtomicU64,
        size_probes: AtomicU64,
    }

    #[async_trait]
    impl SubmitInputFetcher for CountingFetcher {
        async fn fetch_manifest(
            &self,
            _tenant: &crate::tenant::TenantId,
            _owner: Option<&str>,
            _url: &str,
            _headers: &[(String, String)],
            _oauth: &[String],
            _encryption_key: Option<&Value>,
        ) -> StorageResult<RemoteManifest> {
            Ok(self.manifest.clone())
        }

        async fn open_file_stream(
            &self,
            _tenant: &crate::tenant::TenantId,
            _owner: Option<&str>,
            url: &str,
            _headers: &[(String, String)],
            _requires_access_token: bool,
            _oauth: &[String],
            _encryption_key: Option<&Value>,
        ) -> StorageResult<(Box<dyn tokio::io::AsyncBufRead + Send + Unpin>, Option<u64>)> {
            self.opens.fetch_add(1, Ordering::Relaxed);
            let data = self.files.get(url).cloned().unwrap_or_default();
            Ok((
                Box::new(tokio::io::BufReader::new(std::io::Cursor::new(data))),
                None,
            ))
        }

        async fn file_size(
            &self,
            _tenant: &crate::tenant::TenantId,
            _owner: Option<&str>,
            _url: &str,
            _headers: &[(String, String)],
            _requires_access_token: bool,
            _oauth: &[String],
        ) -> StorageResult<Option<u64>> {
            self.size_probes.fetch_add(1, Ordering::Relaxed);
            Ok(None)
        }
    }

    /// A manifest of `output_files` Patient files and `deleted_files` empty
    /// `deleted` files, run by a worker allowing `max_manifest_files`.
    async fn run_manifest_against_the_file_cap(
        output_files: usize,
        deleted_files: usize,
        max_manifest_files: u64,
    ) -> (
        Arc<SqliteBackend>,
        tempfile::TempDir,
        TenantContext,
        SubmissionId,
        Arc<CountingFetcher>,
    ) {
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let tenant = tenant();
        let sub = SubmissionId::generate("manifest-file-cap");
        backend
            .create_submission(&tenant, &sub, None)
            .await
            .unwrap();
        backend
            .add_manifest(&tenant, &sub, Some("http://provider/many.json"), None)
            .await
            .unwrap();
        let lease = backend
            .claim_next_manifest(
                &WorkerId::new("manifest-file-cap"),
                StdDuration::from_secs(60),
            )
            .await
            .unwrap()
            .unwrap();
        let output = stalling_files("output", output_files, Some("Patient"));
        let files = output
            .iter()
            .enumerate()
            .map(|(i, file)| {
                (
                    file.url.clone(),
                    patient_lines(&format!("cap-{i}"), 1).into_bytes(),
                )
            })
            .collect();
        let fetcher = Arc::new(CountingFetcher {
            manifest: RemoteManifest {
                requires_access_token: false,
                output,
                deleted: stalling_files("deleted", deleted_files, None),
            },
            files,
            opens: AtomicU64::new(0),
            size_probes: AtomicU64::new(0),
        });
        let worker = DefaultSubmitWorker::new(
            backend.clone(),
            fetcher.clone(),
            Arc::new(LocalFsOutputStore::new(
                tmp.path().to_path_buf(),
                "http://localhost",
            )),
            WorkerId::new("manifest-file-cap"),
        )
        .with_max_manifest_files(max_manifest_files);
        worker.run_job(lease).await.unwrap();
        (backend, tmp, tenant, sub, fetcher)
    }

    /// #3570: a manifest listing more `output` and `deleted` files than
    /// `HFS_BULK_SUBMIT_MAX_MANIFEST_FILES` allows fails with one error naming
    /// the setting, and none of its files is sized or fetched.
    #[tokio::test]
    async fn a_manifest_listing_more_files_than_the_cap_fails_with_one_error() {
        let (backend, tmp, tenant, sub, fetcher) = run_manifest_against_the_file_cap(4, 1, 4).await;

        assert_eq!(fetcher.opens.load(Ordering::Relaxed), 0);
        assert_eq!(fetcher.size_probes.load(Ordering::Relaxed), 0);
        assert_eq!(backend.count(&tenant, Some("Patient")).await.unwrap(), 0);

        let manifests = backend.list_manifests(&tenant, &sub).await.unwrap();
        assert_eq!(manifests[0].status, ManifestStatus::Failed);
        let message: Option<String> = backend
            .get_connection()
            .unwrap()
            .query_row(
                "SELECT publication_error_message FROM bulk_manifests
                 WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3",
                params![
                    tenant.tenant_id().as_str(),
                    sub.submitter,
                    sub.submission_id
                ],
                |row| row.get(0),
            )
            .unwrap();
        let message = message.unwrap_or_default();
        assert!(
            message.contains("manifest lists 5 files")
                && message.contains("HFS_BULK_SUBMIT_MAX_MANIFEST_FILES"),
            "{message}"
        );

        let files = backend.list_submit_files(&tenant, &sub).await.unwrap();
        assert_eq!(files.len(), 1, "one artifact, the error: {files:?}");
        assert_eq!(files[0].file_type, "error");
        let job_id = submission_output_job_id(&sub);
        let lines = read_submit_file_lines(
            tmp.path(),
            tenant.tenant_id().as_str(),
            job_id.as_str(),
            &files[0],
        );
        assert_eq!(lines.len(), 1);
        let oo: Value = serde_json::from_str(&lines[0]).unwrap();
        let diagnostics = oo["issue"][0]["diagnostics"].as_str().unwrap();
        assert!(
            diagnostics.contains("HFS_BULK_SUBMIT_MAX_MANIFEST_FILES"),
            "{oo}"
        );
    }

    /// #3570: a manifest listing exactly as many files as the cap allows is
    /// ingested as usual.
    #[tokio::test]
    async fn a_manifest_listing_as_many_files_as_the_cap_is_ingested() {
        let (backend, _tmp, tenant, sub, fetcher) =
            run_manifest_against_the_file_cap(3, 1, 4).await;

        assert_eq!(fetcher.opens.load(Ordering::Relaxed), 4);
        let manifests = backend.list_manifests(&tenant, &sub).await.unwrap();
        assert_eq!(manifests[0].status, ManifestStatus::Completed);
        assert_eq!(backend.count(&tenant, Some("Patient")).await.unwrap(), 3);
        let files = backend.list_submit_files(&tenant, &sub).await.unwrap();
        assert!(
            files.iter().all(|f| f.file_type != "error"),
            "no error artifact: {files:?}"
        );
    }

    /// #3796: the time a failed open spent queued for memory that other
    /// submissions hold is not charged to the failed-fetch budget, so the
    /// files after it are still fetched.
    #[tokio::test]
    async fn time_queued_behind_other_submissions_is_not_charged_to_the_failed_fetch_budget() {
        const OUTPUT_FILES: usize = 5;
        const DELETED_FILES: usize = 1;
        const QUEUED: StdDuration = StdDuration::from_millis(300);

        struct QueuedThenFailing {
            opened: std::sync::Mutex<Vec<String>>,
        }

        #[async_trait]
        impl SubmitInputFetcher for QueuedThenFailing {
            async fn fetch_manifest(
                &self,
                _tenant: &crate::tenant::TenantId,
                _owner: Option<&str>,
                _url: &str,
                _headers: &[(String, String)],
                _oauth: &[String],
                _encryption_key: Option<&Value>,
            ) -> StorageResult<RemoteManifest> {
                let files = |kind: &str, count: usize, resource_type: Option<&str>| {
                    (0..count)
                        .map(|i| RemoteFile {
                            resource_type: resource_type.map(str::to_string),
                            url: format!("http://provider/{kind}-{i}.ndjson"),
                            count: None,
                        })
                        .collect::<Vec<_>>()
                };
                Ok(RemoteManifest {
                    requires_access_token: false,
                    output: files("output", OUTPUT_FILES, Some("Patient")),
                    deleted: files("deleted", DELETED_FILES, None),
                })
            }

            async fn open_file_stream(
                &self,
                _tenant: &crate::tenant::TenantId,
                _owner: Option<&str>,
                url: &str,
                _headers: &[(String, String)],
                _requires_access_token: bool,
                _oauth: &[String],
                _encryption_key: Option<&Value>,
            ) -> StorageResult<(Box<dyn tokio::io::AsyncBufRead + Send + Unpin>, Option<u64>)>
            {
                self.opened.lock().unwrap().push(url.to_string());
                Err(StorageError::BulkSubmit(BulkSubmitError::InputStream {
                    message: "waited for memory that other encrypted files hold".to_string(),
                    source: None,
                }))
            }

            async fn open_file_stream_timed(
                &self,
                tenant: &crate::tenant::TenantId,
                _owner: Option<&str>,
                url: &str,
                headers: &[(String, String)],
                requires_access_token: bool,
                oauth: &[String],
                encryption_key: Option<&Value>,
            ) -> (
                StorageResult<crate::core::bulk_submit_input::OpenedFile>,
                StdDuration,
            ) {
                tokio::time::sleep(QUEUED).await;
                let opened = self
                    .open_file_stream(
                        tenant,
                        _owner,
                        url,
                        headers,
                        requires_access_token,
                        oauth,
                        encryption_key,
                    )
                    .await;
                (opened, QUEUED)
            }
        }

        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let tenant = tenant();
        let sub = SubmissionId::generate("queued-not-charged");
        backend
            .create_submission(&tenant, &sub, None)
            .await
            .unwrap();
        backend
            .add_manifest(&tenant, &sub, Some("http://provider/queued.json"), None)
            .await
            .unwrap();
        let lease = backend
            .claim_next_manifest(
                &WorkerId::new("queued-not-charged"),
                StdDuration::from_secs(60),
            )
            .await
            .unwrap()
            .unwrap();
        let fetcher = Arc::new(QueuedThenFailing {
            opened: std::sync::Mutex::new(Vec::new()),
        });
        let worker = DefaultSubmitWorker::new(
            backend.clone(),
            fetcher.clone(),
            Arc::new(LocalFsOutputStore::new(
                tmp.path().to_path_buf(),
                "http://localhost",
            )),
            WorkerId::new("queued-not-charged"),
        )
        .with_failed_fetch_budget(StdDuration::from_secs(1));

        worker.run_job(lease).await.unwrap();

        assert_eq!(
            fetcher.opened.lock().unwrap().len(),
            OUTPUT_FILES + DELETED_FILES,
            "six opens that each queued 300 ms do not use the 1 s budget"
        );
        let manifests = backend.list_manifests(&tenant, &sub).await.unwrap();
        assert_eq!(manifests[0].status, ManifestStatus::Failed);
        let message: Option<String> = backend
            .get_connection()
            .unwrap()
            .query_row(
                "SELECT publication_error_message FROM bulk_manifests
                 WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3",
                params![
                    tenant.tenant_id().as_str(),
                    sub.submitter,
                    sub.submission_id
                ],
                |row| row.get(0),
            )
            .unwrap();
        let message = message.unwrap_or_default();
        assert!(!message.contains("were not fetched"), "{message}");
    }

    /// The tail of a [`StallingFetcher`] stream: nothing arrives for a while,
    /// then the stream ends, in a read error or at a clean end of file.
    struct StallThenEnd {
        stall: std::pin::Pin<Box<tokio::time::Sleep>>,
        stalled: bool,
        fail: bool,
    }

    impl tokio::io::AsyncRead for StallThenEnd {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            _buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            if !self.stalled {
                std::task::ready!(self.stall.as_mut().poll(cx));
                self.stalled = true;
            }
            std::task::Poll::Ready(if self.fail {
                Err(std::io::Error::other("connection reset"))
            } else {
                Ok(())
            })
        }
    }

    /// A file store whose files all open at once and then stall before they
    /// end: in a read error when `fail` is set, at their end of file otherwise.
    struct StallingFetcher {
        manifest: RemoteManifest,
        files: std::collections::HashMap<String, Vec<u8>>,
        stall: StdDuration,
        fail: bool,
        opened: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait]
    impl SubmitInputFetcher for StallingFetcher {
        async fn fetch_manifest(
            &self,
            _tenant: &crate::tenant::TenantId,
            _owner: Option<&str>,
            _url: &str,
            _headers: &[(String, String)],
            _oauth: &[String],
            _encryption_key: Option<&Value>,
        ) -> StorageResult<RemoteManifest> {
            Ok(self.manifest.clone())
        }

        async fn open_file_stream(
            &self,
            _tenant: &crate::tenant::TenantId,
            _owner: Option<&str>,
            url: &str,
            _headers: &[(String, String)],
            _requires_access_token: bool,
            _oauth: &[String],
            _encryption_key: Option<&Value>,
        ) -> StorageResult<(Box<dyn tokio::io::AsyncBufRead + Send + Unpin>, Option<u64>)> {
            use tokio::io::AsyncReadExt;
            self.opened.lock().unwrap().push(url.to_string());
            let data = self.files.get(url).cloned().unwrap_or_default();
            Ok((
                Box::new(tokio::io::BufReader::new(std::io::Cursor::new(data).chain(
                    StallThenEnd {
                        stall: Box::pin(tokio::time::sleep(self.stall)),
                        stalled: false,
                        fail: self.fail,
                    },
                ))),
                None,
            ))
        }
    }

    fn stalling_files(kind: &str, count: usize, resource_type: Option<&str>) -> Vec<RemoteFile> {
        (0..count)
            .map(|i| RemoteFile {
                resource_type: resource_type.map(str::to_string),
                url: format!("http://provider/{kind}-{i}.ndjson"),
                count: None,
            })
            .collect()
    }

    /// #3572: a manifest listing many input files that open and then fail
    /// mid-stream holds the worker for the failed-fetch budget, not for the
    /// number of files times the time each one takes. The `deleted` files are
    /// charged like the `output` ones.
    #[tokio::test]
    async fn files_that_fail_after_opening_hold_a_worker_for_the_budget_not_per_file() {
        const STREAM_TAKES: StdDuration = StdDuration::from_millis(400);

        for (output_files, deleted_files) in [(40_usize, 2_usize), (0, 40)] {
            let backend = Arc::new(SqliteBackend::in_memory().unwrap());
            backend.init_schema().unwrap();
            let tmp = tempfile::tempdir().unwrap();
            let tenant = tenant();
            let sub = SubmissionId::generate("failed-stream-budget");
            backend
                .create_submission(&tenant, &sub, None)
                .await
                .unwrap();
            backend
                .add_manifest(&tenant, &sub, Some("http://provider/stalling.json"), None)
                .await
                .unwrap();
            let lease = backend
                .claim_next_manifest(
                    &WorkerId::new("failed-stream-budget"),
                    StdDuration::from_secs(60),
                )
                .await
                .unwrap()
                .unwrap();
            let fetcher = Arc::new(StallingFetcher {
                manifest: RemoteManifest {
                    requires_access_token: false,
                    output: stalling_files("output", output_files, Some("Patient")),
                    deleted: stalling_files("deleted", deleted_files, None),
                },
                files: std::collections::HashMap::new(),
                stall: STREAM_TAKES,
                fail: true,
                opened: std::sync::Mutex::new(Vec::new()),
            });
            let worker = DefaultSubmitWorker::new(
                backend.clone(),
                fetcher.clone(),
                Arc::new(LocalFsOutputStore::new(
                    tmp.path().to_path_buf(),
                    "http://localhost",
                )),
                WorkerId::new("failed-stream-budget"),
            )
            .with_failed_fetch_budget(StdDuration::from_secs(1));

            let started = std::time::Instant::now();
            worker.run_job(lease).await.unwrap();
            let elapsed = started.elapsed();

            let total = output_files + deleted_files;
            let opened = fetcher.opened.lock().unwrap().len();
            assert!(
                (1..=3).contains(&opened),
                "three 400 ms failures use the 1 s budget; {opened} files were fetched"
            );
            assert!(
                elapsed < STREAM_TAKES * (total as u32) / 2,
                "the run took {elapsed:?}"
            );

            let manifests = backend.list_manifests(&tenant, &sub).await.unwrap();
            assert_eq!(manifests[0].status, ManifestStatus::Failed);
            let message: Option<String> = backend
                .get_connection()
                .unwrap()
                .query_row(
                    "SELECT publication_error_message FROM bulk_manifests
                     WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3",
                    params![
                        tenant.tenant_id().as_str(),
                        sub.submitter,
                        sub.submission_id
                    ],
                    |row| row.get(0),
                )
                .unwrap();
            let message = message.unwrap_or_default();
            assert!(
                message.contains(&format!("{total} of {total} input file(s)")),
                "{message}"
            );
            assert!(message.contains("connection reset"), "{message}");
            assert!(
                message.contains(&format!("{} file(s) were not fetched", total - opened))
                    && message.contains("HFS_BULK_SUBMIT_FAILED_FETCH_BUDGET"),
                "{message}"
            );
        }
    }

    /// #3572: files that are read to their end are never charged, so a
    /// manifest whose files all arrive completes even when they take longer
    /// than the failed-fetch budget between them.
    #[tokio::test]
    async fn files_that_complete_are_never_stopped_by_the_failed_fetch_budget() {
        const OUTPUT_FILES: usize = 4;
        const STREAM_TAKES: StdDuration = StdDuration::from_millis(400);

        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let tenant = tenant();
        let sub = SubmissionId::generate("slow-complete");
        backend
            .create_submission(&tenant, &sub, None)
            .await
            .unwrap();
        backend
            .add_manifest(&tenant, &sub, Some("http://provider/slow.json"), None)
            .await
            .unwrap();
        let lease = backend
            .claim_next_manifest(&WorkerId::new("slow-complete"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .unwrap();
        let output = stalling_files("output", OUTPUT_FILES, Some("Patient"));
        let files = output
            .iter()
            .enumerate()
            .map(|(i, file)| {
                (
                    file.url.clone(),
                    patient_lines(&format!("slow-{i}"), 1).into_bytes(),
                )
            })
            .collect();
        let fetcher = Arc::new(StallingFetcher {
            manifest: RemoteManifest {
                requires_access_token: false,
                output,
                deleted: stalling_files("deleted", 1, None),
            },
            files,
            stall: STREAM_TAKES,
            fail: false,
            opened: std::sync::Mutex::new(Vec::new()),
        });
        let worker = DefaultSubmitWorker::new(
            backend.clone(),
            fetcher.clone(),
            Arc::new(LocalFsOutputStore::new(
                tmp.path().to_path_buf(),
                "http://localhost",
            )),
            WorkerId::new("slow-complete"),
        )
        .with_failed_fetch_budget(StdDuration::from_secs(1));

        let started = std::time::Instant::now();
        worker.run_job(lease).await.unwrap();
        assert!(
            started.elapsed() > StdDuration::from_secs(1),
            "the files took longer than the budget"
        );

        assert_eq!(fetcher.opened.lock().unwrap().len(), OUTPUT_FILES + 1);
        let manifests = backend.list_manifests(&tenant, &sub).await.unwrap();
        assert_eq!(manifests[0].status, ManifestStatus::Completed);
        assert_eq!(
            backend.count(&tenant, Some("Patient")).await.unwrap(),
            OUTPUT_FILES as u64
        );
    }

    #[test]
    fn a_run_without_a_ceiling_is_never_refused_and_one_past_it_always_is() {
        let unset = RunDeadline::starting_now(None);
        assert_eq!(unset.refusal(), None);
        assert_eq!(unset.skipped_note(), None);

        let ahead = RunDeadline::starting_now(Some(StdDuration::from_secs(3600)));
        assert_eq!(ahead.refusal(), None);
        assert_eq!(ahead.skipped_note(), None);

        let unrepresentable = RunDeadline::starting_now(Some(StdDuration::MAX));
        assert_eq!(unrepresentable.refusal(), None);

        let passed = RunDeadline::starting_now(Some(StdDuration::ZERO));
        let reason = passed.refusal().expect("the ceiling has passed");
        assert!(
            reason.contains("HFS_BULK_SUBMIT_MAX_MANIFEST_SECS"),
            "{reason}"
        );
        assert!(passed.refusal().is_some());
        let note = passed.skipped_note().expect("two files were refused");
        assert!(note.starts_with("2 file(s) were not fetched"), "{note}");
        assert!(note.contains("HFS_BULK_SUBMIT_MAX_MANIFEST_SECS"), "{note}");
    }

    /// A body that never ends: one empty line every few milliseconds, which
    /// no idle timeout sees as a stall.
    struct TrickleForever {
        pause: std::pin::Pin<Box<tokio::time::Sleep>>,
    }

    impl tokio::io::AsyncRead for TrickleForever {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::ready!(self.pause.as_mut().poll(cx));
            self.pause
                .as_mut()
                .reset(tokio::time::Instant::now() + StdDuration::from_millis(20));
            buf.put_slice(b"\n");
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// A file store whose every file is a [`TrickleForever`] body.
    struct NeverEndingFetcher {
        manifest: RemoteManifest,
        opened: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait]
    impl SubmitInputFetcher for NeverEndingFetcher {
        async fn fetch_manifest(
            &self,
            _tenant: &crate::tenant::TenantId,
            _owner: Option<&str>,
            _url: &str,
            _headers: &[(String, String)],
            _oauth: &[String],
            _encryption_key: Option<&Value>,
        ) -> StorageResult<RemoteManifest> {
            Ok(self.manifest.clone())
        }

        async fn open_file_stream(
            &self,
            _tenant: &crate::tenant::TenantId,
            _owner: Option<&str>,
            url: &str,
            _headers: &[(String, String)],
            _requires_access_token: bool,
            _oauth: &[String],
            _encryption_key: Option<&Value>,
        ) -> StorageResult<(Box<dyn tokio::io::AsyncBufRead + Send + Unpin>, Option<u64>)> {
            self.opened.lock().unwrap().push(url.to_string());
            Ok((
                Box::new(tokio::io::BufReader::new(TrickleForever {
                    pause: Box::pin(tokio::time::sleep(StdDuration::from_millis(20))),
                })),
                None,
            ))
        }
    }

    /// #3529: a file whose body keeps arriving and never ends is stopped at
    /// the manifest's wall-clock ceiling, whichever of `output` or `deleted`
    /// lists it. The manifest fails with an error naming the setting.
    #[tokio::test]
    async fn a_file_that_never_ends_is_stopped_at_the_manifest_ceiling() {
        for (output_files, deleted_files) in [(1_usize, 0_usize), (0, 1)] {
            let backend = Arc::new(SqliteBackend::in_memory().unwrap());
            backend.init_schema().unwrap();
            let tmp = tempfile::tempdir().unwrap();
            let tenant = tenant();
            let sub = SubmissionId::generate("never-ending-file");
            backend
                .create_submission(&tenant, &sub, None)
                .await
                .unwrap();
            backend
                .add_manifest(&tenant, &sub, Some("http://provider/endless.json"), None)
                .await
                .unwrap();
            let lease = backend
                .claim_next_manifest(
                    &WorkerId::new("never-ending-file"),
                    StdDuration::from_secs(60),
                )
                .await
                .unwrap()
                .unwrap();
            let fetcher = Arc::new(NeverEndingFetcher {
                manifest: RemoteManifest {
                    requires_access_token: false,
                    output: stalling_files("output", output_files, Some("Patient")),
                    deleted: stalling_files("deleted", deleted_files, None),
                },
                opened: std::sync::Mutex::new(Vec::new()),
            });
            let worker = DefaultSubmitWorker::new(
                backend.clone(),
                fetcher.clone(),
                Arc::new(LocalFsOutputStore::new(
                    tmp.path().to_path_buf(),
                    "http://localhost",
                )),
                WorkerId::new("never-ending-file"),
            )
            .with_max_manifest_time(Some(StdDuration::from_millis(300)));

            let started = std::time::Instant::now();
            tokio::time::timeout(StdDuration::from_secs(60), worker.run_job(lease))
                .await
                .expect("the run is bounded by the ceiling, not by this test")
                .unwrap();
            let elapsed = started.elapsed();
            assert!(
                elapsed >= StdDuration::from_millis(300),
                "the run took {elapsed:?}"
            );
            assert!(
                elapsed < StdDuration::from_secs(20),
                "the run took {elapsed:?}"
            );

            assert_eq!(fetcher.opened.lock().unwrap().len(), 1);
            let manifests = backend.list_manifests(&tenant, &sub).await.unwrap();
            assert_eq!(manifests[0].status, ManifestStatus::Failed);
            let message = publication_error_message(&backend, &tenant, &sub).unwrap_or_default();
            assert!(
                message.contains("1 of 1 input file(s)")
                    && message.contains("HFS_BULK_SUBMIT_MAX_MANIFEST_SECS"),
                "{message}"
            );
            let files = backend.list_submit_files(&tenant, &sub).await.unwrap();
            let errors: Vec<_> = files.iter().filter(|f| f.file_type == "error").collect();
            assert_eq!(errors.len(), 1, "{files:?}");
            let job_id = submission_output_job_id(&sub);
            let lines = read_submit_file_lines(
                tmp.path(),
                tenant.tenant_id().as_str(),
                job_id.as_str(),
                errors[0],
            );
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains("HFS_BULK_SUBMIT_MAX_MANIFEST_SECS")),
                "{lines:?}"
            );
        }
    }

    const SLOW_OUTPUT_FILES: usize = 6;
    const SLOW_DELETED_FILES: usize = 1;

    /// Runs a manifest of [`SLOW_OUTPUT_FILES`] one-Patient files and
    /// [`SLOW_DELETED_FILES`] `deleted` file, each of which stalls 400 ms
    /// before its clean end, under `ceiling`.
    async fn run_slow_manifest_under_a_ceiling(
        ceiling: Option<StdDuration>,
    ) -> (
        Arc<SqliteBackend>,
        TenantContext,
        SubmissionId,
        Arc<StallingFetcher>,
    ) {
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let tenant = tenant();
        let sub = SubmissionId::generate("manifest-ceiling");
        backend
            .create_submission(&tenant, &sub, None)
            .await
            .unwrap();
        backend
            .add_manifest(&tenant, &sub, Some("http://provider/slow.json"), None)
            .await
            .unwrap();
        let lease = backend
            .claim_next_manifest(
                &WorkerId::new("manifest-ceiling"),
                StdDuration::from_secs(60),
            )
            .await
            .unwrap()
            .unwrap();
        let output = stalling_files("output", SLOW_OUTPUT_FILES, Some("Patient"));
        let files = output
            .iter()
            .enumerate()
            .map(|(i, file)| {
                (
                    file.url.clone(),
                    patient_lines(&format!("ceiling-{i}"), 1).into_bytes(),
                )
            })
            .collect();
        let fetcher = Arc::new(StallingFetcher {
            manifest: RemoteManifest {
                requires_access_token: false,
                output,
                deleted: stalling_files("deleted", SLOW_DELETED_FILES, None),
            },
            files,
            stall: StdDuration::from_millis(400),
            fail: false,
            opened: std::sync::Mutex::new(Vec::new()),
        });
        let worker = DefaultSubmitWorker::new(
            backend.clone(),
            fetcher.clone(),
            Arc::new(LocalFsOutputStore::new(
                tmp.path().to_path_buf(),
                "http://localhost",
            )),
            WorkerId::new("manifest-ceiling"),
        )
        .with_max_manifest_time(ceiling);
        tokio::time::timeout(StdDuration::from_secs(60), worker.run_job(lease))
            .await
            .expect("the run ends on its own")
            .unwrap();
        (backend, tenant, sub, fetcher)
    }

    /// #3529: a manifest of several slow files stops at the ceiling. The
    /// files not yet started are not opened, the manifest fails naming the
    /// setting, and what the earlier files stored stays stored.
    #[tokio::test]
    async fn a_manifest_of_slow_files_stops_at_the_ceiling_and_opens_no_more() {
        let (backend, tenant, sub, fetcher) =
            run_slow_manifest_under_a_ceiling(Some(StdDuration::from_millis(1500))).await;

        let total = SLOW_OUTPUT_FILES + SLOW_DELETED_FILES;
        let opened = fetcher.opened.lock().unwrap().len();
        assert!(
            (1..=4).contains(&opened),
            "three 400 ms files fit under the 1.5 s ceiling and a fourth starts; \
             {opened} files were fetched"
        );

        let manifests = backend.list_manifests(&tenant, &sub).await.unwrap();
        assert_eq!(manifests[0].status, ManifestStatus::Failed);
        let message = publication_error_message(&backend, &tenant, &sub).unwrap_or_default();
        assert!(
            message.contains(&format!("{} file(s) were not fetched", total - opened))
                && message.contains("HFS_BULK_SUBMIT_MAX_MANIFEST_SECS"),
            "{message}"
        );
        assert!(
            !message.contains("HFS_BULK_SUBMIT_FAILED_FETCH_BUDGET"),
            "{message}"
        );

        let stored = backend.count(&tenant, Some("Patient")).await.unwrap();
        assert!(
            (1..=opened as u64).contains(&stored),
            "{stored} Patients stored from {opened} opened files"
        );
    }

    /// #3529: the ceiling is opt-in. Without one the same slow manifest is
    /// read to its end and completes.
    #[tokio::test]
    async fn a_manifest_of_slow_files_completes_when_no_ceiling_is_set() {
        let (backend, tenant, sub, fetcher) = run_slow_manifest_under_a_ceiling(None).await;

        assert_eq!(
            fetcher.opened.lock().unwrap().len(),
            SLOW_OUTPUT_FILES + SLOW_DELETED_FILES
        );
        let manifests = backend.list_manifests(&tenant, &sub).await.unwrap();
        assert_eq!(manifests[0].status, ManifestStatus::Completed);
        assert_eq!(
            backend.count(&tenant, Some("Patient")).await.unwrap(),
            SLOW_OUTPUT_FILES as u64
        );
    }

    /// Serves files like [`MockFetcher`], except that a size probe never
    /// answers.
    struct UnansweredSizeFetcher {
        inner: MockFetcher,
        size_probes: AtomicU64,
        opens: AtomicU64,
    }

    #[async_trait]
    impl SubmitInputFetcher for UnansweredSizeFetcher {
        async fn fetch_manifest(
            &self,
            tenant: &crate::tenant::TenantId,
            owner: Option<&str>,
            url: &str,
            headers: &[(String, String)],
            oauth: &[String],
            encryption_key: Option<&Value>,
        ) -> StorageResult<RemoteManifest> {
            self.inner
                .fetch_manifest(tenant, owner, url, headers, oauth, encryption_key)
                .await
        }

        async fn open_file_stream(
            &self,
            tenant: &crate::tenant::TenantId,
            owner: Option<&str>,
            url: &str,
            headers: &[(String, String)],
            requires_access_token: bool,
            oauth: &[String],
            encryption_key: Option<&Value>,
        ) -> StorageResult<(Box<dyn tokio::io::AsyncBufRead + Send + Unpin>, Option<u64>)> {
            self.opens.fetch_add(1, Ordering::Relaxed);
            self.inner
                .open_file_stream(
                    tenant,
                    owner,
                    url,
                    headers,
                    requires_access_token,
                    oauth,
                    encryption_key,
                )
                .await
        }

        async fn file_size(
            &self,
            _tenant: &crate::tenant::TenantId,
            _owner: Option<&str>,
            _url: &str,
            _headers: &[(String, String)],
            _requires_access_token: bool,
            _oauth: &[String],
        ) -> StorageResult<Option<u64>> {
            self.size_probes.fetch_add(1, Ordering::Relaxed);
            std::future::pending().await
        }
    }

    /// A manifest whose origin never answers a size probe is ingested all the
    /// same once the sizing budget runs out, with the byte total learned file
    /// by file. The fetcher never answers, so only the budget can end the
    /// phase: a slow machine makes the test slower, not wrong.
    #[tokio::test]
    async fn sizing_that_outlasts_its_budget_gives_way_to_the_ingest() {
        for file_concurrency in [1, 4] {
            let backend = Arc::new(SqliteBackend::in_memory().unwrap());
            backend.init_schema().unwrap();
            let tmp = tempfile::tempdir().unwrap();
            let tenant = tenant();
            let sub = SubmissionId::generate("slow-sizing");
            backend
                .create_submission(&tenant, &sub, None)
                .await
                .unwrap();
            backend
                .add_manifest(&tenant, &sub, Some("http://provider/manifest.json"), None)
                .await
                .unwrap();

            let types = ["Patient", "Observation", "Condition"];
            let mut files = std::collections::HashMap::new();
            let mut output_files = Vec::new();
            let mut expected: u64 = 0;
            for ty in types {
                let url = format!("http://provider/{ty}.ndjson");
                let body = format!("{{\"resourceType\":\"{ty}\",\"id\":\"x1\"}}\n").into_bytes();
                expected += body.len() as u64;
                files.insert(url.clone(), body);
                output_files.push(RemoteFile {
                    resource_type: Some(ty.to_string()),
                    url,
                    count: None,
                });
            }
            let fetcher = Arc::new(UnansweredSizeFetcher {
                inner: MockFetcher {
                    files,
                    manifest: RemoteManifest {
                        requires_access_token: false,
                        output: output_files,
                        deleted: vec![],
                    },
                },
                size_probes: AtomicU64::new(0),
                opens: AtomicU64::new(0),
            });

            let lease = backend
                .claim_next_manifest(&WorkerId::new("slow-sizing"), StdDuration::from_secs(60))
                .await
                .unwrap()
                .expect("claimable manifest");
            let worker = DefaultSubmitWorker::new(
                backend.clone(),
                fetcher.clone(),
                Arc::new(LocalFsOutputStore::new(
                    tmp.path().to_path_buf(),
                    "http://localhost",
                )),
                WorkerId::new("slow-sizing"),
            )
            .with_file_concurrency(file_concurrency)
            .with_sizing_timeout(StdDuration::from_millis(50));

            tokio::time::timeout(StdDuration::from_secs(30), worker.run_job(lease))
                .await
                .expect("the sizing phase is bounded by its budget, not by this test")
                .unwrap();

            let probes = fetcher.size_probes.load(Ordering::Relaxed);
            assert!(
                (1..=file_concurrency as u64).contains(&probes),
                "file concurrency {file_concurrency}: {probes} size probes"
            );
            assert_eq!(
                fetcher.opens.load(Ordering::Relaxed),
                3,
                "file concurrency {file_concurrency}: every file is still ingested"
            );
            let manifests = backend.list_manifests(&tenant, &sub).await.unwrap();
            assert_eq!(manifests[0].status, ManifestStatus::Completed);
            assert_eq!(
                manifests[0].bytes_total, expected,
                "file concurrency {file_concurrency}: the total is learned as files open"
            );
        }
    }

    /// An empty manifest — one listing no output files — stores no entry
    /// results, so its terminal generation carries no receipts at all.
    #[tokio::test]
    async fn a_manifest_without_output_files_publishes_no_artifacts() {
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let tenant = tenant();
        let sub = SubmissionId::generate("empty-receipts");
        backend
            .create_submission(&tenant, &sub, None)
            .await
            .unwrap();
        backend
            .add_manifest(&tenant, &sub, Some("http://provider/empty.json"), None)
            .await
            .unwrap();
        let lease = backend
            .claim_next_manifest(&WorkerId::new("empty-receipts"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .unwrap();
        let fetcher = Arc::new(MockFetcher {
            files: std::collections::HashMap::new(),
            manifest: RemoteManifest {
                requires_access_token: false,
                output: Vec::new(),
                deleted: Vec::new(),
            },
        });
        let worker = DefaultSubmitWorker::new(
            backend.clone(),
            fetcher,
            Arc::new(LocalFsOutputStore::new(
                tmp.path().to_path_buf(),
                "http://localhost",
            )),
            WorkerId::new("empty-receipts"),
        )
        .with_file_concurrency(2)
        .with_independent_file_tasks();
        worker.run_job(lease).await.unwrap();

        assert_eq!(
            backend.list_manifests(&tenant, &sub).await.unwrap()[0].status,
            ManifestStatus::Completed
        );
        assert!(
            backend
                .list_submit_files(&tenant, &sub)
                .await
                .unwrap()
                .is_empty(),
            "an empty manifest publishes neither output nor error parts"
        );
    }

    /// Results that are all errors publish the aggregated `error` part and
    /// nothing else, and `countSeverity` tallies what the OperationOutcomes
    /// carry: an unusual severity as itself, an issue with no severity as
    /// `error`, an empty issue array as nothing, and an outcome with no issue
    /// array at all as one `error`.
    #[tokio::test]
    async fn error_only_results_publish_one_error_part_and_tally_severities() {
        use tokio::io::AsyncReadExt;

        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let tenant = tenant();
        let sub = SubmissionId::generate("error-only-receipts");
        backend
            .create_submission(&tenant, &sub, None)
            .await
            .unwrap();
        backend
            .add_manifest(&tenant, &sub, Some("http://provider/error-only.json"), None)
            .await
            .unwrap();
        let lease = backend
            .claim_next_manifest(
                &WorkerId::new("error-only-receipts"),
                StdDuration::from_secs(60),
            )
            .await
            .unwrap()
            .unwrap();
        let output = Arc::new(LocalFsOutputStore::new(
            tmp.path().to_path_buf(),
            "http://localhost",
        ));
        let worker = DefaultSubmitWorker::new(
            backend.clone(),
            patient_fetcher(""),
            output.clone(),
            WorkerId::new("error-only-receipts"),
        );

        let vendor = json!({
            "resourceType": "OperationOutcome",
            "issue": [{
                "severity": "vendor-severity",
                "code": "processing",
                "diagnostics": "a severity this build does not know"
            }]
        });
        let unlabelled = json!({
            "resourceType": "OperationOutcome",
            "issue": [{
                "code": "processing",
                "diagnostics": "an issue without a severity"
            }]
        });
        let no_issues = json!({"resourceType": "OperationOutcome", "issue": []});
        let no_issue_array = json!({"resourceType": "OperationOutcome"});
        // A result that stored no OperationOutcome still gets a receipt.
        let fallback = BulkEntryResult {
            line_number: 1,
            resource_type: "Observation".to_string(),
            resource_id: None,
            created: false,
            unchanged: false,
            outcome: BulkEntryOutcome::ValidationError,
            operation_outcome: None,
        };
        let expected_rows = vec![
            json!({"resourceType": "OperationOutcome", "issue": [{
                "severity": "error",
                "code": "processing",
                "diagnostics": "validation-error error on Observation line 1"
            }]}),
            vendor.clone(),
            unlabelled.clone(),
            no_issues.clone(),
            no_issue_array.clone(),
        ];
        let mut script = std::collections::VecDeque::from([(
            None,
            EntryResultPage {
                entries: vec![
                    PagedEntryResult {
                        result: fallback,
                        stored_identity: None,
                    },
                    PagedEntryResult {
                        result: BulkEntryResult::processing_error(2, "Patient", vendor),
                        stored_identity: None,
                    },
                    PagedEntryResult {
                        result: BulkEntryResult::processing_error(3, "Patient", unlabelled),
                        stored_identity: None,
                    },
                    PagedEntryResult {
                        result: BulkEntryResult::processing_error(4, "Patient", no_issues),
                        stored_identity: None,
                    },
                    PagedEntryResult {
                        result: BulkEntryResult::processing_error(5, "Patient", no_issue_array),
                        stored_identity: None,
                    },
                ],
                next: None,
            },
        )]);
        let pages = entry_result_pages(move |continuation| {
            let (expected, page) = script.pop_front().expect("must not fetch after EOF");
            assert_eq!(continuation, expected, "the opaque token is passed back");
            std::future::ready(Ok(page))
        });

        let spool_dir = tempfile::tempdir().unwrap();
        let spool_path = spool_dir.path().to_path_buf();
        // Five recorded errors against a failure count of five: no summary row.
        let records = worker
            .write_result_artifact_pages(
                ReceiptSpools::in_dir(spool_dir),
                &lease,
                "http://provider/error-only.json",
                5,
                &[],
                pages,
            )
            .await
            .unwrap();
        assert!(!spool_path.exists());
        assert_eq!(
            records.len(),
            1,
            "error-only results publish the error part and no output part"
        );
        let error = &records[0];
        assert_eq!(
            (
                error.file_type.as_str(),
                error.resource_type.as_deref(),
                error.part_index
            ),
            ("error", Some("OperationOutcome"), 0)
        );
        assert_eq!(error.line_count, 5);
        assert_eq!(
            error.count_severity,
            Some(json!({"error": 3, "vendor-severity": 1}))
        );

        let expected_key = submit_artifact_key(
            &tenant,
            &sub,
            &lease.manifest_id,
            "error",
            Some("OperationOutcome"),
            0,
            lease.fencing_token,
        );
        assert_eq!(error.file_path, expected_key.resource_type);
        let key = ExportPartKey {
            tenant_id: tenant.tenant_id().as_str().to_string(),
            job_id: submission_output_job_id(&sub),
            resource_type: error.file_path.clone(),
            file_type: error.file_type.clone(),
            part_index: error.part_index,
            fencing_token: lease.fencing_token,
        };
        let mut reader = output.open_reader(&key).await.unwrap();
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes.len() as u64, error.byte_count);
        let rows: Vec<Value> = std::str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows, expected_rows);
    }

    /// A spool that vanishes under the run must fail the replay rather than
    /// publish a part from whatever else is still on disk. The second fetch
    /// deletes the first type's spool file, so replay reaches the missing file
    /// after it has already published the type that sorts first. The deletion
    /// unlinks a file its writer still holds open, which only Unix allows.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_spool_deleted_while_results_stream_fails_the_replay() {
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let tenant = tenant();
        let sub = SubmissionId::generate("vanished-receipts");
        backend
            .create_submission(&tenant, &sub, None)
            .await
            .unwrap();
        backend
            .add_manifest(&tenant, &sub, Some("http://provider/vanished.json"), None)
            .await
            .unwrap();
        let lease = backend
            .claim_next_manifest(
                &WorkerId::new("vanished-receipts"),
                StdDuration::from_secs(60),
            )
            .await
            .unwrap()
            .unwrap();
        let worker = DefaultSubmitWorker::new(
            backend.clone(),
            patient_fetcher(""),
            Arc::new(LocalFsOutputStore::new(
                tmp.path().to_path_buf(),
                "http://localhost",
            )),
            WorkerId::new("vanished-receipts"),
        );

        let spool_dir = tempfile::tempdir().unwrap();
        let spool_path = spool_dir.path().to_path_buf();
        let directory = spool_path.clone();
        let mut script = std::collections::VecDeque::from([
            (
                None,
                EntryResultPage {
                    entries: vec![PagedEntryResult {
                        result: BulkEntryResult::success(1, "Patient", "p1", true),
                        stored_identity: None,
                    }],
                    next: Some(EntryResultContinuation::Offset(1)),
                },
            ),
            (
                Some(EntryResultContinuation::Offset(1)),
                EntryResultPage {
                    entries: vec![PagedEntryResult {
                        result: BulkEntryResult::success(2, "Observation", "o1", true),
                        stored_identity: None,
                    }],
                    next: None,
                },
            ),
        ]);
        let pages = entry_result_pages(move |continuation| {
            let (expected, page) = script.pop_front().expect("must not fetch after EOF");
            assert_eq!(continuation, expected, "the opaque token is passed back");
            if continuation.is_some() {
                // Patient's spool is the first one allocated and is on disk by
                // now; the writer still holds it open, as a run that is
                // streaming results does. POSIX unlinks the open file.
                std::fs::remove_file(directory.join("000001.ndjson"))
                    .expect("the first type's spool file exists");
            }
            std::future::ready(Ok(page))
        });

        let error = worker
            .write_result_artifact_pages(
                ReceiptSpools::in_dir(spool_dir),
                &lease,
                "http://provider/vanished.json",
                0,
                &[],
                pages,
            )
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("open receipt spool"),
            "a vanished spool must fail the run: {error}"
        );
        assert!(
            !spool_path.exists(),
            "a failed replay still removes the spool directory"
        );
        assert!(
            backend
                .list_submit_files(&tenant, &sub)
                .await
                .unwrap()
                .is_empty(),
            "nothing is published when a spool cannot be replayed"
        );
    }

    /// Replay is fail-closed: a spool holding fewer bytes than its counters
    /// describe aborts the run instead of publishing a part whose counts
    /// disagree with the artifact.
    #[tokio::test]
    async fn a_truncated_spool_fails_replay_instead_of_publishing_counts() {
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let output = Arc::new(LocalFsOutputStore::new(
            tmp.path().to_path_buf(),
            "http://localhost",
        ));
        let worker = DefaultSubmitWorker::new(
            backend,
            patient_fetcher(""),
            output,
            WorkerId::new("truncated-spool"),
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        let mut spools = ReceiptSpools::in_dir(dir);
        let row = "{\"reference\":\"Patient/truncated\"}";
        spools.push_output("Patient", row).await.unwrap();
        spools.close_writers().await.unwrap();
        let (_, spool) = spools.take_outputs().pop().unwrap();
        assert_eq!(spool.bytes, (row.len() + 1) as u64);

        // The file loses the newline its counters counted. One spool was
        // allocated, so it is the first file the run named.
        tokio::fs::write(path.join("000001.ndjson"), row)
            .await
            .unwrap();
        let tenant = tenant();
        let sub = SubmissionId::generate("truncated-spool");
        let key = submit_artifact_key(&tenant, &sub, "m1", "output", Some("Patient"), 0, 1);
        let error = worker
            .replay_receipt_spool(&spools, &key, &spool)
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains(&format!("expected {}", spool.bytes)),
            "replay must fail on a byte-count mismatch: {error}"
        );
        drop(spools);
        assert!(
            !path.exists(),
            "a failed replay still removes the spool directory"
        );
    }

    /// The replay's own byte copy is the reader the counters came from, so a
    /// spool that opens and then refuses the read has to fail the run too. A
    /// directory in the spool's place reaches that branch deterministically on
    /// Unix; Windows refuses the open instead, so the case is Unix-only like
    /// the deleted-spool one.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_spool_that_cannot_be_read_fails_the_replay() {
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let output = Arc::new(LocalFsOutputStore::new(
            tmp.path().to_path_buf(),
            "http://localhost",
        ));
        let worker = DefaultSubmitWorker::new(
            backend,
            patient_fetcher(""),
            output,
            WorkerId::new("unreadable-spool"),
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        let mut spools = ReceiptSpools::in_dir(dir);
        let row = "{\"reference\":\"Patient/unreadable\"}";
        spools.push_output("Patient", row).await.unwrap();
        spools.close_writers().await.unwrap();
        let (_, spool) = spools.take_outputs().pop().unwrap();
        assert!(spool.bytes > 0);

        // A directory where the spool was: the open succeeds, the read is the
        // call that fails (`EISDIR`).
        tokio::fs::remove_file(path.join("000001.ndjson"))
            .await
            .unwrap();
        tokio::fs::create_dir(path.join("000001.ndjson"))
            .await
            .unwrap();
        let tenant = tenant();
        let sub = SubmissionId::generate("unreadable-spool");
        let key = submit_artifact_key(&tenant, &sub, "m1", "output", Some("Patient"), 0, 1);
        let error = worker
            .replay_receipt_spool(&spools, &key, &spool)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("read receipt spool"),
            "the replay must surface its own read failure: {error}"
        );
        drop(spools);
        assert!(
            !path.exists(),
            "a failed replay still removes the spool directory"
        );
    }

    /// The output store is where the replay's own bytes go, so a failure there
    /// — the part refusing to open, or the sink refusing the first byte the
    /// copy writes — has to reach the caller. Nothing is published, and the
    /// spool directory is removed either way.
    #[tokio::test]
    async fn a_failing_output_store_still_cleans_the_spool_directory() {
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let tenant = tenant();
        let sub = SubmissionId::generate("store-failure-receipts");
        backend
            .create_submission(&tenant, &sub, None)
            .await
            .unwrap();
        backend
            .add_manifest(
                &tenant,
                &sub,
                Some("http://provider/store-failure.json"),
                None,
            )
            .await
            .unwrap();
        let lease = backend
            .claim_next_manifest(
                &WorkerId::new("store-failure-receipts"),
                StdDuration::from_secs(60),
            )
            .await
            .unwrap()
            .unwrap();
        let objects = tmp.path().join("objects");

        for (fault, expected) in [
            (OutputFault::Write, "write artifact"),
            (OutputFault::Open, "refused the part"),
        ] {
            let worker = DefaultSubmitWorker::new(
                backend.clone(),
                patient_fetcher(""),
                Arc::new(FaultOutputStore::new(
                    Arc::new(LocalFsOutputStore::new(objects.clone(), "http://localhost")),
                    fault,
                )),
                WorkerId::new("store-failure-receipts"),
            );
            let pages = entry_result_pages(|_continuation| {
                std::future::ready(Ok(EntryResultPage {
                    entries: vec![PagedEntryResult {
                        result: BulkEntryResult::success(1, "Patient", "p1", true),
                        stored_identity: None,
                    }],
                    next: None,
                }))
            });
            let spool_dir = tempfile::tempdir().unwrap();
            let spool_path = spool_dir.path().to_path_buf();
            let error = worker
                .write_result_artifact_pages(
                    ReceiptSpools::in_dir(spool_dir),
                    &lease,
                    "http://provider/store-failure.json",
                    0,
                    &[],
                    pages,
                )
                .await
                .unwrap_err();
            assert!(
                error.to_string().contains(expected),
                "expected a {expected} failure, got {error}"
            );
            assert!(
                !spool_path.exists(),
                "a failed replay still removes the spool directory"
            );
            assert!(
                backend
                    .list_submit_files(&tenant, &sub)
                    .await
                    .unwrap()
                    .is_empty(),
                "a failed replay publishes nothing"
            );
        }
    }

    /// The spool directory belongs to the receipt-writing future. Dropping that
    /// future mid-stream — what a taken-over lease does to the run — removes
    /// the directory along with the page the consumer was holding.
    #[tokio::test]
    async fn dropping_the_receipt_future_removes_its_spool_directory() {
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let output = Arc::new(LocalFsOutputStore::new(
            tmp.path().to_path_buf(),
            "http://localhost",
        ));
        let worker = DefaultSubmitWorker::new(
            backend,
            patient_fetcher(""),
            output,
            WorkerId::new("dropped-receipts"),
        );
        let lease = ManifestLease {
            tenant: tenant(),
            submission_id: SubmissionId::generate("dropped-receipts"),
            manifest_id: "m1".to_string(),
            worker_id: WorkerId::new("dropped-receipts"),
            lease_expiry: Utc::now() + chrono::Duration::seconds(60),
            lease_duration: StdDuration::from_secs(60),
            fencing_token: 1,
            attempt: 1,
        };

        let spool_dir = tempfile::tempdir().unwrap();
        let spool_path = spool_dir.path().to_path_buf();
        let spooled = spool_path.clone();
        let fetched = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let mut script = std::collections::VecDeque::from([
            (
                None,
                EntryResultPage {
                    entries: vec![PagedEntryResult {
                        result: BulkEntryResult::success(1, "Patient", "p1", true),
                        stored_identity: None,
                    }],
                    next: Some(EntryResultContinuation::Offset(1)),
                },
            ),
            (
                Some(EntryResultContinuation::Offset(1)),
                EntryResultPage {
                    entries: Vec::new(),
                    next: None,
                },
            ),
        ]);
        let fetched_signal = Arc::clone(&fetched);
        let release_signal = Arc::clone(&release);
        let pages = entry_result_pages(move |continuation| {
            let (expected, page) = script.pop_front().expect("must not fetch after EOF");
            assert_eq!(continuation, expected, "the opaque token is passed back");
            let signal = Arc::clone(&fetched_signal);
            let held = Arc::clone(&release_signal);
            let directory = spooled.clone();
            async move {
                if continuation.is_some() {
                    // The first page is spooled by now; hold the consumer here
                    // so the future is dropped with its directory in use.
                    assert!(directory.join("000001.ndjson").exists());
                    signal.notify_one();
                    held.notified().await;
                }
                Ok(page)
            }
        });

        let task = tokio::spawn(async move {
            worker
                .write_result_artifact_pages(
                    ReceiptSpools::in_dir(spool_dir),
                    &lease,
                    "http://provider/dropped.json",
                    0,
                    &[],
                    pages,
                )
                .await
        });
        tokio::time::timeout(StdDuration::from_secs(10), fetched.notified())
            .await
            .expect("the consumer has to reach the second fetch");
        assert!(spool_path.join("000001.ndjson").exists());

        task.abort();
        let cancelled = task
            .await
            .expect_err("the receipt task must not finish while it is held");
        assert!(
            cancelled.is_cancelled(),
            "the receipt task must be cancelled, got {cancelled}"
        );
        assert!(
            !spool_path.exists(),
            "dropping the receipt future removes its spool directory"
        );
    }

    /// Captures the deferred-reindex callbacks the worker fires.
    struct MockReindexHook {
        calls: std::sync::Mutex<Vec<Vec<String>>>,
        contexts: std::sync::Mutex<Vec<DeferredReindexContext>>,
        resources: std::sync::Mutex<Vec<Vec<crate::search::ResourceRef>>>,
    }

    #[async_trait]
    impl DeferredReindexHook for MockReindexHook {
        async fn reindex_types(&self, _tenant: &TenantContext, resource_types: Vec<String>) {
            self.calls.lock().unwrap().push(resource_types);
        }

        async fn reindex_types_with_context(
            &self,
            tenant: &TenantContext,
            resource_types: Vec<String>,
            context: DeferredReindexContext,
        ) {
            self.contexts.lock().unwrap().push(context);
            self.reindex_types(tenant, resource_types).await;
        }

        async fn reindex_resources_with_context(
            &self,
            _tenant: &TenantContext,
            resources: Vec<crate::search::ResourceRef>,
            context: DeferredReindexContext,
        ) {
            self.contexts.lock().unwrap().push(context);
            self.resources.lock().unwrap().push(resources);
        }
    }

    /// A fetcher that returns a fixed manifest and serves NDJSON from memory.
    struct MockFetcher {
        files: std::collections::HashMap<String, Vec<u8>>,
        manifest: RemoteManifest,
    }

    #[async_trait]
    impl SubmitInputFetcher for MockFetcher {
        async fn fetch_manifest(
            &self,
            _tenant: &crate::tenant::TenantId,
            _owner: Option<&str>,
            _url: &str,
            _headers: &[(String, String)],
            _oauth: &[String],
            _encryption_key: Option<&Value>,
        ) -> StorageResult<RemoteManifest> {
            Ok(self.manifest.clone())
        }

        async fn open_file_stream(
            &self,
            _tenant: &crate::tenant::TenantId,
            _owner: Option<&str>,
            url: &str,
            _headers: &[(String, String)],
            _requires_access_token: bool,
            _oauth: &[String],
            _encryption_key: Option<&Value>,
        ) -> StorageResult<(Box<dyn tokio::io::AsyncBufRead + Send + Unpin>, Option<u64>)> {
            let data = self.files.get(url).cloned().unwrap_or_default();
            let len = data.len() as u64;
            Ok((
                Box::new(tokio::io::BufReader::new(std::io::Cursor::new(data))),
                Some(len),
            ))
        }

        async fn file_size(
            &self,
            _tenant: &crate::tenant::TenantId,
            _owner: Option<&str>,
            url: &str,
            _headers: &[(String, String)],
            _requires_access_token: bool,
            _oauth: &[String],
        ) -> StorageResult<Option<u64>> {
            Ok(self.files.get(url).map(|d| d.len() as u64))
        }
    }

    struct BorrowedFetcher<'a>(&'a dyn SubmitInputFetcher);

    #[async_trait]
    impl SubmitInputFetcher for BorrowedFetcher<'_> {
        async fn fetch_manifest(
            &self,
            tenant: &crate::tenant::TenantId,
            owner: Option<&str>,
            url: &str,
            headers: &[(String, String)],
            oauth: &[String],
            encryption_key: Option<&Value>,
        ) -> StorageResult<RemoteManifest> {
            self.0
                .fetch_manifest(tenant, owner, url, headers, oauth, encryption_key)
                .await
        }

        async fn open_file_stream(
            &self,
            tenant: &crate::tenant::TenantId,
            owner: Option<&str>,
            url: &str,
            headers: &[(String, String)],
            requires_access_token: bool,
            oauth: &[String],
            encryption_key: Option<&Value>,
        ) -> StorageResult<(Box<dyn tokio::io::AsyncBufRead + Send + Unpin>, Option<u64>)> {
            self.0
                .open_file_stream(
                    tenant,
                    owner,
                    url,
                    headers,
                    requires_access_token,
                    oauth,
                    encryption_key,
                )
                .await
        }

        async fn file_size(
            &self,
            tenant: &crate::tenant::TenantId,
            owner: Option<&str>,
            url: &str,
            headers: &[(String, String)],
            requires_access_token: bool,
            oauth: &[String],
        ) -> StorageResult<Option<u64>> {
            self.0
                .file_size(tenant, owner, url, headers, requires_access_token, oauth)
                .await
        }
    }

    struct BorrowedOutput<'a>(&'a dyn ExportOutputStore);

    #[async_trait]
    impl ExportOutputStore for BorrowedOutput<'_> {
        async fn open_writer(
            &self,
            key: &ExportPartKey,
        ) -> StorageResult<crate::core::bulk_export_output::ExportPartWriter> {
            self.0.open_writer(key).await
        }

        async fn finalize_part(
            &self,
            key: &ExportPartKey,
            writer: crate::core::bulk_export_output::ExportPartWriter,
        ) -> StorageResult<crate::core::bulk_export_output::FinalizedPart> {
            self.0.finalize_part(key, writer).await
        }

        async fn download_url(
            &self,
            key: &ExportPartKey,
            ttl: StdDuration,
        ) -> StorageResult<crate::core::bulk_export_output::DownloadUrl> {
            self.0.download_url(key, ttl).await
        }

        async fn open_reader(
            &self,
            key: &ExportPartKey,
        ) -> StorageResult<std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>> {
            self.0.open_reader(key).await
        }

        async fn delete_job_outputs(
            &self,
            tenant: &TenantContext,
            job_id: &crate::core::bulk_export::ExportJobId,
        ) -> StorageResult<()> {
            self.0.delete_job_outputs(tenant, job_id).await
        }
    }

    struct TaskRecordingExecutor {
        task_ids: Arc<std::sync::Mutex<Vec<tokio::task::Id>>>,
        admitted: Arc<AtomicU64>,
        maximum_active: Arc<AtomicU64>,
        active: Arc<AtomicU64>,
    }

    impl OwnedFileExecutor for TaskRecordingExecutor {
        fn process(
            &self,
            _context: OwnedFileContext,
        ) -> Pin<Box<dyn Future<Output = StorageResult<()>> + Send + 'static>> {
            let task_ids = Arc::clone(&self.task_ids);
            let admitted = Arc::clone(&self.admitted);
            let maximum_active = Arc::clone(&self.maximum_active);
            let active = Arc::clone(&self.active);
            Box::pin(async move {
                admitted.fetch_add(1, Ordering::SeqCst);
                let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                maximum_active.fetch_max(current, Ordering::SeqCst);
                task_ids.lock().unwrap().push(tokio::task::id());
                tokio::time::sleep(StdDuration::from_millis(20)).await;
                active.fetch_sub(1, Ordering::SeqCst);
                Ok(())
            })
        }
    }

    type ScriptedFileFuture = Pin<Box<dyn Future<Output = StorageResult<()>> + Send + 'static>>;

    struct ScriptedExecutor {
        action: Arc<dyn Fn(OwnedFileContext) -> ScriptedFileFuture + Send + Sync>,
    }

    impl OwnedFileExecutor for ScriptedExecutor {
        fn process(&self, context: OwnedFileContext) -> ScriptedFileFuture {
            (self.action)(context)
        }
    }

    fn scripted_executor<F>(action: F) -> Arc<dyn OwnedFileExecutor>
    where
        F: Fn(OwnedFileContext) -> ScriptedFileFuture + Send + Sync + 'static,
    {
        Arc::new(ScriptedExecutor {
            action: Arc::new(action),
        })
    }

    fn blocked_executor(
        admitted: Arc<AtomicU64>,
        dropped: Arc<AtomicU64>,
        release: Arc<tokio::sync::Notify>,
    ) -> Arc<dyn OwnedFileExecutor> {
        scripted_executor(move |_| {
            let admitted = Arc::clone(&admitted);
            let dropped = Arc::clone(&dropped);
            let release = Arc::clone(&release);
            Box::pin(async move {
                admitted.fetch_add(1, Ordering::SeqCst);
                let _sentinel = TaskDropSentinel::new(dropped);
                release.notified().await;
                Ok(())
            })
        })
    }

    struct TaskDropSentinel {
        dropped: Arc<AtomicU64>,
    }

    impl TaskDropSentinel {
        fn new(dropped: Arc<AtomicU64>) -> Self {
            Self { dropped }
        }
    }

    impl Drop for TaskDropSentinel {
        fn drop(&mut self) {
            self.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct BlockingCommitObserver {
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
        finished: AtomicBool,
    }

    #[async_trait]
    impl BatchCommitObserver for BlockingCommitObserver {
        async fn batch_committed(&self, _batch: &BatchCommitted<'_>) {
            self.entered.notify_one();
            self.release.notified().await;
            self.finished.store(true, Ordering::SeqCst);
        }
    }

    fn scheduler_control() -> LeaseControl {
        let (lost, _) = tokio::sync::watch::channel(false);
        LeaseControl {
            lost,
            cancel: CancelToken::new(),
            renewed_until: Arc::new(AtomicI64::new(Utc::now().timestamp_millis())),
        }
    }

    struct SchedulerInput {
        files: Vec<RemoteFile>,
        run: Arc<OwnedFileRunContext>,
    }

    fn scheduler_contexts(count: usize, control: &LeaseControl) -> SchedulerInput {
        let files = (0..count)
            .map(|input_index| RemoteFile {
                resource_type: Some("Patient".to_string()),
                url: format!("http://provider/{input_index}.ndjson"),
                count: None,
            })
            .collect();
        let run = Arc::new(OwnedFileRunContext {
            lease: keeper_lease(),
            manifest_url: "http://provider/manifest.json".to_string(),
            request_headers: Vec::new(),
            oauth_metadata_urls: Vec::new(),
            owner_subject: None,
            encryption_key: None,
            requires_access_token: false,
            options: BulkProcessingOptions::new(),
            fhir_version: FhirVersion::default(),
            file_count: count as u64,
            completed_files: Default::default(),
            resume_lines: Default::default(),
            presized: false,
            failed: AtomicU64::new(0),
            file_level_failed: AtomicU64::new(0),
            opened: AtomicU64::new(0),
            totals_known: AtomicBool::new(true),
            progress: ByteProgress::default(),
            error_records: tokio::sync::Mutex::new(Vec::new()),
            file_failures: std::sync::Mutex::new(Vec::new()),
            fetch_budget: FailedFetchBudget::new(DEFAULT_FAILED_FETCH_BUDGET),
            deadline: RunDeadline::starting_now(None),
            lease_control: control.clone(),
        });
        SchedulerInput { files, run }
    }

    fn with_test_file_scheduling<Js, Fetcher, Os>(
        worker: DefaultSubmitWorker<Js, Fetcher, Os>,
        independent: bool,
        concurrency: usize,
    ) -> DefaultSubmitWorker<Js, Fetcher, Os>
    where
        Js: BulkSubmitJobStore + ?Sized + 'static,
        Fetcher: SubmitInputFetcher + ?Sized + 'static,
        Os: ExportOutputStore + ?Sized + 'static,
    {
        let worker = worker.with_file_concurrency(concurrency);
        if independent {
            worker.with_independent_file_tasks()
        } else {
            worker
        }
    }

    async fn wait_for_count(counter: &AtomicU64, expected: u64, message: &str) {
        tokio::time::timeout(StdDuration::from_secs(2), async {
            while counter.load(Ordering::SeqCst) != expected {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "{message}: expected {expected}, got {}",
                counter.load(Ordering::SeqCst)
            )
        });
    }

    /// Which step of the output store a [`FaultOutputStore`] breaks.
    #[derive(Clone, Copy)]
    enum OutputFault {
        /// `open_writer` refuses every part.
        Open,
        /// Every part writer is a broken pipe: the first byte written into it
        /// fails, deterministically and without a full device.
        Write,
        /// `finalize_part` fails its given 0-based attempt.
        Finalize(u32),
        /// `delete_job_outputs` fails; everything else is delegated.
        Delete,
    }

    /// The local-filesystem store with one step broken and everything else
    /// delegated, so a test can fail a part's open, its bytes, or its
    /// finalization without another copy of the store.
    struct FaultOutputStore {
        inner: Arc<LocalFsOutputStore>,
        fault: OutputFault,
        finalized: std::sync::atomic::AtomicU32,
    }

    impl FaultOutputStore {
        fn new(inner: Arc<LocalFsOutputStore>, fault: OutputFault) -> Self {
            Self {
                inner,
                fault,
                finalized: std::sync::atomic::AtomicU32::new(0),
            }
        }
    }

    fn fault_error(message: &str) -> StorageError {
        StorageError::Backend(crate::error::BackendError::Internal {
            backend_name: "bulk-submit-worker-test".to_string(),
            message: message.to_string(),
            source: None,
        })
    }

    #[async_trait]
    impl ExportOutputStore for FaultOutputStore {
        async fn open_writer(
            &self,
            key: &ExportPartKey,
        ) -> StorageResult<crate::core::bulk_export_output::ExportPartWriter> {
            match self.fault {
                OutputFault::Open => Err(fault_error("the output store refused the part")),
                OutputFault::Write => {
                    let (sink, peer) = tokio::io::duplex(1);
                    // The peer is gone, so the first write into the sink fails
                    // with `BrokenPipe` instead of staging the bytes anywhere.
                    drop(peer);
                    let sink: std::pin::Pin<Box<dyn tokio::io::AsyncWrite + Send>> = Box::pin(sink);
                    Ok(crate::core::bulk_export_output::ExportPartWriter::new(sink))
                }
                OutputFault::Finalize(_) | OutputFault::Delete => self.inner.open_writer(key).await,
            }
        }

        async fn finalize_part(
            &self,
            key: &ExportPartKey,
            writer: crate::core::bulk_export_output::ExportPartWriter,
        ) -> StorageResult<crate::core::bulk_export_output::FinalizedPart> {
            if let OutputFault::Finalize(ordinal) = self.fault {
                let attempt = self
                    .finalized
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if attempt == ordinal {
                    return Err(fault_error(&format!(
                        "finalize attempt {ordinal} forced failure"
                    )));
                }
            }
            self.inner.finalize_part(key, writer).await
        }

        async fn download_url(
            &self,
            key: &ExportPartKey,
            ttl: Duration,
        ) -> StorageResult<crate::core::bulk_export_output::DownloadUrl> {
            self.inner.download_url(key, ttl).await
        }

        async fn open_reader(
            &self,
            key: &ExportPartKey,
        ) -> StorageResult<std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>> {
            self.inner.open_reader(key).await
        }

        async fn delete_job_outputs(
            &self,
            tenant: &TenantContext,
            job_id: &crate::core::ExportJobId,
        ) -> StorageResult<()> {
            if matches!(self.fault, OutputFault::Delete) {
                return Err(fault_error("the output store refused the delete"));
            }
            self.inner.delete_job_outputs(tenant, job_id).await
        }
    }

    /// Row counts of the bulk-submit tables for `tenant`, for the purge tests.
    fn submit_table_counts(backend: &SqliteBackend, tenant: &TenantContext) -> [i64; 3] {
        let conn = backend.get_connection().unwrap();
        ["bulk_submissions", "bulk_manifests", "bulk_entry_results"].map(|table| {
            conn.query_row(
                &format!("SELECT count(*) FROM {table} WHERE tenant_id = ?1"),
                params![tenant.tenant_id().as_str()],
                |r| r.get(0),
            )
            .unwrap()
        })
    }

    async fn seed_completed_submission(
        backend: &SqliteBackend,
        tenant: &TenantContext,
        with_receipts: bool,
    ) -> SubmissionId {
        let id = SubmissionId::generate("sweep-system");
        backend.create_submission(tenant, &id, None).await.unwrap();
        if with_receipts {
            let manifest = backend.add_manifest(tenant, &id, None, None).await.unwrap();
            let entries = vec![NdjsonEntry::new(
                1,
                "Patient",
                json!({"resourceType": "Patient", "id": format!("p-{}", id.submission_id)}),
            )];
            backend
                .process_entries(
                    tenant,
                    &id,
                    &manifest.manifest_id,
                    entries,
                    &crate::core::bulk_submit::BulkProcessingOptions::new(),
                )
                .await
                .unwrap();
            // `process_entries` leaves the manifest `processing`; a worker
            // would have finished it, and an unfinished one is live work.
            backend
                .get_connection()
                .unwrap()
                .execute(
                    "UPDATE bulk_manifests SET status = 'completed' WHERE manifest_id = ?1",
                    params![manifest.manifest_id.as_str()],
                )
                .unwrap();
        }
        backend.complete_submission(tenant, &id).await.unwrap();
        id
    }

    fn sweep_fixture() -> (
        Arc<SqliteBackend>,
        tempfile::TempDir,
        Arc<LocalFsOutputStore>,
    ) {
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let output = Arc::new(LocalFsOutputStore::new(
            tmp.path().to_path_buf(),
            "http://localhost",
        ));
        (backend, tmp, output)
    }

    /// #2280: with more expired submissions than one batch, repeated sweeps
    /// reach all of them and leave no row behind in any table.
    #[tokio::test]
    async fn sweep_purges_250_expired_submissions_across_batches() {
        let (backend, _tmp, output) = sweep_fixture();
        let tenant = tenant();
        for i in 0..250 {
            seed_completed_submission(&backend, &tenant, i % 50 == 0).await;
        }
        assert_eq!(submit_table_counts(&backend, &tenant)[0], 250);
        let now = Utc::now() + chrono::Duration::seconds(1);
        let mut purged = 0;
        for _ in 0..3 {
            let report =
                sweep_expired_submissions(&*backend, &*output, now, StdDuration::ZERO, 100).await;
            assert_eq!(report.failed, 0);
            purged += report.purged;
        }
        assert_eq!(purged, 250);
        assert_eq!(submit_table_counts(&backend, &tenant), [0, 0, 0]);
        assert!(
            backend
                .list_expired_submissions(now, StdDuration::ZERO, 10)
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// #2280 before/after on one fixture: the old per-row cleanup (artifacts and
    /// poll token only, one batch per pass) lists the same 100 oldest rows on
    /// every pass and never reaches the other 150; the sweep clears all 250.
    #[tokio::test]
    async fn old_cleanup_loop_stalls_where_the_sweep_finishes() {
        let (backend, _tmp, output) = sweep_fixture();
        let tenant = tenant();
        for _ in 0..250 {
            seed_completed_submission(&backend, &tenant, false).await;
        }
        let now = Utc::now() + chrono::Duration::seconds(1);

        let mut visited = std::collections::HashSet::new();
        for _ in 0..3 {
            let batch = backend
                .list_expired_submissions(now, StdDuration::ZERO, 100)
                .await
                .unwrap();
            for e in batch {
                visited.insert(e.id.submission_id.clone());
                backend
                    .delete_submission_artifacts(&e.tenant, &e.id)
                    .await
                    .unwrap();
                backend.clear_poll_token(&e.tenant, &e.id).await.unwrap();
            }
        }
        assert_eq!(visited.len(), 100, "old loop re-reads the same 100 rows");
        assert_eq!(submit_table_counts(&backend, &tenant)[0], 250);

        for _ in 0..3 {
            sweep_expired_submissions(&*backend, &*output, now, StdDuration::ZERO, 100).await;
        }
        assert_eq!(submit_table_counts(&backend, &tenant), [0, 0, 0]);
    }

    /// #2280: a purged `submissionId` is free again, while a finished one that
    /// has not been purged yet still refuses new manifests.
    #[tokio::test]
    async fn purged_submission_id_can_be_reused_and_finished_one_rejects_manifests() {
        let (backend, _tmp, output) = sweep_fixture();
        let tenant = tenant();
        let id = seed_completed_submission(&backend, &tenant, true).await;
        assert!(
            backend
                .add_manifest(&tenant, &id, None, None)
                .await
                .is_err()
        );
        assert!(backend.create_submission(&tenant, &id, None).await.is_err());

        let now = Utc::now() + chrono::Duration::seconds(1);
        let report =
            sweep_expired_submissions(&*backend, &*output, now, StdDuration::ZERO, 100).await;
        assert_eq!(report.purged, 1);
        assert_eq!(submit_table_counts(&backend, &tenant), [0, 0, 0]);

        let reused = backend.create_submission(&tenant, &id, None).await.unwrap();
        assert_eq!(reused.status, SubmissionStatus::InProgress);
        assert_eq!(reused.manifest_count, 0);
    }

    #[tokio::test]
    async fn sweep_leaves_active_and_recent_submissions_alone() {
        let (backend, _tmp, output) = sweep_fixture();
        let tenant = tenant();
        // In-progress with a pending manifest: old `updated_at` but live work.
        let active = SubmissionId::generate("sweep-active");
        backend
            .create_submission(&tenant, &active, None)
            .await
            .unwrap();
        backend
            .add_manifest(&tenant, &active, None, None)
            .await
            .unwrap();
        // Complete but within the TTL.
        seed_completed_submission(&backend, &tenant, true).await;

        let later = Utc::now() + chrono::Duration::hours(1);
        let listed = backend
            .list_expired_submissions(later, StdDuration::ZERO, 10)
            .await
            .unwrap();
        assert_eq!(listed.len(), 1, "only the complete submission: {listed:?}");
        let report = sweep_expired_submissions(
            &*backend,
            &*output,
            Utc::now(),
            StdDuration::from_secs(86_400),
            100,
        )
        .await;
        assert_eq!(report, SweepReport::default());
        assert_eq!(submit_table_counts(&backend, &tenant)[0], 2);
        // The active one is never purged even when "now" is far ahead.
        let report =
            sweep_expired_submissions(&*backend, &*output, later, StdDuration::ZERO, 100).await;
        assert_eq!(report.purged, 1);
        assert_eq!(submit_table_counts(&backend, &tenant)[0], 1);
    }

    /// `complete` means the submitter will send no further manifests, not that
    /// the registered ones are done: a manifest that ingests for longer than
    /// the TTL must not have its submission purged underneath it.
    #[tokio::test]
    async fn sweep_leaves_a_complete_submission_alone_while_its_manifest_runs() {
        let (backend, _tmp, output) = sweep_fixture();
        let tenant = tenant();
        let id = SubmissionId::generate("sweep-complete-running");
        backend.create_submission(&tenant, &id, None).await.unwrap();
        backend
            .add_manifest(&tenant, &id, None, None)
            .await
            .unwrap();
        backend.complete_submission(&tenant, &id).await.unwrap();
        let later = Utc::now() + chrono::Duration::days(2);

        for status in ["pending", "processing"] {
            backend
                .get_connection()
                .unwrap()
                .execute("UPDATE bulk_manifests SET status = ?1", params![status])
                .unwrap();
            let report =
                sweep_expired_submissions(&*backend, &*output, later, StdDuration::ZERO, 100).await;
            assert_eq!(report, SweepReport::default(), "manifest {status}");
            assert!(
                !backend.purge_submission(&tenant, &id, later).await.unwrap(),
                "manifest {status}"
            );
            assert_eq!(submit_table_counts(&backend, &tenant)[..2], [1, 1]);
        }

        // Once the manifest is done the submission expires like any other.
        backend
            .get_connection()
            .unwrap()
            .execute("UPDATE bulk_manifests SET status = 'completed'", [])
            .unwrap();
        let report =
            sweep_expired_submissions(&*backend, &*output, later, StdDuration::ZERO, 100).await;
        assert_eq!(report.purged, 1);
        assert_eq!(submit_table_counts(&backend, &tenant), [0, 0, 0]);
    }

    /// An abandoned in-progress submission is aborted first (its `updated_at`
    /// moves to now) and purged only a TTL later.
    #[tokio::test]
    async fn sweep_aborts_an_abandoned_submission_then_purges_it_a_ttl_later() {
        let (backend, _tmp, output) = sweep_fixture();
        let tenant = tenant();
        let id = SubmissionId::generate("sweep-abandoned");
        backend.create_submission(&tenant, &id, None).await.unwrap();

        let ttl = StdDuration::from_secs(3_600);
        let first = Utc::now() + chrono::Duration::hours(2);
        let report = sweep_expired_submissions(&*backend, &*output, first, ttl, 100).await;
        assert_eq!((report.aborted, report.purged), (1, 0));
        let status = backend.get_submission_status(&tenant, &id).await.unwrap();
        assert_eq!(status, Some(SubmissionStatus::Aborted));

        // Still inside the grace period relative to the abort (which happened
        // at real "now", not at the simulated `first`).
        let within = Utc::now() + chrono::Duration::minutes(30);
        let report = sweep_expired_submissions(&*backend, &*output, within, ttl, 100).await;
        assert_eq!(report, SweepReport::default());

        let second = Utc::now() + chrono::Duration::hours(4);
        let report = sweep_expired_submissions(&*backend, &*output, second, ttl, 100).await;
        assert_eq!(report.purged, 1);
        assert_eq!(submit_table_counts(&backend, &tenant)[0], 0);
    }

    /// Output objects go first: when deleting them fails the record stays so
    /// the next pass retries, and a later healthy pass purges it.
    #[tokio::test]
    async fn sweep_keeps_the_record_when_output_deletion_fails() {
        let (backend, _tmp, output) = sweep_fixture();
        let tenant = tenant();
        seed_completed_submission(&backend, &tenant, true).await;
        let now = Utc::now() + chrono::Duration::seconds(1);

        let failing = FaultOutputStore::new(Arc::clone(&output), OutputFault::Delete);
        let report =
            sweep_expired_submissions(&*backend, &failing, now, StdDuration::ZERO, 100).await;
        assert_eq!((report.failed, report.purged), (1, 0));
        assert_eq!(submit_table_counts(&backend, &tenant), [1, 1, 1]);

        let report =
            sweep_expired_submissions(&*backend, &*output, now, StdDuration::ZERO, 100).await;
        assert_eq!((report.failed, report.purged), (0, 1));
        assert_eq!(submit_table_counts(&backend, &tenant), [0, 0, 0]);
    }

    /// A row with a status the sweep cannot parse, older than everything else,
    /// is not listed: it neither fails every pass nor shortens the first page
    /// into looking like the last one.
    #[tokio::test]
    async fn sweep_drains_past_a_corrupt_status_row() {
        let (backend, _tmp, output) = sweep_fixture();
        let tenant = tenant();
        let corrupt = SubmissionId::generate("sweep-corrupt");
        backend
            .create_submission(&tenant, &corrupt, None)
            .await
            .unwrap();
        backend
            .get_connection()
            .unwrap()
            .execute(
                "UPDATE bulk_submissions SET status = 'invalid-status', updated_at = ?1
                 WHERE submission_id = ?2",
                params![
                    (Utc::now() - chrono::Duration::days(1)).to_rfc3339(),
                    corrupt.submission_id.as_str()
                ],
            )
            .unwrap();
        for _ in 0..150 {
            seed_completed_submission(&backend, &tenant, false).await;
        }
        let now = Utc::now() + chrono::Duration::seconds(1);
        let report =
            sweep_expired_submissions(&*backend, &*output, now, StdDuration::ZERO, 100).await;
        assert_eq!((report.failed, report.purged), (0, 150), "{report:?}");
        assert_eq!(submit_table_counts(&backend, &tenant)[0], 1);
    }

    /// `purge_submission` re-checks terminal state and age, and is idempotent.
    #[tokio::test]
    async fn purge_submission_rechecks_state_and_is_idempotent() {
        let (backend, _tmp, _output) = sweep_fixture();
        let tenant = tenant();
        let open = SubmissionId::generate("purge-open");
        backend
            .create_submission(&tenant, &open, None)
            .await
            .unwrap();
        let done = seed_completed_submission(&backend, &tenant, true).await;
        let future = Utc::now() + chrono::Duration::hours(1);

        // In-progress: refused, nothing deleted.
        assert!(
            !backend
                .purge_submission(&tenant, &open, future)
                .await
                .unwrap()
        );
        // Too recent for the cutoff: refused.
        let past = Utc::now() - chrono::Duration::hours(1);
        assert!(
            !backend
                .purge_submission(&tenant, &done, past)
                .await
                .unwrap()
        );
        assert_eq!(submit_table_counts(&backend, &tenant), [2, 1, 1]);

        assert!(
            backend
                .purge_submission(&tenant, &done, future)
                .await
                .unwrap()
        );
        assert!(
            !backend
                .purge_submission(&tenant, &done, future)
                .await
                .unwrap()
        );
        assert_eq!(submit_table_counts(&backend, &tenant), [1, 0, 0]);
    }

    /// Deliberately fails a compact set of input URLs while the manifest still
    /// fetches normally, so source-ordinal error receipts can be checked.
    struct SelectiveFailureFetcher {
        inner: MockFetcher,
        failing_urls: std::collections::BTreeSet<String>,
    }

    #[async_trait]
    impl SubmitInputFetcher for SelectiveFailureFetcher {
        async fn fetch_manifest(
            &self,
            tenant: &crate::tenant::TenantId,
            owner: Option<&str>,
            url: &str,
            headers: &[(String, String)],
            oauth: &[String],
            encryption_key: Option<&Value>,
        ) -> StorageResult<RemoteManifest> {
            self.inner
                .fetch_manifest(tenant, owner, url, headers, oauth, encryption_key)
                .await
        }

        async fn open_file_stream(
            &self,
            tenant: &crate::tenant::TenantId,
            owner: Option<&str>,
            url: &str,
            headers: &[(String, String)],
            requires_access_token: bool,
            oauth: &[String],
            encryption_key: Option<&Value>,
        ) -> StorageResult<(Box<dyn tokio::io::AsyncBufRead + Send + Unpin>, Option<u64>)> {
            if self.failing_urls.contains(url) {
                return Err(StorageError::Backend(
                    crate::error::BackendError::Internal {
                        backend_name: "bulk-submit-worker-test".to_string(),
                        message: "unavailable input".to_string(),
                        source: None,
                    },
                ));
            }
            self.inner
                .open_file_stream(
                    tenant,
                    owner,
                    url,
                    headers,
                    requires_access_token,
                    oauth,
                    encryption_key,
                )
                .await
        }

        async fn file_size(
            &self,
            tenant: &crate::tenant::TenantId,
            owner: Option<&str>,
            url: &str,
            headers: &[(String, String)],
            requires_access_token: bool,
            oauth: &[String],
        ) -> StorageResult<Option<u64>> {
            self.inner
                .file_size(tenant, owner, url, headers, requires_access_token, oauth)
                .await
        }
    }

    /// Slows only artifact finalization, exercising the worker's live keeper.
    struct SlowFinalize {
        inner: Arc<LocalFsOutputStore>,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl ExportOutputStore for SlowFinalize {
        async fn open_writer(
            &self,
            key: &ExportPartKey,
        ) -> StorageResult<crate::core::bulk_export_output::ExportPartWriter> {
            self.inner.open_writer(key).await
        }

        async fn finalize_part(
            &self,
            key: &ExportPartKey,
            writer: crate::core::bulk_export_output::ExportPartWriter,
        ) -> StorageResult<crate::core::bulk_export_output::FinalizedPart> {
            self.entered.notify_one();
            self.release.notified().await;
            self.inner.finalize_part(key, writer).await
        }

        async fn download_url(
            &self,
            key: &ExportPartKey,
            ttl: Duration,
        ) -> StorageResult<crate::core::bulk_export_output::DownloadUrl> {
            self.inner.download_url(key, ttl).await
        }

        async fn open_reader(
            &self,
            key: &ExportPartKey,
        ) -> StorageResult<std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>> {
            self.inner.open_reader(key).await
        }

        async fn delete_job_outputs(
            &self,
            tenant: &TenantContext,
            job_id: &crate::core::ExportJobId,
        ) -> StorageResult<()> {
            self.inner.delete_job_outputs(tenant, job_id).await
        }
    }

    /// One phase reading: the counters a status poll would have seen, without
    /// the label saying which fetcher call it was taken during.
    type PhaseReading = (Option<ManifestPhase>, u64, u64);

    /// A [`PhaseReading`] tagged with that label.
    type LabelledPhaseReading = (String, Option<ManifestPhase>, u64, u64);

    /// Wraps a [`MockFetcher`] and, on every call the worker makes, reads back
    /// the phase the worker persisted just before it — so a test can assert
    /// what a *concurrent status poll* would have seen, rather than only the
    /// residue left behind at the end of the run.
    struct PhaseSpyFetcher {
        inner: MockFetcher,
        backend: Arc<SqliteBackend>,
        tenant: TenantContext,
        sub_id: SubmissionId,
        seen: std::sync::Mutex<Vec<LabelledPhaseReading>>,
    }

    impl PhaseSpyFetcher {
        async fn observe(&self, during: &str) {
            let manifests = self
                .backend
                .list_manifests(&self.tenant, &self.sub_id)
                .await
                .unwrap();
            let m = &manifests[0];
            self.seen.lock().unwrap().push((
                during.to_string(),
                m.phase,
                m.files_done,
                m.files_total,
            ));
        }

        fn phases_during(&self, during: &str) -> Vec<PhaseReading> {
            self.seen
                .lock()
                .unwrap()
                .iter()
                .filter(|(w, _, _, _)| w == during)
                .map(|(_, p, d, t)| (*p, *d, *t))
                .collect()
        }
    }

    #[async_trait]
    impl SubmitInputFetcher for PhaseSpyFetcher {
        async fn fetch_manifest(
            &self,
            tenant: &crate::tenant::TenantId,
            owner: Option<&str>,
            url: &str,
            headers: &[(String, String)],
            oauth: &[String],
            encryption_key: Option<&Value>,
        ) -> StorageResult<RemoteManifest> {
            self.observe("fetch_manifest").await;
            self.inner
                .fetch_manifest(tenant, owner, url, headers, oauth, encryption_key)
                .await
        }

        async fn open_file_stream(
            &self,
            tenant: &crate::tenant::TenantId,
            owner: Option<&str>,
            url: &str,
            headers: &[(String, String)],
            requires_access_token: bool,
            oauth: &[String],
            encryption_key: Option<&Value>,
        ) -> StorageResult<(Box<dyn tokio::io::AsyncBufRead + Send + Unpin>, Option<u64>)> {
            self.observe("open_file_stream").await;
            self.inner
                .open_file_stream(
                    tenant,
                    owner,
                    url,
                    headers,
                    requires_access_token,
                    oauth,
                    encryption_key,
                )
                .await
        }

        async fn file_size(
            &self,
            tenant: &crate::tenant::TenantId,
            owner: Option<&str>,
            url: &str,
            headers: &[(String, String)],
            requires_access_token: bool,
            oauth: &[String],
        ) -> StorageResult<Option<u64>> {
            let size = self
                .inner
                .file_size(tenant, owner, url, headers, requires_access_token, oauth)
                .await;
            self.observe("file_size").await;
            size
        }
    }

    fn tenant() -> TenantContext {
        TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access())
    }

    /// #953: everything before the first NDJSON batch used to poll as a flat
    /// `0%`. The worker must now publish a phase at each pre-ingest step, so
    /// the status endpoint has something to report during that window.
    #[tokio::test]
    async fn test_worker_reports_its_pre_ingest_phases() {
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let output = Arc::new(LocalFsOutputStore::new(
            tmp.path().to_path_buf(),
            "http://localhost:8080",
        ));

        let tenant = tenant();
        let sub_id = SubmissionId::generate("mock-system");
        backend
            .create_submission(&tenant, &sub_id, None)
            .await
            .unwrap();
        backend
            .add_manifest(
                &tenant,
                &sub_id,
                Some("http://provider/manifest.json"),
                None,
            )
            .await
            .unwrap();

        // Distinct resource types: the fan-out assumes a manifest's files do
        // not collide on type.
        let types = ["Patient", "Observation", "Condition"];
        let mut files = std::collections::HashMap::new();
        let mut output_files = Vec::new();
        for ty in types {
            let url = format!("http://provider/{ty}.ndjson");
            files.insert(
                url.clone(),
                format!("{{\"resourceType\":\"{ty}\",\"id\":\"x1\"}}\n").into_bytes(),
            );
            output_files.push(RemoteFile {
                resource_type: Some(ty.to_string()),
                url,
                count: None,
            });
        }
        let fetcher = Arc::new(PhaseSpyFetcher {
            inner: MockFetcher {
                files,
                manifest: RemoteManifest {
                    requires_access_token: false,
                    output: output_files,
                    deleted: vec![],
                },
            },
            backend: backend.clone(),
            tenant: tenant.clone(),
            sub_id: sub_id.clone(),
            seen: std::sync::Mutex::new(Vec::new()),
        });

        let worker = DefaultSubmitWorker::new(
            backend.clone(),
            fetcher.clone(),
            output,
            WorkerId::new("phase-worker"),
        );
        let lease = backend
            .claim_next_manifest(&WorkerId::new("phase-worker"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .expect("claimable manifest");
        worker.run_job(lease).await.unwrap();

        // While the remote manifest downloads, the phase says so — and carries
        // no file counts, because the `output` array is still unread.
        assert_eq!(
            fetcher.phases_during("fetch_manifest"),
            vec![(Some(ManifestPhase::ReadingManifest), 0, 0)],
            "the manifest fetch must report `reading-manifest`"
        );

        // Each HEAD advances `files_done` against the now-known denominator,
        // which is what turns a silent pre-size into `sizing N of M files`.
        // The counts run 0..2 rather than 1..3 because the spy reads the row
        // from inside the HEAD, i.e. just *before* the worker records that
        // file's own increment: what it captures is the run of distinct values
        // a status poll could have landed on mid-pre-size.
        assert_eq!(
            fetcher.phases_during("file_size"),
            vec![
                (Some(ManifestPhase::Sizing), 0, 3),
                (Some(ManifestPhase::Sizing), 1, 3),
                (Some(ManifestPhase::Sizing), 2, 3),
            ],
            "pre-sizing must count files against the manifest's output total"
        );

        // Opening a file reports `downloading`, restarting the counter — which
        // is why the phase write overwrites rather than accumulating.
        let downloads = fetcher.phases_during("open_file_stream");
        assert_eq!(downloads.len(), 3);
        for (i, (phase, done, total)) in downloads.iter().enumerate() {
            assert_eq!(*phase, Some(ManifestPhase::Downloading));
            assert_eq!(*done, i as u64 + 1);
            assert_eq!(*total, 3);
        }

        // Once the fan-out drains, the phase flips to `downloaded` with the
        // counter pinned at the total (#1218). It outlives the run; the status
        // endpoint keeps a stale one harmless by letting the byte/entry
        // counters outrank it.
        let manifests = backend.list_manifests(&tenant, &sub_id).await.unwrap();
        assert_eq!(manifests[0].phase, Some(ManifestPhase::Downloaded));
        assert_eq!(manifests[0].files_done, 3);
        assert_eq!(manifests[0].files_total, 3);
    }

    /// The pre-size HEADs run `file_concurrency` at a time (#953). Correctness
    /// must not depend on that: the denominator is the sum the serial loop
    /// produced, no matter what order the responses land in.
    #[tokio::test]
    async fn test_presizing_is_correct_with_file_concurrency() {
        for independent in [false, true] {
            let backend = Arc::new(SqliteBackend::in_memory().unwrap());
            backend.init_schema().unwrap();
            let tmp = tempfile::tempdir().unwrap();
            let output = Arc::new(LocalFsOutputStore::new(
                tmp.path().to_path_buf(),
                "http://localhost:8080",
            ));

            let tenant = tenant();
            let sub_id = SubmissionId::generate("mock-system");
            backend
                .create_submission(&tenant, &sub_id, None)
                .await
                .unwrap();
            backend
                .add_manifest(
                    &tenant,
                    &sub_id,
                    Some("http://provider/manifest.json"),
                    None,
                )
                .await
                .unwrap();

            let types = [
                "Patient",
                "Observation",
                "Condition",
                "Encounter",
                "Procedure",
                "Immunization",
            ];
            let mut files = std::collections::HashMap::new();
            let mut output_files = Vec::new();
            let mut expected: u64 = 0;
            for (i, ty) in types.iter().enumerate() {
                let url = format!("http://provider/{ty}.ndjson");
                // Different lengths per file, so a dropped or double-counted HEAD
                // cannot coincidentally still sum to `expected`.
                let body = format!("{{\"resourceType\":\"{ty}\",\"id\":\"c{i}\"}}\n");
                expected += body.len() as u64;
                files.insert(url.clone(), body.into_bytes());
                output_files.push(RemoteFile {
                    resource_type: Some((*ty).to_string()),
                    url,
                    count: None,
                });
            }
            let fetcher = Arc::new(MockFetcher {
                files,
                manifest: RemoteManifest {
                    requires_access_token: false,
                    output: output_files,
                    deleted: vec![],
                },
            });

            let worker = with_test_file_scheduling(
                DefaultSubmitWorker::new(
                    backend.clone(),
                    fetcher,
                    output,
                    WorkerId::new("concurrent-presize"),
                ),
                independent,
                4,
            );
            let lease = backend
                .claim_next_manifest(
                    &WorkerId::new("concurrent-presize"),
                    StdDuration::from_secs(60),
                )
                .await
                .unwrap()
                .expect("claimable manifest");
            worker.run_job(lease).await.unwrap();

            let manifests = backend.list_manifests(&tenant, &sub_id).await.unwrap();
            assert_eq!(
                manifests[0].bytes_total, expected,
                "concurrent HEADs must sum to the same denominator as the serial loop"
            );
            assert_eq!(manifests[0].bytes_processed, expected);
            assert_eq!(manifests[0].files_total, types.len() as u64);
        }
    }

    #[tokio::test]
    async fn test_worker_ingests_output_and_records_artifacts() {
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let output = Arc::new(LocalFsOutputStore::new(
            tmp.path().to_path_buf(),
            "http://localhost:8080",
        ));

        let tenant = tenant();
        let sub_id = SubmissionId::generate("mock-system");
        backend
            .create_submission(&tenant, &sub_id, None)
            .await
            .unwrap();
        backend
            .add_manifest(
                &tenant,
                &sub_id,
                Some("http://provider/manifest.json"),
                None,
            )
            .await
            .unwrap();

        let ndjson = concat!(
            "{\"resourceType\":\"Patient\",\"id\":\"p1\",\"name\":[{\"family\":\"A\"}]}\n",
            "{\"resourceType\":\"Patient\",\"name\":[{\"family\":\"B\"}]}\n"
        );
        let mut files = std::collections::HashMap::new();
        files.insert(
            "http://provider/patient.ndjson".to_string(),
            ndjson.as_bytes().to_vec(),
        );
        let fetcher = Arc::new(MockFetcher {
            files,
            manifest: RemoteManifest {
                requires_access_token: false,
                output: vec![RemoteFile {
                    resource_type: Some("Patient".to_string()),
                    url: "http://provider/patient.ndjson".to_string(),
                    count: Some(2),
                }],
                deleted: vec![],
            },
        });

        let worker = DefaultSubmitWorker::new(
            backend.clone(),
            fetcher,
            output,
            WorkerId::new("test-worker"),
        );

        let lease = backend
            .claim_next_manifest(&WorkerId::new("test-worker"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .expect("claimable manifest");
        worker.run_job(lease).await.unwrap();

        let manifests = backend.list_manifests(&tenant, &sub_id).await.unwrap();
        let manifest_id = manifests[0].manifest_id.clone();

        // Both Patients ingested (one with id, one assigned a new id).
        let counts = backend
            .get_entry_counts(&tenant, &sub_id, &manifest_id)
            .await
            .unwrap();
        assert_eq!(counts.success, 2);

        // Manifest marked completed.
        assert_eq!(
            manifests[0].status,
            crate::core::bulk_submit::ManifestStatus::Completed
        );

        // Byte progress reached the file's full advertised size.
        assert_eq!(manifests[0].bytes_total, ndjson.len() as u64);
        assert_eq!(manifests[0].bytes_processed, ndjson.len() as u64);
    }

    /// Records every [`WriteEvent`] the worker reports (#1078).
    #[derive(Default)]
    struct RecordingWriteObserver {
        events: std::sync::Mutex<Vec<WriteEvent>>,
    }

    impl WriteObserver for RecordingWriteObserver {
        fn on_write(&self, event: &WriteEvent) {
            self.events.lock().unwrap().push(event.clone());
        }
    }

    impl RecordingWriteObserver {
        /// `(tenant, type, created, updated, deleted)` per reported Counts
        /// event, in report order. Any other event kind fails the test.
        fn counts(&self) -> Vec<(String, String, u64, u64, u64)> {
            self.events
                .lock()
                .unwrap()
                .iter()
                .map(|event| match event {
                    WriteEvent::Counts {
                        tenant,
                        resource_type,
                        created,
                        updated,
                        deleted,
                        origin,
                        ..
                    } => {
                        assert_eq!(*origin, WriteOrigin::BulkSubmit);
                        (
                            tenant.as_str().to_string(),
                            resource_type.clone(),
                            *created,
                            *updated,
                            *deleted,
                        )
                    }
                    other => panic!("unexpected write event {other:?}"),
                })
                .collect()
        }
    }

    /// `n` Patients with ids `{prefix}-0..n`, one per line.
    fn patient_lines(prefix: &str, n: usize) -> String {
        (0..n)
            .map(|i| format!("{{\"resourceType\":\"Patient\",\"id\":\"{prefix}-{i}\"}}\n"))
            .collect()
    }

    /// A file store whose streams end in a read error once their bytes run
    /// out — a connection dropped part-way through a file.
    struct BrokenTailFetcher(MockFetcher);

    /// Fails every read: the broken tail of a [`BrokenTailFetcher`] stream.
    struct BrokenTail;

    impl tokio::io::AsyncRead for BrokenTail {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Err(std::io::Error::other("connection reset")))
        }
    }

    #[async_trait]
    impl SubmitInputFetcher for BrokenTailFetcher {
        async fn fetch_manifest(
            &self,
            tenant: &crate::tenant::TenantId,
            owner: Option<&str>,
            url: &str,
            headers: &[(String, String)],
            oauth: &[String],
            encryption_key: Option<&Value>,
        ) -> StorageResult<RemoteManifest> {
            self.0
                .fetch_manifest(tenant, owner, url, headers, oauth, encryption_key)
                .await
        }

        async fn open_file_stream(
            &self,
            _tenant: &crate::tenant::TenantId,
            _owner: Option<&str>,
            url: &str,
            _headers: &[(String, String)],
            _requires_access_token: bool,
            _oauth: &[String],
            _encryption_key: Option<&Value>,
        ) -> StorageResult<(Box<dyn tokio::io::AsyncBufRead + Send + Unpin>, Option<u64>)> {
            use tokio::io::AsyncReadExt;
            let data = self.0.files.get(url).cloned().unwrap_or_default();
            Ok((
                Box::new(tokio::io::BufReader::new(
                    std::io::Cursor::new(data).chain(BrokenTail),
                )),
                None,
            ))
        }
    }

    /// Adds a manifest to `sub_id`, claims it, and runs it with `observer`.
    async fn run_observed_manifest(
        backend: &Arc<SqliteBackend>,
        fetcher: Arc<dyn SubmitInputFetcher>,
        tenant: &TenantContext,
        sub_id: &SubmissionId,
        manifest_url: &str,
        observer: Arc<RecordingWriteObserver>,
    ) {
        backend
            .add_manifest(tenant, sub_id, Some(manifest_url), None)
            .await
            .unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let output = Arc::new(LocalFsOutputStore::new(
            tmp.path().to_path_buf(),
            "http://localhost:8080",
        ));
        let worker = DefaultSubmitWorker::new(
            backend.clone(),
            fetcher,
            output,
            WorkerId::new("test-worker"),
        )
        .with_write_observer(Some(observer));
        let lease = backend
            .claim_next_manifest(&WorkerId::new("test-worker"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .expect("claimable manifest");
        worker.run_job(lease).await.unwrap();
    }

    fn observed_manifest(
        files: Vec<(&str, String)>,
        output: Vec<(&str, &str)>,
        deleted: Option<&str>,
    ) -> MockFetcher {
        MockFetcher {
            files: files
                .into_iter()
                .map(|(url, data)| (url.to_string(), data.into_bytes()))
                .collect(),
            manifest: RemoteManifest {
                requires_access_token: false,
                output: output
                    .into_iter()
                    .map(|(ty, url)| RemoteFile {
                        resource_type: Some(ty.to_string()),
                        url: url.to_string(),
                        count: None,
                    })
                    .collect(),
                deleted: deleted
                    .map(|url| {
                        vec![RemoteFile {
                            resource_type: None,
                            url: url.to_string(),
                            count: None,
                        }]
                    })
                    .unwrap_or_default(),
            },
        }
    }

    /// #1078: the worker reports every committed batch — one Counts event per
    /// type per batch, with the batch's own creates — and every successful
    /// removal of a `deleted` file on its own.
    #[tokio::test]
    async fn test_worker_reports_each_committed_batch_and_each_delete() {
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tenant = tenant();
        let sub_id = SubmissionId::generate("mock-system");
        backend
            .create_submission(&tenant, &sub_id, None)
            .await
            .unwrap();

        // 250 Patients: three batches at the worker's batch size of 100.
        let mut patients = patient_lines("p", 250);
        // Rejected by the stream (wrong type): in no batch, never a success.
        patients.push_str("{\"resourceType\":\"Observation\",\"id\":\"o-wrong\"}\n");
        let observations = "{\"resourceType\":\"Observation\",\"id\":\"o1\",\"status\":\"final\",\"code\":{\"text\":\"x\"}}\n".to_string();
        let deleted = concat!(
            "{\"resourceType\":\"Patient\",\"id\":\"p-1\"}\n",
            "{\"resourceType\":\"Patient\",\"id\":\"p-2\"}\n",
            // Never existed: its delete fails and is not reported.
            "{\"resourceType\":\"Patient\",\"id\":\"missing\"}\n"
        )
        .to_string();
        let fetcher = Arc::new(observed_manifest(
            vec![
                ("http://provider/patient.ndjson", patients),
                ("http://provider/observation.ndjson", observations),
                ("http://provider/deleted.ndjson", deleted),
            ],
            vec![
                ("Patient", "http://provider/patient.ndjson"),
                ("Observation", "http://provider/observation.ndjson"),
            ],
            Some("http://provider/deleted.ndjson"),
        ));

        let observer = Arc::new(RecordingWriteObserver::default());
        run_observed_manifest(
            &backend,
            fetcher,
            &tenant,
            &sub_id,
            "http://provider/manifest.json",
            observer.clone(),
        )
        .await;

        let t = || "t1".to_string();
        let p = || "Patient".to_string();
        assert_eq!(
            observer.counts(),
            vec![
                (t(), p(), 100, 0, 0),
                (t(), p(), 100, 0, 0),
                (t(), p(), 50, 0, 0),
                (t(), "Observation".to_string(), 1, 0, 0),
                (t(), p(), 0, 0, 1),
                (t(), p(), 0, 0, 1),
            ],
            "one event per committed batch per type, then one per removal"
        );
    }

    /// #1078: ids that already exist — a second run of the same data, as a
    /// reclaimed manifest re-walking its files does — report as updates, so the
    /// live counts do not count those resources twice.
    #[tokio::test]
    async fn test_worker_reports_reingested_ids_as_updates() {
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tenant = tenant();
        let sub_id = SubmissionId::generate("mock-system");
        backend
            .create_submission(&tenant, &sub_id, None)
            .await
            .unwrap();
        let fetcher = || -> Arc<dyn SubmitInputFetcher> {
            Arc::new(observed_manifest(
                vec![("http://provider/patient.ndjson", patient_lines("r", 150))],
                vec![("Patient", "http://provider/patient.ndjson")],
                None,
            ))
        };

        let first = Arc::new(RecordingWriteObserver::default());
        run_observed_manifest(
            &backend,
            fetcher(),
            &tenant,
            &sub_id,
            "http://provider/manifest-1.json",
            first.clone(),
        )
        .await;
        let second = Arc::new(RecordingWriteObserver::default());
        run_observed_manifest(
            &backend,
            fetcher(),
            &tenant,
            &sub_id,
            "http://provider/manifest-2.json",
            second.clone(),
        )
        .await;

        let t = || "t1".to_string();
        let p = || "Patient".to_string();
        assert_eq!(
            first.counts(),
            vec![(t(), p(), 100, 0, 0), (t(), p(), 50, 0, 0)]
        );
        assert_eq!(
            second.counts(),
            vec![(t(), p(), 0, 100, 0), (t(), p(), 0, 50, 0)],
            "re-ingested ids are updates, not creates"
        );
        assert_eq!(backend.count(&tenant, Some("Patient")).await.unwrap(), 150);
    }

    /// #1078: a file whose stream breaks part-way still reports the batches it
    /// committed before the break — the file-level failure does not erase them.
    #[tokio::test]
    async fn test_worker_reports_batches_committed_before_a_file_fails() {
        for independent in [false, true] {
            let backend = Arc::new(SqliteBackend::in_memory().unwrap());
            backend.init_schema().unwrap();
            let tenant = tenant();
            let sub_id = SubmissionId::generate("mock-system");
            backend
                .create_submission(&tenant, &sub_id, None)
                .await
                .unwrap();
            // Two full batches commit; the third is still filling when the read
            // error surfaces and fails the file.
            // A presigned URL: its signature must not reach the manifest (#1127).
            let url = "http://provider/patient.ndjson?X-Amz-Signature=secret";
            let fetcher = Arc::new(BrokenTailFetcher(observed_manifest(
                vec![(url, patient_lines("b", 250))],
                vec![("Patient", url)],
                None,
            )));

            let observer = Arc::new(RecordingWriteObserver::default());
            // Inlined instead of `run_observed_manifest` so the output store — and
            // with it the published artifacts — outlives the run and can be read
            // back below.
            backend
                .add_manifest(
                    &tenant,
                    &sub_id,
                    Some("http://provider/manifest.json"),
                    None,
                )
                .await
                .unwrap();
            let tmp = tempfile::tempdir().unwrap();
            let output = Arc::new(LocalFsOutputStore::new(
                tmp.path().to_path_buf(),
                "http://localhost:8080",
            ));
            let worker = with_test_file_scheduling(
                DefaultSubmitWorker::new(
                    backend.clone(),
                    fetcher,
                    output.clone(),
                    WorkerId::new("test-worker"),
                )
                .with_write_observer(Some(observer.clone())),
                independent,
                2,
            );
            let lease = backend
                .claim_next_manifest(&WorkerId::new("test-worker"), StdDuration::from_secs(60))
                .await
                .unwrap()
                .expect("claimable manifest");
            worker.run_job(lease).await.unwrap();

            let t = || "t1".to_string();
            let p = || "Patient".to_string();
            assert_eq!(
                observer.counts(),
                vec![(t(), p(), 100, 0, 0), (t(), p(), 100, 0, 0)],
                "the committed batches are reported even though the file failed"
            );
            assert_eq!(
                backend.count(&tenant, Some("Patient")).await.unwrap(),
                200,
                "and they are exactly what storage holds"
            );

            // #1127: 50 of the file's 250 Patients never reached storage, so the
            // manifest must not read `completed`, and its message says why without
            // leaking the URL's signature.
            let manifests = backend.list_manifests(&tenant, &sub_id).await.unwrap();
            assert_eq!(manifests[0].status, ManifestStatus::Failed);
            let message: Option<String> = backend
                .get_connection()
                .unwrap()
                .query_row(
                    "SELECT publication_error_message FROM bulk_manifests
                 WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3",
                    params![
                        tenant.tenant_id().as_str(),
                        sub_id.submitter,
                        sub_id.submission_id
                    ],
                    |row| row.get(0),
                )
                .unwrap();
            let message = message.expect("a failed manifest carries its error message");
            assert!(message.contains("1 of 1 input file(s)"), "{message}");
            assert!(message.contains("connection reset"), "{message}");
            assert!(
                message.contains("http://provider/patient.ndjson?[redacted]"),
                "{message}"
            );
            assert!(!message.contains("secret"), "{message}");
            let rows = backend.list_submit_files(&tenant, &sub_id).await.unwrap();
            assert!(
                rows.iter().any(|row| row.file_type == "output"),
                "the committed batches' receipts are still published"
            );

            // #1127: the broken file is *one* error artifact. It used to also be
            // summarized as an uncaptured entry failure, so the status manifest
            // showed two outcomes for a single broken file — the second of them
            // claiming a resource "could not be parsed" when none had been.
            let errors = rows
                .iter()
                .filter(|row| row.file_type == "error")
                .collect::<Vec<_>>();
            assert_eq!(errors.len(), 1, "one broken file, one error artifact");
            let error = errors[0];
            assert_eq!(error.count_severity, Some(json!({"error": 1})));
            let key = ExportPartKey {
                tenant_id: tenant.tenant_id().as_str().to_string(),
                job_id: submission_output_job_id(&sub_id),
                resource_type: error.file_path.clone(),
                file_type: error.file_type.clone(),
                part_index: error.part_index,
                fencing_token: error.fencing_token,
            };
            let mut reader = output.open_reader(&key).await.unwrap();
            let mut bytes = Vec::new();
            tokio::io::AsyncReadExt::read_to_end(&mut reader, &mut bytes)
                .await
                .unwrap();
            let outcome: Value =
                serde_json::from_str(std::str::from_utf8(&bytes).unwrap()).unwrap();
            let diagnostics = outcome["issue"][0]["diagnostics"].as_str().unwrap();
            assert!(
                diagnostics.starts_with("failed to ingest file "),
                "{diagnostics}"
            );
            assert!(diagnostics.contains("connection reset"), "{diagnostics}");
        }
    }

    /// A `deleted` file whose stream breaks mid-body fails the manifest instead
    /// of ending as if the file were complete (#1127).
    #[tokio::test]
    async fn test_worker_fails_the_manifest_when_a_deleted_file_breaks() {
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tenant = tenant();
        let sub_id = SubmissionId::generate("mock-system");
        backend
            .create_submission(&tenant, &sub_id, None)
            .await
            .unwrap();
        let fetcher = Arc::new(BrokenTailFetcher(observed_manifest(
            vec![(
                "http://provider/deleted.ndjson",
                "{\"resourceType\":\"Patient\",\"id\":\"gone\"}\n".to_string(),
            )],
            vec![],
            Some("http://provider/deleted.ndjson"),
        )));
        run_observed_manifest(
            &backend,
            fetcher,
            &tenant,
            &sub_id,
            "http://provider/manifest.json",
            Arc::new(RecordingWriteObserver::default()),
        )
        .await;

        let manifests = backend.list_manifests(&tenant, &sub_id).await.unwrap();
        assert_eq!(manifests[0].status, ManifestStatus::Failed);
    }

    /// `HFS_BULK_SUBMIT_BATCH_SIZE` reaches the ingest (#1127): it was parsed
    /// and then dropped, so every run committed batches of the engine default.
    #[tokio::test]
    async fn test_worker_honours_its_batch_size() {
        for independent in [false, true] {
            let backend = Arc::new(SqliteBackend::in_memory().unwrap());
            backend.init_schema().unwrap();
            let tenant = tenant();
            let sub_id = SubmissionId::generate("mock-system");
            backend
                .create_submission(&tenant, &sub_id, None)
                .await
                .unwrap();
            backend
                .add_manifest(
                    &tenant,
                    &sub_id,
                    Some("http://provider/manifest.json"),
                    None,
                )
                .await
                .unwrap();
            let fetcher = Arc::new(observed_manifest(
                vec![("http://provider/patient.ndjson", patient_lines("bs", 120))],
                vec![("Patient", "http://provider/patient.ndjson")],
                None,
            ));
            let tmp = tempfile::tempdir().unwrap();
            let output = Arc::new(LocalFsOutputStore::new(
                tmp.path().to_path_buf(),
                "http://localhost:8080",
            ));
            let observer = Arc::new(RecordingWriteObserver::default());
            let worker = with_test_file_scheduling(
                DefaultSubmitWorker::new(
                    backend.clone(),
                    fetcher,
                    output,
                    WorkerId::new("batch-size-worker"),
                )
                .with_write_observer(Some(observer.clone()))
                .with_batch_size(50),
                independent,
                2,
            );
            let lease = backend
                .claim_next_manifest(
                    &WorkerId::new("batch-size-worker"),
                    StdDuration::from_secs(60),
                )
                .await
                .unwrap()
                .expect("claimable manifest");
            worker.run_job(lease).await.unwrap();

            let batches: Vec<u64> = observer.counts().iter().map(|c| c.2).collect();
            assert_eq!(batches, vec![50, 50, 20]);
            let manifests = backend.list_manifests(&tenant, &sub_id).await.unwrap();
            assert_eq!(manifests[0].status, ManifestStatus::Completed);
        }
    }

    #[test]
    fn test_manifest_failure_message_names_the_first_file_and_the_rest() {
        assert_eq!(manifest_failure_message(&[], 3), None);
        let one = vec![("http://p/a.ndjson".to_string(), "reset".to_string())];
        assert_eq!(
            manifest_failure_message(&one, 3).unwrap(),
            "1 of 3 input file(s) could not be ingested completely; the import is partial. \
             First: http://p/a.ndjson: reset"
        );
        let two = vec![
            ("http://p/a.ndjson".to_string(), "reset".to_string()),
            ("http://p/b.ndjson".to_string(), "timeout".to_string()),
        ];
        let message = manifest_failure_message(&two, 3).unwrap();
        assert!(message.starts_with("2 of 3 input file(s)"), "{message}");
        assert!(message.ends_with("reset (and 1 more)"), "{message}");
    }

    #[test]
    fn test_deferred_reindex_types_follow_how_the_manifest_was_indexed() {
        let files = vec![
            RemoteFile {
                resource_type: Some("Patient".to_string()),
                url: "http://p/a".to_string(),
                count: None,
            },
            RemoteFile {
                resource_type: Some("Observation".to_string()),
                url: "http://p/b".to_string(),
                count: None,
            },
        ];
        let inline = IngestSyncReport::default();
        assert_eq!(deferred_reindex_types(false, &files, &inline), None);
        assert_eq!(
            deferred_reindex_types(true, &files, &inline),
            Some(vec!["Observation".to_string(), "Patient".to_string()])
        );
        let clean_sink = IngestSyncReport {
            indexed_during_ingest: true,
            ..IngestSyncReport::default()
        };
        assert_eq!(
            deferred_reindex_types(true, &files, &clean_sink),
            Some(vec![])
        );
        let rejecting_sink = IngestSyncReport {
            indexed_during_ingest: true,
            rejected_types: vec!["Patient".to_string()],
            ..IngestSyncReport::default()
        };
        // #939: a sink that named its rejected resources gets exactly those
        // back, deduplicated and sorted; without names, the types.
        let named = IngestSyncReport {
            indexed_during_ingest: true,
            rejected_types: vec!["Patient".to_string(), "Provenance".to_string()],
            rejected: vec![
                crate::search::ResourceRef::new("Provenance", "prov-2"),
                crate::search::ResourceRef::new("Patient", "p-1"),
                crate::search::ResourceRef::new("Provenance", "prov-2"),
            ],
            ..IngestSyncReport::default()
        };
        let scope = deferred_reindex_scope(false, &files, &named).unwrap();
        assert_eq!(
            scope,
            DeferredReindexScope::Resources(vec![
                crate::search::ResourceRef::new("Patient", "p-1"),
                crate::search::ResourceRef::new("Provenance", "prov-2"),
            ])
        );
        assert_eq!(
            scope.types(),
            vec!["Patient".to_string(), "Provenance".to_string()]
        );
        assert!(!scope.is_empty());
        assert_eq!(
            deferred_reindex_scope(false, &files, &rejecting_sink),
            Some(DeferredReindexScope::Types(vec!["Patient".to_string()]))
        );
        // A run that resumed an undrained earlier run rebuilds every type
        // the manifest ingested, even with ingest-time indexing on and a
        // sink that named what it rejected (combined-stack review ES F2).
        let resumed = IngestSyncReport {
            indexed_during_ingest: true,
            earlier_run_undrained: true,
            rejected_types: vec!["Patient".to_string()],
            rejected: vec![crate::search::ResourceRef::new("Patient", "p-1")],
            ..IngestSyncReport::default()
        };
        assert_eq!(
            deferred_reindex_scope(false, &files, &resumed),
            Some(DeferredReindexScope::Types(vec![
                "Observation".to_string(),
                "Patient".to_string()
            ]))
        );
        assert_eq!(
            deferred_reindex_scope(true, &files, &clean_sink),
            Some(DeferredReindexScope::Types(vec![]))
        );
        assert_eq!(
            deferred_reindex_scope(true, &files, &inline),
            Some(DeferredReindexScope::Types(vec![
                "Observation".to_string(),
                "Patient".to_string()
            ]))
        );
        assert_eq!(
            deferred_reindex_types(false, &files, &rejecting_sink),
            Some(vec!["Patient".to_string()])
        );
    }

    /// A minimal secondary that rejects `create`/`create_many` for one
    /// hard-coded id, and accepts everything else — the composite-sync half
    /// of the worker tests below.
    ///
    /// `received` tracks every id `create`/`create_or_update` was called
    /// with, by resource type, whether or not it was accepted — the
    /// primary really does hold a rejected resource (only its *search*
    /// indexing failed), so `count` reporting what was received, not just
    /// what was accepted, keeps the rejection test's own index-drift check
    /// from misreporting the rejection `mark_entries_unindexed` already
    /// names. `count_override`, when set, replaces that with a fixed value —
    /// for forcing a drift scenario deterministically.
    struct RejectingSecondary {
        reject_id: &'static str,
        received:
            std::sync::Mutex<std::collections::HashMap<String, std::collections::HashSet<String>>>,
        count_override: Option<u64>,
    }

    impl RejectingSecondary {
        /// A secondary that only rejects `reject_id` and otherwise reports
        /// its real received count.
        fn new(reject_id: &'static str) -> Self {
            Self {
                reject_id,
                received: std::sync::Mutex::new(std::collections::HashMap::new()),
                count_override: None,
            }
        }

        /// A secondary that accepts everything but always reports
        /// `count_override`, to force an index-drift scenario.
        fn with_count_override(count_override: u64) -> Self {
            Self {
                reject_id: "",
                received: std::sync::Mutex::new(std::collections::HashMap::new()),
                count_override: Some(count_override),
            }
        }
    }

    #[async_trait]
    impl ResourceStorage for RejectingSecondary {
        fn backend_name(&self) -> &'static str {
            "rejecting-secondary"
        }

        async fn create(
            &self,
            _tenant: &TenantContext,
            resource_type: &str,
            resource: Value,
            fhir_version: FhirVersion,
        ) -> StorageResult<crate::types::StoredResource> {
            let id = resource
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("?")
                .to_string();
            self.received
                .lock()
                .unwrap()
                .entry(resource_type.to_string())
                .or_default()
                .insert(id.clone());
            if id == self.reject_id {
                return Err(crate::error::StorageError::Backend(
                    crate::error::BackendError::Internal {
                        backend_name: "rejecting-secondary".to_string(),
                        message: format!("secondary rejected {resource_type}/{id}"),
                        source: None,
                    },
                ));
            }
            Ok(crate::types::StoredResource::new(
                resource_type,
                id,
                TenantId::new("t1"),
                resource,
                fhir_version,
            ))
        }

        async fn create_or_update(
            &self,
            _tenant: &TenantContext,
            resource_type: &str,
            id: &str,
            resource: Value,
            fhir_version: FhirVersion,
        ) -> StorageResult<(crate::types::StoredResource, bool)> {
            self.received
                .lock()
                .unwrap()
                .entry(resource_type.to_string())
                .or_default()
                .insert(id.to_string());
            Ok((
                crate::types::StoredResource::new(
                    resource_type,
                    id,
                    TenantId::new("t1"),
                    resource,
                    fhir_version,
                ),
                true,
            ))
        }

        async fn read(
            &self,
            _tenant: &TenantContext,
            _resource_type: &str,
            _id: &str,
        ) -> StorageResult<Option<crate::types::StoredResource>> {
            Ok(None)
        }

        async fn update(
            &self,
            _tenant: &TenantContext,
            current: &crate::types::StoredResource,
            resource: Value,
        ) -> StorageResult<crate::types::StoredResource> {
            Ok(crate::types::StoredResource::new(
                current.resource_type(),
                current.id(),
                TenantId::new("t1"),
                resource,
                current.fhir_version(),
            ))
        }

        async fn delete(
            &self,
            _tenant: &TenantContext,
            _resource_type: &str,
            _id: &str,
        ) -> StorageResult<()> {
            Ok(())
        }

        async fn count(
            &self,
            _tenant: &TenantContext,
            resource_type: Option<&str>,
        ) -> StorageResult<u64> {
            if let Some(n) = self.count_override {
                return Ok(n);
            }
            let ty = resource_type.unwrap_or("");
            Ok(self
                .received
                .lock()
                .unwrap()
                .get(ty)
                .map(|ids| ids.len())
                .unwrap_or(0) as u64)
        }
    }

    /// Reads back a finalized status-manifest artifact's NDJSON lines
    /// directly from [`LocalFsOutputStore`]'s layout (mirrors
    /// `LocalFsOutputStore::part_path`, which is private to that module).
    fn read_submit_file_lines(
        tmp_root: &std::path::Path,
        tenant_id: &str,
        job_id: &str,
        row: &crate::core::bulk_submit_worker::SubmitFileRow,
    ) -> Vec<String> {
        // The on-disk name is keyed by `row.file_path`, the opaque locator
        // `submit_artifact_key` derives from the artifact's full identity
        // (#1045) — not the human-readable `resource_type`, which several
        // rows of the same manifest can share.
        let path = tmp_root.join(tenant_id).join(job_id).join(format!(
            "{}-{}-{}-{}.ndjson",
            row.file_type, row.file_path, row.part_index, row.fencing_token
        ));
        std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(str::to_string)
            .collect()
    }

    /// #1007: a resource the primary ingests but a secondary search index
    /// rejects (after retries) must not read `success` in the manifest's
    /// receipt — its entry result becomes `processing-error` with an
    /// OperationOutcome naming the resource and the `$reindex` repair, and
    /// the manifest still reaches a terminal state.
    #[tokio::test]
    async fn test_worker_reports_unindexed_resources_in_the_receipt() {
        use crate::composite::{CompositeConfig, CompositeStorage, CompositeSubmitJobs};
        use crate::core::BackendKind;
        use crate::core::bulk_submit::BulkEntryOutcome;
        use crate::core::bulk_submit_worker::BulkSubmitJobStore;

        let sqlite = Arc::new(SqliteBackend::in_memory().unwrap());
        sqlite.init_schema().unwrap();
        let config = CompositeConfig::builder()
            .primary("sqlite", BackendKind::Sqlite)
            .search_backend("es", BackendKind::Elasticsearch)
            .sync_mode(crate::composite::config::SyncMode::Synchronous)
            .build()
            .unwrap();
        let mut backends: std::collections::HashMap<String, crate::composite::DynStorage> =
            std::collections::HashMap::new();
        backends.insert(
            "sqlite".to_string(),
            sqlite.clone() as crate::composite::DynStorage,
        );
        backends.insert(
            "es".to_string(),
            Arc::new(RejectingSecondary::new("reject-1")) as crate::composite::DynStorage,
        );
        let composite = Arc::new(CompositeStorage::new(config, backends).unwrap());
        let jobs = Arc::new(CompositeSubmitJobs::new(
            sqlite.clone() as Arc<dyn BulkSubmitJobStore>,
            composite,
        ));

        let tmp = tempfile::tempdir().unwrap();
        let output = Arc::new(LocalFsOutputStore::new(
            tmp.path().to_path_buf(),
            "http://localhost:8080",
        ));

        let tenant = tenant();
        let sub_id = SubmissionId::generate("mock-system");
        jobs.create_submission(&tenant, &sub_id, None)
            .await
            .unwrap();
        jobs.add_manifest(
            &tenant,
            &sub_id,
            Some("http://provider/manifest.json"),
            None,
        )
        .await
        .unwrap();

        let ndjson = concat!(
            "{\"resourceType\":\"Patient\",\"id\":\"ok-1\"}\n",
            "{\"resourceType\":\"Patient\",\"id\":\"reject-1\"}\n"
        );
        let mut files = std::collections::HashMap::new();
        files.insert(
            "http://provider/patient.ndjson".to_string(),
            ndjson.as_bytes().to_vec(),
        );
        let fetcher = Arc::new(MockFetcher {
            files,
            manifest: RemoteManifest {
                requires_access_token: false,
                output: vec![RemoteFile {
                    resource_type: Some("Patient".to_string()),
                    url: "http://provider/patient.ndjson".to_string(),
                    count: Some(2),
                }],
                deleted: vec![],
            },
        });

        let worker = DefaultSubmitWorker::new(
            jobs.clone(),
            fetcher,
            output,
            WorkerId::new("unindexed-worker"),
        );
        let lease = jobs
            .claim_next_manifest(
                &WorkerId::new("unindexed-worker"),
                StdDuration::from_secs(60),
            )
            .await
            .unwrap()
            .expect("claimable manifest");
        worker.run_job(lease).await.unwrap();

        let manifests = jobs.list_manifests(&tenant, &sub_id).await.unwrap();
        assert!(
            manifests[0].status.is_terminal(),
            "the manifest must still reach a terminal state"
        );

        let job_id = submission_output_job_id(&sub_id);
        let tenant_id = tenant.tenant_id().as_str();
        let submit_files = jobs.list_submit_files(&tenant, &sub_id).await.unwrap();

        let output_row = submit_files
            .iter()
            .find(|f| f.file_type == "output" && f.resource_type.as_deref() == Some("Patient"))
            .expect("output receipt for Patient");
        let output_lines =
            read_submit_file_lines(tmp.path(), tenant_id, job_id.as_str(), output_row);
        assert_eq!(
            output_lines,
            vec![serde_json::json!({"reference": "Patient/ok-1"}).to_string()],
            "only the accepted resource is a success receipt"
        );

        let error_row = submit_files
            .iter()
            .find(|f| f.file_type == "error")
            .expect("error receipt for the rejected resource");
        let error_lines = read_submit_file_lines(tmp.path(), tenant_id, job_id.as_str(), error_row);
        assert_eq!(error_lines.len(), 1, "exactly one rejected resource");
        let oo: Value = serde_json::from_str(&error_lines[0]).unwrap();
        assert_eq!(oo["issue"][0]["code"], "incomplete");
        let diagnostics = oo["issue"][0]["diagnostics"].as_str().unwrap();
        assert!(diagnostics.contains("Patient/reject-1"));
        assert!(diagnostics.contains("$reindex"));
        assert_eq!(
            error_row.count_severity,
            Some(serde_json::json!({"error": 1}))
        );

        let counts = jobs
            .get_entry_counts(&tenant, &sub_id, &manifests[0].manifest_id)
            .await
            .unwrap();
        assert_eq!(counts.success, 1);
        assert_eq!(counts.processing_error, 1);
        let page = jobs
            .get_entry_results_page(&tenant, &sub_id, &manifests[0].manifest_id, None, 10, None)
            .await
            .unwrap();
        let rejected = page
            .entries
            .iter()
            .map(|e| &e.result)
            .find(|r| r.resource_id.as_deref() == Some("reject-1"))
            .expect("rejected entry present");
        assert_eq!(rejected.outcome, BulkEntryOutcome::ProcessingError);
    }

    /// #1007: a tenant-wide count mismatch between the primary and a
    /// secondary search index, discovered right after a manifest's sync, is
    /// written to the receipt as a `warning` OperationOutcome naming the
    /// `$reindex` repair — it must not be mistaken for a failed entry: every
    /// ingested resource still reads `success`, and the manifest's
    /// `failed_entries` does not grow.
    #[tokio::test]
    async fn test_worker_writes_drift_as_a_warning_outcome() {
        use crate::composite::{CompositeConfig, CompositeStorage, CompositeSubmitJobs};
        use crate::core::BackendKind;
        use crate::core::bulk_submit_worker::BulkSubmitJobStore;

        let sqlite = Arc::new(SqliteBackend::in_memory().unwrap());
        sqlite.init_schema().unwrap();
        let config = CompositeConfig::builder()
            .primary("sqlite", BackendKind::Sqlite)
            .search_backend("es", BackendKind::Elasticsearch)
            .sync_mode(crate::composite::config::SyncMode::Synchronous)
            .build()
            .unwrap();
        let mut backends: std::collections::HashMap<String, crate::composite::DynStorage> =
            std::collections::HashMap::new();
        backends.insert(
            "sqlite".to_string(),
            sqlite.clone() as crate::composite::DynStorage,
        );
        // Accepts everything but always reports a count of 1, disagreeing
        // with the primary's real count of 2 — forces drift deterministically.
        backends.insert(
            "es".to_string(),
            Arc::new(RejectingSecondary::with_count_override(1)) as crate::composite::DynStorage,
        );
        let composite = Arc::new(CompositeStorage::new(config, backends).unwrap());
        let jobs = Arc::new(CompositeSubmitJobs::new(
            sqlite.clone() as Arc<dyn BulkSubmitJobStore>,
            composite,
        ));

        let tmp = tempfile::tempdir().unwrap();
        let output = Arc::new(LocalFsOutputStore::new(
            tmp.path().to_path_buf(),
            "http://localhost:8080",
        ));

        let tenant = tenant();
        let sub_id = SubmissionId::generate("drift-worker");
        jobs.create_submission(&tenant, &sub_id, None)
            .await
            .unwrap();
        jobs.add_manifest(
            &tenant,
            &sub_id,
            Some("http://provider/manifest.json"),
            None,
        )
        .await
        .unwrap();

        let ndjson = concat!(
            "{\"resourceType\":\"Patient\",\"id\":\"d-1\"}\n",
            "{\"resourceType\":\"Patient\",\"id\":\"d-2\"}\n"
        );
        let mut files = std::collections::HashMap::new();
        files.insert(
            "http://provider/patient.ndjson".to_string(),
            ndjson.as_bytes().to_vec(),
        );
        let fetcher = Arc::new(MockFetcher {
            files,
            manifest: RemoteManifest {
                requires_access_token: false,
                output: vec![RemoteFile {
                    resource_type: Some("Patient".to_string()),
                    url: "http://provider/patient.ndjson".to_string(),
                    count: Some(2),
                }],
                deleted: vec![],
            },
        });

        let worker =
            DefaultSubmitWorker::new(jobs.clone(), fetcher, output, WorkerId::new("drift-worker"));
        let lease = jobs
            .claim_next_manifest(&WorkerId::new("drift-worker"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .expect("claimable manifest");
        worker.run_job(lease).await.unwrap();

        let manifests = jobs.list_manifests(&tenant, &sub_id).await.unwrap();
        assert!(manifests[0].status.is_terminal());
        assert_eq!(
            manifests[0].failed_entries, 0,
            "a drift is a warning, not a failed entry"
        );

        let job_id = submission_output_job_id(&sub_id);
        let tenant_id = tenant.tenant_id().as_str();
        let submit_files = jobs.list_submit_files(&tenant, &sub_id).await.unwrap();

        let output_row = submit_files
            .iter()
            .find(|f| f.file_type == "output" && f.resource_type.as_deref() == Some("Patient"))
            .expect("output receipt for Patient");
        let output_lines =
            read_submit_file_lines(tmp.path(), tenant_id, job_id.as_str(), output_row);
        assert_eq!(
            output_lines.len(),
            2,
            "a drift warning does not remove anything from the receipt"
        );

        let error_row = submit_files
            .iter()
            .find(|f| f.file_type == "error")
            .expect("error artifact carrying the drift warning");
        let error_lines = read_submit_file_lines(tmp.path(), tenant_id, job_id.as_str(), error_row);
        assert_eq!(error_lines.len(), 1, "exactly one drift warning");
        let oo: Value = serde_json::from_str(&error_lines[0]).unwrap();
        assert_eq!(oo["issue"][0]["severity"], "warning");
        assert_eq!(oo["issue"][0]["code"], "incomplete");
        let diagnostics = oo["issue"][0]["diagnostics"].as_str().unwrap();
        assert!(diagnostics.contains("Patient"));
        assert!(diagnostics.contains("primary holds 2"));
        assert!(diagnostics.contains("$reindex"));
        assert_eq!(
            error_row.count_severity,
            Some(serde_json::json!({"warning": 1}))
        );

        let counts = jobs
            .get_entry_counts(&tenant, &sub_id, &manifests[0].manifest_id)
            .await
            .unwrap();
        assert_eq!(counts.success, 2);
        assert_eq!(counts.processing_error, 0);
    }

    /// #903 fast-load: deferred ingestion stores readable resources that are
    /// invisible to search, fires the reindex hook with the manifest's types,
    /// and the real reindex machinery then makes them searchable.
    #[tokio::test]
    async fn test_deferred_indexing_defers_search_and_fires_the_hook() {
        use crate::search::{ReindexOnFinish, ReindexOperation};
        use crate::types::{SearchParamType, SearchParameter, SearchQuery, SearchValue};

        // A data dir gives the tenant a real SearchParameter registry — the
        // reindex half of this test extracts through it.
        let data_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .map(|p| p.join("data"))
            .unwrap();
        let backend = Arc::new(
            SqliteBackend::with_config(
                ":memory:",
                crate::backends::sqlite::SqliteBackendConfig {
                    data_dir: Some(data_dir),
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let output = Arc::new(LocalFsOutputStore::new(
            tmp.path().to_path_buf(),
            "http://localhost:8080",
        ));

        let tenant = tenant();
        let sub_id = SubmissionId::generate("mock-system");
        backend
            .create_submission(&tenant, &sub_id, None)
            .await
            .unwrap();
        let manifest = backend
            .add_manifest(
                &tenant,
                &sub_id,
                Some("http://provider/manifest.json"),
                None,
            )
            .await
            .unwrap();

        let ndjson = "{\"resourceType\":\"Patient\",\"id\":\"defer-1\",\"name\":[{\"family\":\"Deferred\"}]}\n";
        let mut files = std::collections::HashMap::new();
        files.insert(
            "http://provider/patient.ndjson".to_string(),
            ndjson.as_bytes().to_vec(),
        );
        let fetcher = Arc::new(MockFetcher {
            files,
            manifest: RemoteManifest {
                requires_access_token: false,
                output: vec![RemoteFile {
                    resource_type: Some("Patient".to_string()),
                    url: "http://provider/patient.ndjson".to_string(),
                    count: Some(1),
                }],
                deleted: vec![],
            },
        });

        let hook = Arc::new(MockReindexHook {
            calls: std::sync::Mutex::new(Vec::new()),
            contexts: std::sync::Mutex::new(Vec::new()),
            resources: std::sync::Mutex::new(Vec::new()),
        });
        let worker = DefaultSubmitWorker::new(
            backend.clone(),
            fetcher,
            output,
            WorkerId::new("defer-worker"),
        )
        .with_deferred_indexing(true, Some(hook.clone()));

        let lease = backend
            .claim_next_manifest(&WorkerId::new("defer-worker"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .expect("claimable manifest");
        worker.run_job(lease).await.unwrap();

        // Readable immediately…
        assert!(
            backend
                .read(&tenant, "Patient", "defer-1")
                .await
                .unwrap()
                .is_some()
        );

        // …but invisible to search: the index writes were deferred.
        let by_name = SearchQuery::new("Patient").with_parameter(SearchParameter {
            name: "family".to_string(),
            param_type: SearchParamType::String,
            modifier: None,
            values: vec![SearchValue::eq("Deferred")],
            chain: vec![],
            components: vec![],
        });
        use crate::core::search::SearchProvider;
        let found = backend.search(&tenant, &by_name).await.unwrap();
        assert_eq!(
            found.resources.items.len(),
            0,
            "deferred ingest must not index"
        );

        // A manifest this small names its resources from its receipts
        // (#945 L3): the hook rebuilds exactly them, not the type whole.
        assert!(hook.calls.lock().unwrap().is_empty());
        assert_eq!(
            hook.resources.lock().unwrap().clone(),
            vec![vec![crate::search::ResourceRef::new("Patient", "defer-1")]]
        );
        let expected_submission = sub_id.to_string();
        {
            let contexts = hook.contexts.lock().unwrap();
            assert_eq!(contexts.len(), 1);
            assert_eq!(
                contexts[0].ingested_since,
                Some(deferred_reindex_since(
                    manifest.added_at,
                    DEFAULT_REINDEX_SINCE_MARGIN
                ))
            );
            assert_eq!(
                contexts[0].submission_id.as_deref(),
                Some(expected_submission.as_str())
            );
            assert_eq!(
                contexts[0].manifest_id.as_deref(),
                Some(manifest.manifest_id.as_str())
            );
        }

        // The real hook + reindex machinery restores searchability.
        let op = Arc::new(ReindexOperation::new(
            backend.clone(),
            backend.tenant_registries().clone(),
        ));
        let real_hook = ReindexOnFinish::new(op);
        DeferredReindexHook::reindex_types(&real_hook, &tenant, vec!["Patient".to_string()]).await;
        // The reindex runs as a spawned background job — poll briefly.
        let mut visible = false;
        for _ in 0..50 {
            tokio::time::sleep(StdDuration::from_millis(100)).await;
            if backend
                .search(&tenant, &by_name)
                .await
                .unwrap()
                .resources
                .items
                .len()
                == 1
            {
                visible = true;
                break;
            }
        }
        assert!(
            visible,
            "reindex must make the deferred resources searchable"
        );
    }

    /// Runs one deferred-indexing manifest of `patients` Patients through
    /// the worker with `scoping`, and returns what the hook was handed and
    /// the manifest (#945 L3).
    async fn run_scoped_deferred_manifest(
        scoping: DeferredReindexScoping,
        patients: usize,
    ) -> (
        Arc<MockReindexHook>,
        SubmissionManifest,
        Arc<SqliteBackend>,
        SubmissionId,
    ) {
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let output = Arc::new(LocalFsOutputStore::new(
            tmp.path().to_path_buf(),
            "http://localhost:8080",
        ));
        let tenant = tenant();
        let sub_id = SubmissionId::generate("mock-system");
        backend
            .create_submission(&tenant, &sub_id, None)
            .await
            .unwrap();
        let manifest = backend
            .add_manifest(&tenant, &sub_id, Some("http://provider/m.json"), None)
            .await
            .unwrap();
        // `p1` twice: the receipts name it once.
        let mut ndjson = String::new();
        for i in 0..patients {
            ndjson.push_str(&format!(
                "{{\"resourceType\":\"Patient\",\"id\":\"p{i}\"}}\n"
            ));
        }
        ndjson.push_str("{\"resourceType\":\"Patient\",\"id\":\"p1\",\"active\":true}\n");
        let mut files = std::collections::HashMap::new();
        files.insert(
            "http://provider/patient.ndjson".to_string(),
            ndjson.into_bytes(),
        );
        let fetcher = Arc::new(MockFetcher {
            files,
            manifest: RemoteManifest {
                requires_access_token: false,
                output: vec![RemoteFile {
                    resource_type: Some("Patient".to_string()),
                    url: "http://provider/patient.ndjson".to_string(),
                    count: None,
                }],
                deleted: vec![],
            },
        });
        let hook = Arc::new(MockReindexHook {
            calls: std::sync::Mutex::new(Vec::new()),
            contexts: std::sync::Mutex::new(Vec::new()),
            resources: std::sync::Mutex::new(Vec::new()),
        });
        let worker = DefaultSubmitWorker::new(
            backend.clone(),
            fetcher,
            output,
            WorkerId::new("scope-worker"),
        )
        .with_deferred_indexing(true, Some(hook.clone()))
        .with_deferred_reindex_scoping(scoping);
        let lease = backend
            .claim_next_manifest(&WorkerId::new("scope-worker"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .expect("claimable manifest");
        worker.run_job(lease).await.unwrap();
        (hook, manifest, backend, sub_id)
    }

    #[test]
    fn deferred_reindex_since_subtracts_the_margin_and_saturates() {
        let added_at = Utc::now();
        assert_eq!(
            deferred_reindex_since(added_at, StdDuration::from_secs(900)),
            added_at - chrono::Duration::seconds(900)
        );
        assert_eq!(
            deferred_reindex_since(added_at, StdDuration::ZERO),
            added_at
        );
        // A margin chrono cannot represent leaves the registration time.
        assert_eq!(
            deferred_reindex_since(added_at, StdDuration::from_secs(u64::MAX)),
            added_at
        );
    }

    /// #4342: a restart finds every pending manifest, however many there are.
    #[tokio::test]
    async fn every_pending_manifest_is_listed() {
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tenant = tenant();
        let submission = SubmissionId::generate("many");
        backend
            .create_submission(&tenant, &submission, None)
            .await
            .unwrap();
        for (added, total) in [(256, 256), (44, 300)] {
            for _ in 0..added {
                backend
                    .add_manifest(&tenant, &submission, None, None)
                    .await
                    .unwrap();
            }
            backend
                .get_connection()
                .unwrap()
                .execute("UPDATE bulk_manifests SET index_pending = 1", [])
                .unwrap();
            let pending = all_manifests_awaiting_reindex(backend.as_ref())
                .await
                .unwrap();
            let distinct: std::collections::BTreeSet<_> =
                pending.iter().map(|p| p.manifest_id.as_str()).collect();
            assert_eq!((pending.len(), distinct.len()), (total, total));
        }
    }

    /// #4342: a stop right before the marker is written must not leave the
    /// manifest terminal, because nothing looks at a terminal manifest again.
    /// The trigger is that stop.
    #[tokio::test]
    async fn a_manifest_turns_terminal_together_with_the_rebuild_it_owes() {
        for (second_type, terminal) in [
            ("Patient", ManifestStatus::Completed),
            // The second file is refused: what the first one committed is owed.
            ("NotAType", ManifestStatus::Failed),
        ] {
            let backend = Arc::new(SqliteBackend::in_memory().unwrap());
            backend.init_schema().unwrap();
            backend
                .get_connection()
                .unwrap()
                .execute_batch(
                    "CREATE TRIGGER stop_at_the_marker
                     BEFORE UPDATE OF index_pending ON bulk_manifests
                     BEGIN SELECT RAISE(ABORT, 'power cut'); END",
                )
                .unwrap();
            let tenant = tenant();
            let submission = seed(&backend, &tenant).await;
            let directory = tempfile::tempdir().unwrap();
            let files = vec![
                (
                    "http://provider/first.ndjson",
                    "{\"resourceType\":\"Patient\",\"id\":\"p0\"}\n".to_string(),
                ),
                (
                    "http://provider/second.ndjson",
                    "{\"resourceType\":\"Patient\",\"id\":\"p1\"}\n".to_string(),
                ),
            ];
            let hook = Arc::new(MockReindexHook {
                calls: std::sync::Mutex::new(Vec::new()),
                contexts: std::sync::Mutex::new(Vec::new()),
                resources: std::sync::Mutex::new(Vec::new()),
            });
            let worker = DefaultSubmitWorker::new(
                backend.clone(),
                Arc::new(observed_manifest(
                    files,
                    vec![
                        ("Patient", "http://provider/first.ndjson"),
                        (second_type, "http://provider/second.ndjson"),
                    ],
                    None,
                )),
                Arc::new(LocalFsOutputStore::new(
                    directory.path().to_path_buf(),
                    "http://localhost",
                )),
                WorkerId::new("w"),
            )
            .with_deferred_indexing(true, Some(hook));
            let lease = backend
                .claim_next_manifest(&WorkerId::new("w"), StdDuration::from_secs(60))
                .await
                .unwrap()
                .expect("claimable manifest");
            let status = || async {
                backend
                    .get_manifest(&tenant, &submission, &lease.manifest_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .status
            };

            let _ = worker.run_job(lease.clone()).await;
            assert_eq!(status().await, ManifestStatus::Processing);

            backend
                .get_connection()
                .unwrap()
                .execute_batch("DROP TRIGGER stop_at_the_marker")
                .unwrap();
            worker.run_job(lease.clone()).await.unwrap();
            assert_eq!(status().await, terminal);
            assert_eq!(
                backend
                    .list_manifests_awaiting_reindex(10)
                    .await
                    .unwrap()
                    .len(),
                1
            );
        }
    }

    /// #945 L3: a manifest within `ids_max` is rebuilt from its receipts —
    /// every resource it wrote, once, sorted.
    #[tokio::test]
    async fn a_small_manifest_is_rebuilt_from_its_receipts() {
        let (hook, manifest, _backend, _) = run_scoped_deferred_manifest(
            DeferredReindexScoping {
                since_margin: StdDuration::from_secs(60),
                ids_max: 10,
            },
            3,
        )
        .await;
        assert!(hook.calls.lock().unwrap().is_empty());
        let named: Vec<Vec<String>> = hook
            .resources
            .lock()
            .unwrap()
            .iter()
            .map(|resources| resources.iter().map(|r| r.resource_id.clone()).collect())
            .collect();
        assert_eq!(named, vec![vec!["p0", "p1", "p2"]]);
        let contexts = hook.contexts.lock().unwrap();
        assert_eq!(
            contexts[0].manifest_id.as_deref(),
            Some(manifest.manifest_id.as_str())
        );
    }

    /// #945 L3: a manifest above `ids_max` — or with the ledger switched off
    /// — gets its types with the time floor of its registration less the
    /// margin, never an id list.
    #[tokio::test]
    async fn a_large_manifest_falls_back_to_its_types_since_its_floor() {
        for ids_max in [3, 0] {
            let margin = StdDuration::from_secs(120);
            let (hook, manifest, _backend, _) = run_scoped_deferred_manifest(
                DeferredReindexScoping {
                    since_margin: margin,
                    ids_max,
                },
                3,
            )
            .await;
            assert!(
                hook.resources.lock().unwrap().is_empty(),
                "ids_max={ids_max}"
            );
            assert_eq!(
                hook.calls.lock().unwrap().clone(),
                vec![vec!["Patient".to_string()]]
            );
            let contexts = hook.contexts.lock().unwrap();
            assert_eq!(contexts.len(), 1);
            assert_eq!(
                contexts[0].ingested_since,
                Some(deferred_reindex_since(manifest.added_at, margin))
            );
            // The floor bounds every row the manifest wrote.
            assert!(contexts[0].ingested_since.unwrap() <= manifest.added_at);
        }
    }

    /// The ledger reader itself: `None` above the cap, the distinct
    /// resources otherwise.
    #[tokio::test]
    async fn the_ledger_reader_caps_and_deduplicates() {
        let (_hook, manifest, backend, sub_id) =
            run_scoped_deferred_manifest(DeferredReindexScoping::default(), 4).await;
        let tenant = tenant();
        // Five entries (p1 twice), four resources.
        assert_eq!(
            deferred_reindex_ledger_ids(
                backend.as_ref(),
                &tenant,
                &sub_id,
                &manifest.manifest_id,
                4
            )
            .await
            .unwrap(),
            None
        );
        let named = deferred_reindex_ledger_ids(
            backend.as_ref(),
            &tenant,
            &sub_id,
            &manifest.manifest_id,
            5,
        )
        .await
        .unwrap()
        .expect("within the cap");
        assert_eq!(named.len(), 4);
        assert!(named.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(
            deferred_reindex_ledger_ids(
                backend.as_ref(),
                &tenant,
                &sub_id,
                &manifest.manifest_id,
                0
            )
            .await
            .unwrap(),
            None
        );
    }

    /// Cross-mode restart regression: a manifest ingested under `errors_only`
    /// with 1 warning-bearing success receipt and omitted ordinary successes is
    /// later resumed after restart under `all` mode (where `get_entry_counts`
    /// only sees the 1 stored row). Because `get_manifest` reports the
    /// authoritative `total_entries > counts.total`, `deferred_reindex_ledger_ids`
    /// must return `Ok(None)` so reindex falls back to type/time scoping.
    #[tokio::test]
    async fn the_ledger_reader_falls_back_when_manifest_total_exceeds_stored_receipts() {
        let (_hook, manifest, backend, sub_id) =
            run_scoped_deferred_manifest(DeferredReindexScoping::default(), 4).await;
        let tenant = tenant();

        // Keep only line 1 as a warning-bearing success receipt while leaving
        // the manifest's authoritative `total_entries = 5`, matching an
        // `errors_only` ingest restarted under `all` mode.
        {
            let conn = backend.get_connection().unwrap();
            conn.execute(
                "DELETE FROM bulk_entry_results
                 WHERE manifest_id = ?1 AND line_number <> 1",
                rusqlite::params![&manifest.manifest_id],
            )
            .unwrap();
            conn.execute(
                "UPDATE bulk_entry_results
                 SET operation_outcome = '{\"resourceType\":\"OperationOutcome\"}'
                 WHERE manifest_id = ?1 AND line_number = 1",
                rusqlite::params![&manifest.manifest_id],
            )
            .unwrap();
        }

        let counts = backend
            .get_entry_counts(&tenant, &sub_id, &manifest.manifest_id)
            .await
            .unwrap();
        assert_eq!(counts.total, 1);
        assert_eq!(counts.success, 1);

        let stored_manifest = backend
            .get_manifest(&tenant, &sub_id, &manifest.manifest_id)
            .await
            .unwrap()
            .expect("manifest exists");
        assert_eq!(stored_manifest.total_entries, 5);

        assert_eq!(
            deferred_reindex_ledger_ids(
                backend.as_ref(),
                &tenant,
                &sub_id,
                &manifest.manifest_id,
                100
            )
            .await
            .unwrap(),
            None,
            "partial ledger with manifest.total_entries > counts.total must return Ok(None)"
        );
    }

    /// #874: with every file's size known up front, the byte denominator is
    /// the full manifest total from the start — the percentage never
    /// recomputes against a partial sum as later files open.
    #[tokio::test]
    async fn test_multi_file_manifest_presizes_the_byte_total() {
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let output = Arc::new(LocalFsOutputStore::new(
            tmp.path().to_path_buf(),
            "http://localhost:8080",
        ));

        let tenant = tenant();
        let sub_id = SubmissionId::generate("mock-system");
        backend
            .create_submission(&tenant, &sub_id, None)
            .await
            .unwrap();
        backend
            .add_manifest(
                &tenant,
                &sub_id,
                Some("http://provider/manifest.json"),
                None,
            )
            .await
            .unwrap();

        let f1 = "{\"resourceType\":\"Patient\",\"id\":\"m1\"}\n";
        let f2 = "{\"resourceType\":\"Patient\",\"id\":\"m2\"}\n{\"resourceType\":\"Patient\",\"id\":\"m3\"}\n";
        let mut files = std::collections::HashMap::new();
        files.insert(
            "http://provider/a.ndjson".to_string(),
            f1.as_bytes().to_vec(),
        );
        files.insert(
            "http://provider/b.ndjson".to_string(),
            f2.as_bytes().to_vec(),
        );
        let fetcher = Arc::new(MockFetcher {
            files,
            manifest: RemoteManifest {
                requires_access_token: false,
                output: vec![
                    RemoteFile {
                        resource_type: Some("Patient".to_string()),
                        url: "http://provider/a.ndjson".to_string(),
                        count: None,
                    },
                    RemoteFile {
                        resource_type: Some("Patient".to_string()),
                        url: "http://provider/b.ndjson".to_string(),
                        count: None,
                    },
                ],
                deleted: vec![],
            },
        });

        let worker = DefaultSubmitWorker::new(
            backend.clone(),
            fetcher,
            output,
            WorkerId::new("presize-worker"),
        );
        let lease = backend
            .claim_next_manifest(&WorkerId::new("presize-worker"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .expect("claimable manifest");
        worker.run_job(lease).await.unwrap();

        let manifests = backend.list_manifests(&tenant, &sub_id).await.unwrap();
        let expected = (f1.len() + f2.len()) as u64;
        assert_eq!(manifests[0].bytes_total, expected);
        assert_eq!(manifests[0].bytes_processed, expected);

        // An `output` artifact for Patient was recorded.
        let files = backend.list_submit_files(&tenant, &sub_id).await.unwrap();
        assert!(
            files
                .iter()
                .any(|f| f.file_type == "output" && f.resource_type.as_deref() == Some("Patient"))
        );
    }

    #[tokio::test]
    async fn test_fan_out_ingests_every_file_of_a_multi_file_manifest() {
        for independent in [false, true] {
            // Fan-out (file_concurrency > 1) must ingest all of a manifest's files —
            // each carrying a distinct resource type — with the same result as the
            // sequential path: every resource stored, and the counts complete.
            let backend = Arc::new(SqliteBackend::in_memory().unwrap());
            backend.init_schema().unwrap();
            let tmp = tempfile::tempdir().unwrap();
            let output = Arc::new(LocalFsOutputStore::new(
                tmp.path().to_path_buf(),
                "http://localhost:8080",
            ));

            let tenant = tenant();
            let sub_id = SubmissionId::generate("mock-system");
            backend
                .create_submission(&tenant, &sub_id, None)
                .await
                .unwrap();
            backend
                .add_manifest(
                    &tenant,
                    &sub_id,
                    Some("http://provider/manifest.json"),
                    None,
                )
                .await
                .unwrap();

            // Six files of six distinct types, two resources each.
            let types = [
                "Patient",
                "Observation",
                "Condition",
                "Encounter",
                "Procedure",
                "Immunization",
            ];
            let mut files = std::collections::HashMap::new();
            let mut output_files = Vec::new();
            for t in types {
                let url = format!("http://provider/{t}.ndjson");
                let body = format!(
                    "{{\"resourceType\":\"{t}\",\"id\":\"{t}-1\"}}\n{{\"resourceType\":\"{t}\",\"id\":\"{t}-2\"}}\n"
                );
                files.insert(url.clone(), body.into_bytes());
                output_files.push(RemoteFile {
                    resource_type: Some(t.to_string()),
                    url,
                    count: None,
                });
            }
            let fetcher = Arc::new(MockFetcher {
                files,
                manifest: RemoteManifest {
                    requires_access_token: false,
                    output: output_files,
                    deleted: vec![],
                },
            });

            let worker = with_test_file_scheduling(
                DefaultSubmitWorker::new(
                    backend.clone(),
                    fetcher,
                    output,
                    WorkerId::new("fanout-worker"),
                ),
                independent,
                4,
            );
            let lease = backend
                .claim_next_manifest(&WorkerId::new("fanout-worker"), StdDuration::from_secs(60))
                .await
                .unwrap()
                .expect("claimable manifest");
            worker.run_job(lease).await.unwrap();

            // Every resource of every type is stored.
            for t in types {
                let count = backend.count(&tenant, Some(t)).await.unwrap();
                assert_eq!(count, 2, "expected 2 {t} resources after fan-out ingest");
            }

            // The manifest's terminal counts cover all 12 entries with no failures.
            let manifests = backend.list_manifests(&tenant, &sub_id).await.unwrap();
            assert_eq!(manifests[0].processed_entries, 12);
            assert_eq!(manifests[0].failed_entries, 0);

            // One `output` receipt per type.
            let receipts = backend.list_submit_files(&tenant, &sub_id).await.unwrap();
            for t in types {
                assert!(
                    receipts
                        .iter()
                        .any(|f| f.file_type == "output" && f.resource_type.as_deref() == Some(t)),
                    "missing output receipt for {t}"
                );
            }
        }
    }

    #[test]
    fn test_independent_file_builder_accepts_concrete_and_trait_object_services_in_any_order() {
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let first_dir = tempfile::tempdir().unwrap();
        let second_dir = tempfile::tempdir().unwrap();

        let concrete = DefaultSubmitWorker::new(
            backend.clone(),
            patient_fetcher(""),
            Arc::new(LocalFsOutputStore::new(
                first_dir.path().to_path_buf(),
                "http://localhost",
            )),
            WorkerId::new("concrete-builder"),
        )
        .with_independent_file_tasks()
        .with_file_concurrency(3);
        assert!(concrete.owned_file_executor.is_some());
        assert_eq!(concrete.file_concurrency, 3);

        let jobs: Arc<dyn BulkSubmitJobStore> = backend;
        let fetcher: Arc<dyn SubmitInputFetcher> = patient_fetcher("");
        let output: Arc<dyn ExportOutputStore> = Arc::new(LocalFsOutputStore::new(
            second_dir.path().to_path_buf(),
            "http://localhost",
        ));
        let erased =
            DefaultSubmitWorker::new(jobs, fetcher, output, WorkerId::new("erased-builder"))
                .with_file_concurrency(3)
                .with_independent_file_tasks();
        assert!(erased.owned_file_executor.is_some());
        assert_eq!(erased.file_concurrency, 3);
    }

    #[tokio::test]
    async fn test_inline_worker_accepts_borrowed_services_at_concurrency_two() {
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tenant = tenant();
        let submission = seed(&backend, &tenant).await;
        let fetcher = patient_fetcher("{\"resourceType\":\"Patient\",\"id\":\"borrowed\"}\n");
        let directory = tempfile::tempdir().unwrap();
        let output = LocalFsOutputStore::new(directory.path().to_path_buf(), "http://localhost");
        let worker = DefaultSubmitWorker::new(
            backend.clone(),
            Arc::new(BorrowedFetcher(fetcher.as_ref())),
            Arc::new(BorrowedOutput(&output)),
            WorkerId::new("borrowed-services"),
        )
        .with_file_concurrency(2);
        assert!(worker.owned_file_executor.is_none());
        let lease = backend
            .claim_next_manifest(
                &WorkerId::new("borrowed-services"),
                StdDuration::from_secs(60),
            )
            .await
            .unwrap()
            .expect("claimable manifest");

        tokio::time::timeout(StdDuration::from_secs(5), worker.run_job(lease))
            .await
            .expect("borrowed inline worker must finish")
            .unwrap();

        assert_eq!(backend.count(&tenant, Some("Patient")).await.unwrap(), 1);
        let manifests = backend.list_manifests(&tenant, &submission).await.unwrap();
        assert_eq!(manifests[0].processed_entries, 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_independent_scheduler_uses_one_bounded_task_per_file() {
        let task_ids = Arc::new(std::sync::Mutex::new(Vec::new()));
        let admitted = Arc::new(AtomicU64::new(0));
        let maximum_active = Arc::new(AtomicU64::new(0));
        let active = Arc::new(AtomicU64::new(0));
        let executor = Arc::new(TaskRecordingExecutor {
            task_ids: Arc::clone(&task_ids),
            admitted: Arc::clone(&admitted),
            maximum_active: Arc::clone(&maximum_active),
            active,
        });
        let executor: Arc<dyn OwnedFileExecutor> = executor;
        let control = scheduler_control();
        let input = scheduler_contexts(6, &control);

        let completed = tokio::time::timeout(
            StdDuration::from_secs(2),
            run_independent_file_tasks(executor, input.files, input.run, 3),
        )
        .await
        .expect("the bounded scheduler must drain")
        .unwrap();

        assert_eq!(completed, IndependentCompletion::Completed);
        assert_eq!(admitted.load(Ordering::SeqCst), 6);
        assert_eq!(maximum_active.load(Ordering::SeqCst), 3);
        let ids = task_ids.lock().unwrap();
        let distinct: std::collections::HashSet<_> = ids.iter().collect();
        assert_eq!(distinct.len(), 6, "each file must use its own Tokio task");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_independent_files_ready_failure_prevents_refill_after_ready_success() {
        let control = scheduler_control();
        let admitted = Arc::new(AtomicU64::new(0));
        let success_finished = Arc::new(tokio::sync::Notify::new());
        let executor = scripted_executor({
            let admitted = Arc::clone(&admitted);
            let success_finished = Arc::clone(&success_finished);
            move |context| {
                let admitted = Arc::clone(&admitted);
                let success_finished = Arc::clone(&success_finished);
                Box::pin(async move {
                    admitted.fetch_add(1, Ordering::SeqCst);
                    match context.input_index {
                        0 => {
                            // Wake the fatal sibling before this successful
                            // task publishes its own completion to the JoinSet.
                            success_finished.notify_one();
                            Ok(())
                        }
                        1 => {
                            success_finished.notified().await;
                            Err(fault_error("ready sibling failed"))
                        }
                        _ => panic!("a queued file was admitted after a ready failure"),
                    }
                })
            }
        });
        let input = scheduler_contexts(3, &control);

        let error = tokio::time::timeout(
            StdDuration::from_secs(2),
            run_independent_file_tasks(executor, input.files, input.run, 2),
        )
        .await
        .expect("the ready results must drain")
        .expect_err("the ready fatal result must win before refill");

        assert!(error.to_string().contains("ready sibling failed"));
        assert_eq!(
            admitted.load(Ordering::SeqCst),
            2,
            "the queued third file must never be admitted"
        );
    }

    #[tokio::test]
    async fn test_independent_file_builder_with_concurrency_one_stays_inline_for_one_file() {
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tenant = tenant();
        let submission = seed(&backend, &tenant).await;
        let directory = tempfile::tempdir().unwrap();
        let mut worker = DefaultSubmitWorker::new(
            backend.clone(),
            patient_fetcher("{\"resourceType\":\"Patient\",\"id\":\"inline-one\"}\n"),
            Arc::new(LocalFsOutputStore::new(
                directory.path().to_path_buf(),
                "http://localhost",
            )),
            WorkerId::new("inline-one"),
        )
        .with_independent_file_tasks()
        .with_file_concurrency(1);
        worker.owned_file_executor = Some(scripted_executor(|_| {
            Box::pin(async { panic!("concurrency one must not invoke the owned executor") })
        }));
        let lease = backend
            .claim_next_manifest(&WorkerId::new("inline-one"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .expect("claimable manifest");

        tokio::time::timeout(StdDuration::from_secs(5), worker.run_job(lease))
            .await
            .expect("the one-file inline run must finish")
            .unwrap();

        assert_eq!(backend.count(&tenant, Some("Patient")).await.unwrap(), 1);
        let manifests = backend.list_manifests(&tenant, &submission).await.unwrap();
        assert_eq!(manifests[0].processed_entries, 1);
        assert_eq!(manifests[0].status, ManifestStatus::Completed);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_independent_files_with_unequal_sizes_and_durations_refill_by_completion() {
        let control = scheduler_control();
        let admitted = Arc::new(AtomicU64::new(0));
        let completed = Arc::new(AtomicU64::new(0));
        let completion_order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let gates = Arc::new(
            (0..3)
                .map(|_| Arc::new(tokio::sync::Notify::new()))
                .collect::<Vec<_>>(),
        );
        let executor = scripted_executor({
            let admitted = Arc::clone(&admitted);
            let completed = Arc::clone(&completed);
            let completion_order = Arc::clone(&completion_order);
            let gates = Arc::clone(&gates);
            move |context| {
                let admitted = Arc::clone(&admitted);
                let completed = Arc::clone(&completed);
                let completion_order = Arc::clone(&completion_order);
                let gate = Arc::clone(&gates[context.input_index]);
                Box::pin(async move {
                    admitted.fetch_add(1, Ordering::SeqCst);
                    gate.notified().await;
                    completion_order.lock().unwrap().push(context.input_index);
                    completed.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            }
        });
        let mut input = scheduler_contexts(3, &control);
        for (index, file) in input.files.iter_mut().enumerate() {
            file.count = Some([10, 1, 100][index]);
        }
        let run = tokio::spawn(async move {
            run_independent_file_tasks(executor, input.files, input.run, 2).await
        });

        wait_for_count(&admitted, 2, "the first two unequal files must be admitted").await;
        gates[1].notify_one();
        wait_for_count(&admitted, 3, "the short file must refill the free slot").await;
        gates[2].notify_one();
        wait_for_count(&completed, 2, "the replacement file must finish second").await;
        gates[0].notify_one();

        let outcome = tokio::time::timeout(StdDuration::from_secs(2), run)
            .await
            .expect("unequal file tasks must drain")
            .unwrap()
            .unwrap();
        assert_eq!(outcome, IndependentCompletion::Completed);
        assert_eq!(*completion_order.lock().unwrap(), vec![1, 2, 0]);
        assert!(
            !control.cancelled(),
            "healthy completion must not cancel the run"
        );
    }

    #[tokio::test]
    async fn test_independent_file_run_completes_deleted_publication_and_reindex() {
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tenant = tenant();
        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": "remove-after-output"}),
                helios_fhir::FhirVersion::default(),
            )
            .await
            .unwrap();
        let submission = seed(&backend, &tenant).await;
        let directory = tempfile::tempdir().unwrap();
        let output = Arc::new(LocalFsOutputStore::new(
            directory.path().to_path_buf(),
            "http://localhost",
        ));
        let fetcher = Arc::new(observed_manifest(
            vec![
                (
                    "http://provider/healthy-output.ndjson",
                    "{\"resourceType\":\"Patient\",\"id\":\"independent-healthy\"}\n".to_string(),
                ),
                (
                    "http://provider/healthy-deleted.ndjson",
                    "{\"resourceType\":\"Patient\",\"id\":\"remove-after-output\"}\n".to_string(),
                ),
            ],
            vec![("Patient", "http://provider/healthy-output.ndjson")],
            Some("http://provider/healthy-deleted.ndjson"),
        ));
        let hook = Arc::new(MockReindexHook {
            calls: std::sync::Mutex::new(Vec::new()),
            contexts: std::sync::Mutex::new(Vec::new()),
            resources: std::sync::Mutex::new(Vec::new()),
        });
        let worker = DefaultSubmitWorker::new(
            backend.clone(),
            fetcher,
            output,
            WorkerId::new("independent-healthy"),
        )
        .with_file_concurrency(2)
        .with_independent_file_tasks()
        .with_deferred_indexing(true, Some(hook.clone()))
        // Whole-type callbacks, as before #945 L3: this test is about when
        // the hook fires, not how its rebuild is scoped.
        .with_deferred_reindex_scoping(DeferredReindexScoping {
            ids_max: 0,
            ..Default::default()
        });
        let lease = backend
            .claim_next_manifest(
                &WorkerId::new("independent-healthy"),
                StdDuration::from_secs(60),
            )
            .await
            .unwrap()
            .expect("claimable healthy manifest");

        tokio::time::timeout(StdDuration::from_secs(5), worker.run_job(lease))
            .await
            .expect("the healthy independent run must finish")
            .unwrap();

        assert_eq!(
            backend.list_manifests(&tenant, &submission).await.unwrap()[0].status,
            ManifestStatus::Completed
        );
        assert!(
            backend
                .read(&tenant, "Patient", "independent-healthy")
                .await
                .unwrap()
                .is_some(),
            "the independently ingested resource remains readable"
        );
        assert!(
            matches!(
                backend
                    .read(&tenant, "Patient", "remove-after-output")
                    .await,
                Ok(None)
                    | Err(StorageError::Resource(
                        crate::error::ResourceError::Gone { .. }
                    ))
            ),
            "healthy task completion must continue into deleted processing"
        );
        let files = backend
            .list_submit_files(&tenant, &submission)
            .await
            .unwrap();
        assert!(files.iter().any(|file| file.file_type == "output"));
        assert!(files.iter().any(|file| file.file_type == "deleted"));
        assert_eq!(
            hook.calls.lock().unwrap().clone(),
            vec![vec!["Patient".to_string()]],
            "healthy completion must continue through publication and deferred reindex"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_independent_files_cancellation_stops_admission_and_drains_cooperatively() {
        let control = scheduler_control();
        let admitted = Arc::new(AtomicU64::new(0));
        let dropped = Arc::new(AtomicU64::new(0));
        let release = Arc::new(tokio::sync::Notify::new());
        let executor = blocked_executor(
            Arc::clone(&admitted),
            Arc::clone(&dropped),
            Arc::clone(&release),
        );
        let input = scheduler_contexts(5, &control);
        let run = tokio::spawn(async move {
            run_independent_file_tasks(executor, input.files, input.run, 2).await
        });

        wait_for_count(&admitted, 2, "the scheduler must fill its two slots").await;
        control.cancel.cancel();
        release.notify_waiters();

        let outcome = tokio::time::timeout(StdDuration::from_secs(2), run)
            .await
            .expect("cooperative cancellation must drain released children")
            .unwrap()
            .unwrap();
        assert_eq!(outcome, IndependentCompletion::Cancelled);
        assert_eq!(admitted.load(Ordering::SeqCst), 2);
        assert_eq!(dropped.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_independent_files_cancellation_waits_for_post_commit_observer() {
        let control = scheduler_control();
        let admitted = Arc::new(AtomicU64::new(0));
        let observer = Arc::new(BlockingCommitObserver {
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
            finished: AtomicBool::new(false),
        });
        let executor = scripted_executor({
            let admitted = Arc::clone(&admitted);
            move |context| {
                let admitted = Arc::clone(&admitted);
                Box::pin(async move {
                    admitted.fetch_add(1, Ordering::SeqCst);
                    let results = [BulkEntryResult::success(
                        1,
                        "Patient",
                        "committed-before-cancel",
                        true,
                    )];
                    context
                        .run
                        .options
                        .notify_batch_committed(
                            &context.run.lease.tenant,
                            &context.run.lease.submission_id,
                            &context.run.lease.manifest_id,
                            &results,
                            &[],
                        )
                        .await;
                    Ok(())
                })
            }
        });
        let mut input = scheduler_contexts(2, &control);
        Arc::get_mut(&mut input.run).unwrap().options =
            BulkProcessingOptions::new().with_batch_observer(observer.clone());
        let mut run = tokio::spawn(async move {
            run_independent_file_tasks(executor, input.files, input.run, 1).await
        });

        tokio::time::timeout(StdDuration::from_secs(2), observer.entered.notified())
            .await
            .expect("the durable batch must enter its observer");
        control.cancel.cancel();
        assert!(
            tokio::time::timeout(StdDuration::from_millis(100), &mut run)
                .await
                .is_err(),
            "submission cancellation must not abort an observer after commit"
        );
        observer.release.notify_one();

        let outcome = tokio::time::timeout(StdDuration::from_secs(2), run)
            .await
            .expect("the observer must finish and let cancellation drain")
            .unwrap()
            .unwrap();
        assert_eq!(outcome, IndependentCompletion::Cancelled);
        assert!(observer.finished.load(Ordering::SeqCst));
        assert_eq!(admitted.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_independent_files_lease_loss_stops_admission_and_aborts_siblings() {
        let control = scheduler_control();
        let admitted = Arc::new(AtomicU64::new(0));
        let dropped = Arc::new(AtomicU64::new(0));
        let executor = blocked_executor(
            Arc::clone(&admitted),
            Arc::clone(&dropped),
            Arc::new(tokio::sync::Notify::new()),
        );
        let input = scheduler_contexts(5, &control);
        let run = tokio::spawn(async move {
            run_independent_file_tasks(executor, input.files, input.run, 2).await
        });

        wait_for_count(&admitted, 2, "the scheduler must fill its two slots").await;
        control.declare_lost();

        let outcome = tokio::time::timeout(StdDuration::from_secs(2), run)
            .await
            .expect("lease loss must abort and drain children")
            .unwrap()
            .unwrap();
        assert_eq!(outcome, IndependentCompletion::LeaseLost);
        assert_eq!(admitted.load(Ordering::SeqCst), 2);
        assert_eq!(dropped.load(Ordering::SeqCst), 2);
        assert!(control.cancelled(), "forced cleanup must trip cancellation");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_independent_files_fatal_error_stops_admission_and_aborts_siblings() {
        let control = scheduler_control();
        let admitted = Arc::new(AtomicU64::new(0));
        let dropped = Arc::new(AtomicU64::new(0));
        let fail = Arc::new(tokio::sync::Notify::new());
        let executor = scripted_executor({
            let admitted = Arc::clone(&admitted);
            let dropped = Arc::clone(&dropped);
            let fail = Arc::clone(&fail);
            move |context| {
                let admitted = Arc::clone(&admitted);
                let dropped = Arc::clone(&dropped);
                let fail = Arc::clone(&fail);
                Box::pin(async move {
                    admitted.fetch_add(1, Ordering::SeqCst);
                    let _sentinel = TaskDropSentinel::new(dropped);
                    if context.input_index == 0 {
                        fail.notified().await;
                        Err(fault_error("fatal child bookkeeping error"))
                    } else {
                        std::future::pending().await
                    }
                })
            }
        });
        let input = scheduler_contexts(5, &control);
        let run = tokio::spawn(async move {
            run_independent_file_tasks(executor, input.files, input.run, 2).await
        });

        wait_for_count(
            &admitted,
            2,
            "fatal test must start one child and one sibling",
        )
        .await;
        fail.notify_one();

        let error = tokio::time::timeout(StdDuration::from_secs(2), run)
            .await
            .expect("fatal cleanup must drain")
            .unwrap()
            .expect_err("the original storage error must propagate");
        assert!(error.to_string().contains("fatal child bookkeeping error"));
        assert_eq!(admitted.load(Ordering::SeqCst), 2);
        assert_eq!(dropped.load(Ordering::SeqCst), 2);
        assert!(control.cancelled());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_independent_files_child_panic_stops_admission_and_aborts_siblings() {
        let control = scheduler_control();
        let admitted = Arc::new(AtomicU64::new(0));
        let dropped = Arc::new(AtomicU64::new(0));
        let panic_now = Arc::new(tokio::sync::Notify::new());
        let executor = scripted_executor({
            let admitted = Arc::clone(&admitted);
            let dropped = Arc::clone(&dropped);
            let panic_now = Arc::clone(&panic_now);
            move |context| {
                let admitted = Arc::clone(&admitted);
                let dropped = Arc::clone(&dropped);
                let panic_now = Arc::clone(&panic_now);
                Box::pin(async move {
                    admitted.fetch_add(1, Ordering::SeqCst);
                    let _sentinel = TaskDropSentinel::new(dropped);
                    if context.input_index == 0 {
                        panic_now.notified().await;
                        panic!("deliberate independent child panic");
                    }
                    std::future::pending().await
                })
            }
        });
        let input = scheduler_contexts(5, &control);
        let run = tokio::spawn(async move {
            run_independent_file_tasks(executor, input.files, input.run, 2).await
        });

        wait_for_count(
            &admitted,
            2,
            "panic test must start one child and one sibling",
        )
        .await;
        panic_now.notify_one();

        let error = tokio::time::timeout(StdDuration::from_secs(2), run)
            .await
            .expect("panic cleanup must drain")
            .unwrap()
            .expect_err("a child panic must become an internal storage error");
        assert!(
            error
                .to_string()
                .contains("independent bulk-submit file task failed")
        );
        assert_eq!(admitted.load(Ordering::SeqCst), 2);
        assert_eq!(dropped.load(Ordering::SeqCst), 2);
        assert!(control.cancelled());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_independent_files_simultaneous_stop_precedence_is_cancel_then_lease_then_child() {
        async fn run_case(cancel: bool, lose_lease: bool) -> IndependentCompletion {
            let control = scheduler_control();
            let admitted = Arc::new(AtomicU64::new(0));
            let fail = Arc::new(tokio::sync::Notify::new());
            let executor = scripted_executor({
                let admitted = Arc::clone(&admitted);
                let fail = Arc::clone(&fail);
                move |_| {
                    let admitted = Arc::clone(&admitted);
                    let fail = Arc::clone(&fail);
                    Box::pin(async move {
                        admitted.fetch_add(1, Ordering::SeqCst);
                        fail.notified().await;
                        Err(fault_error("simultaneous child failure"))
                    })
                }
            });
            let input = scheduler_contexts(2, &control);
            let run = tokio::spawn(async move {
                run_independent_file_tasks(executor, input.files, input.run, 1).await
            });
            wait_for_count(&admitted, 1, "the precedence child must be admitted").await;
            if cancel {
                control.cancel.cancel();
            }
            if lose_lease {
                control.declare_lost();
            }
            fail.notify_one();
            tokio::time::timeout(StdDuration::from_secs(2), run)
                .await
                .expect("simultaneous stop must drain")
                .unwrap()
                .expect("external stop must outrank the child error")
        }

        assert_eq!(run_case(true, true).await, IndependentCompletion::Cancelled);
        assert_eq!(
            run_case(false, true).await,
            IndependentCompletion::LeaseLost
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_independent_files_lease_loss_escalates_a_cooperative_cancel_drain() {
        let control = scheduler_control();
        let admitted = Arc::new(AtomicU64::new(0));
        let dropped = Arc::new(AtomicU64::new(0));
        let executor = blocked_executor(
            Arc::clone(&admitted),
            Arc::clone(&dropped),
            Arc::new(tokio::sync::Notify::new()),
        );
        let input = scheduler_contexts(4, &control);
        let mut run = tokio::spawn(async move {
            run_independent_file_tasks(executor, input.files, input.run, 2).await
        });

        wait_for_count(&admitted, 2, "both cooperative children must start").await;
        control.cancel.cancel();
        assert!(
            tokio::time::timeout(StdDuration::from_millis(100), &mut run)
                .await
                .is_err(),
            "cancellation alone must keep cooperatively draining blocked children"
        );
        control.declare_lost();

        let outcome = tokio::time::timeout(StdDuration::from_secs(2), run)
            .await
            .expect("lease loss must escalate and drain")
            .unwrap()
            .unwrap();
        assert_eq!(outcome, IndependentCompletion::Cancelled);
        assert_eq!(admitted.load(Ordering::SeqCst), 2);
        assert_eq!(dropped.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_independent_files_parent_future_drop_eventually_releases_children() {
        let control = scheduler_control();
        let admitted = Arc::new(AtomicU64::new(0));
        let dropped = Arc::new(AtomicU64::new(0));
        let executor = blocked_executor(
            Arc::clone(&admitted),
            Arc::clone(&dropped),
            Arc::new(tokio::sync::Notify::new()),
        );
        let input = scheduler_contexts(4, &control);
        let run = tokio::spawn(async move {
            run_independent_file_tasks(executor, input.files, input.run, 2).await
        });

        wait_for_count(&admitted, 2, "both children must start before parent drop").await;
        run.abort();
        let join = run
            .await
            .expect_err("the parent scheduler future must be cancelled");
        assert!(join.is_cancelled());
        wait_for_count(
            &dropped,
            2,
            "JoinSet drop must eventually release every admitted child",
        )
        .await;
        assert!(control.cancelled());
        assert_eq!(admitted.load(Ordering::SeqCst), 2);
    }

    /// A fetcher whose `fetch_manifest` always fails (unreachable / bad manifest).
    struct FailingManifestFetcher;
    #[async_trait]
    impl SubmitInputFetcher for FailingManifestFetcher {
        async fn fetch_manifest(
            &self,
            _tenant: &crate::tenant::TenantId,
            _owner: Option<&str>,
            _url: &str,
            _h: &[(String, String)],
            _o: &[String],
            _k: Option<&Value>,
        ) -> StorageResult<RemoteManifest> {
            Err(crate::error::StorageError::Backend(
                crate::error::BackendError::Internal {
                    backend_name: "test".into(),
                    message: "unreachable manifest".into(),
                    source: None,
                },
            ))
        }
        async fn open_file_stream(
            &self,
            _tenant: &crate::tenant::TenantId,
            _owner: Option<&str>,
            _url: &str,
            _h: &[(String, String)],
            _r: bool,
            _o: &[String],
            _k: Option<&Value>,
        ) -> StorageResult<(Box<dyn tokio::io::AsyncBufRead + Send + Unpin>, Option<u64>)> {
            Ok((
                Box::new(tokio::io::BufReader::new(std::io::Cursor::new(Vec::new()))),
                Some(0),
            ))
        }
    }

    /// A fetcher whose `fetch_manifest` panics, as a decoder fed hostile input
    /// once did (#2622).
    struct PanickingManifestFetcher;
    #[async_trait]
    impl SubmitInputFetcher for PanickingManifestFetcher {
        async fn fetch_manifest(
            &self,
            _tenant: &crate::tenant::TenantId,
            _owner: Option<&str>,
            _url: &str,
            _h: &[(String, String)],
            _o: &[String],
            _k: Option<&Value>,
        ) -> StorageResult<RemoteManifest> {
            panic!("injected panic while fetching the manifest")
        }
        async fn open_file_stream(
            &self,
            _tenant: &crate::tenant::TenantId,
            _owner: Option<&str>,
            _url: &str,
            _h: &[(String, String)],
            _r: bool,
            _o: &[String],
            _k: Option<&Value>,
        ) -> StorageResult<(Box<dyn tokio::io::AsyncBufRead + Send + Unpin>, Option<u64>)> {
            unreachable!("the manifest fetch panics first")
        }
    }

    async fn seed(backend: &Arc<SqliteBackend>, tenant: &TenantContext) -> SubmissionId {
        let sub_id = SubmissionId::generate("mock-system");
        backend
            .create_submission(tenant, &sub_id, None)
            .await
            .unwrap();
        backend
            .add_manifest(tenant, &sub_id, Some("http://provider/manifest.json"), None)
            .await
            .unwrap();
        sub_id
    }

    #[tokio::test]
    async fn test_worker_fails_manifest_on_fetch_error() {
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let output = Arc::new(LocalFsOutputStore::new(
            tmp.path().to_path_buf(),
            "http://x",
        ));
        let tenant = tenant();
        let sub_id = seed(&backend, &tenant).await;

        let worker = DefaultSubmitWorker::new(
            backend.clone(),
            Arc::new(FailingManifestFetcher),
            output,
            WorkerId::new("w"),
        );
        let lease = backend
            .claim_next_manifest(&WorkerId::new("w"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .unwrap();
        // A bad manifest fails only that manifest (worker returns Ok).
        worker.run_job(lease).await.unwrap();

        let manifests = backend.list_manifests(&tenant, &sub_id).await.unwrap();
        assert_eq!(
            manifests[0].status,
            crate::core::bulk_submit::ManifestStatus::Failed
        );
        // A manifest-level error artifact was recorded.
        let files = backend.list_submit_files(&tenant, &sub_id).await.unwrap();
        assert!(files.iter().any(|f| f.file_type == "error"));
    }

    /// A panic in the run fails that manifest and returns to the caller, so
    /// the worker loop keeps claiming (#2663).
    #[tokio::test]
    async fn test_a_panicking_run_fails_the_manifest_and_returns() {
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let output = Arc::new(LocalFsOutputStore::new(
            tmp.path().to_path_buf(),
            "http://x",
        ));
        let tenant = tenant();
        let sub_id = seed(&backend, &tenant).await;

        let worker = DefaultSubmitWorker::new(
            backend.clone(),
            Arc::new(PanickingManifestFetcher),
            output,
            WorkerId::new("w"),
        );
        let lease = backend
            .claim_next_manifest(&WorkerId::new("w"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .unwrap();
        worker.run_job(lease).await.unwrap();

        let manifests = backend.list_manifests(&tenant, &sub_id).await.unwrap();
        assert_eq!(
            manifests[0].status,
            crate::core::bulk_submit::ManifestStatus::Failed
        );
        assert!(
            backend
                .claim_next_manifest(&WorkerId::new("w2"), StdDuration::from_secs(60))
                .await
                .unwrap()
                .is_none(),
            "the failed manifest is terminal, not reclaimed by the next worker"
        );
    }

    /// A fetcher no run may reach: the attempt cap fails the manifest first.
    struct UnreachableFetcher;
    #[async_trait]
    impl SubmitInputFetcher for UnreachableFetcher {
        async fn fetch_manifest(
            &self,
            _tenant: &crate::tenant::TenantId,
            _owner: Option<&str>,
            _url: &str,
            _h: &[(String, String)],
            _o: &[String],
            _k: Option<&Value>,
        ) -> StorageResult<RemoteManifest> {
            unreachable!("a manifest past its attempt cap is not fetched")
        }
        async fn open_file_stream(
            &self,
            _tenant: &crate::tenant::TenantId,
            _owner: Option<&str>,
            _url: &str,
            _h: &[(String, String)],
            _r: bool,
            _o: &[String],
            _k: Option<&Value>,
        ) -> StorageResult<(Box<dyn tokio::io::AsyncBufRead + Send + Unpin>, Option<u64>)> {
            unreachable!("a manifest past its attempt cap is not fetched")
        }
    }

    /// A manifest whose every run lets its lease lapse is claimed
    /// `max_attempts` times; the next claim fails it with an error artifact
    /// instead of running it again, and it is not handed out after that
    /// (#2664).
    #[tokio::test]
    async fn test_a_manifest_past_its_attempt_cap_fails_without_running() {
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let output = Arc::new(LocalFsOutputStore::new(
            tmp.path().to_path_buf(),
            "http://x",
        ));
        let tenant = tenant();
        let sub_id = seed(&backend, &tenant).await;
        let worker = DefaultSubmitWorker::new(
            backend.clone(),
            Arc::new(UnreachableFetcher),
            output,
            WorkerId::new("w"),
        )
        .with_max_attempts(2);

        for expected in 1..=2 {
            let lapsed = backend
                .claim_next_manifest(&WorkerId::new("w"), StdDuration::from_millis(1))
                .await
                .unwrap()
                .expect("a manifest with attempts left is claimable");
            assert_eq!(lapsed.attempt, expected);
            tokio::time::sleep(StdDuration::from_millis(20)).await;
        }

        let over = backend
            .claim_next_manifest(&WorkerId::new("w"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .expect("the lapsed manifest is claimable again");
        assert_eq!(over.attempt, 3);
        worker.run_job(over).await.unwrap();

        let manifests = backend.list_manifests(&tenant, &sub_id).await.unwrap();
        assert_eq!(
            manifests[0].status,
            crate::core::bulk_submit::ManifestStatus::Failed
        );
        let files = backend.list_submit_files(&tenant, &sub_id).await.unwrap();
        let error_row = files
            .iter()
            .find(|f| f.file_type == "error")
            .expect("an error artifact for the abandoned manifest");
        let job_id = submission_output_job_id(&sub_id);
        let lines = read_submit_file_lines(
            tmp.path(),
            tenant.tenant_id().as_str(),
            job_id.as_str(),
            error_row,
        );
        assert_eq!(lines.len(), 1);
        let oo: Value = serde_json::from_str(&lines[0]).unwrap();
        assert!(
            oo["issue"][0]["diagnostics"]
                .as_str()
                .unwrap()
                .contains("manifest abandoned after 2 attempts"),
            "{oo}"
        );
        assert!(
            backend
                .claim_next_manifest(&WorkerId::new("w"), StdDuration::from_secs(60))
                .await
                .unwrap()
                .is_none(),
            "a failed manifest is not claimed again"
        );
    }

    /// The terminal message publication retained for the submission's manifest.
    fn publication_error_message(
        backend: &SqliteBackend,
        tenant: &TenantContext,
        sub: &SubmissionId,
    ) -> Option<String> {
        backend
            .get_connection()
            .unwrap()
            .query_row(
                "SELECT publication_error_message FROM bulk_manifests
                 WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3",
                params![
                    tenant.tenant_id().as_str(),
                    sub.submitter,
                    sub.submission_id
                ],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// GHSA-g93p-8hm6-4f25: fetch credentials sealed under a key this process
    /// does not hold fail the manifest on its first claim, with a message that
    /// names no key, and the provider is never contacted without them.
    #[tokio::test]
    async fn test_worker_fails_a_manifest_whose_fetch_credentials_cannot_be_opened() {
        use crate::core::bulk_submit_secrets::{
            FETCH_SECRETS_UNREADABLE, FetchSecretScope, SecretsKey,
        };

        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let output = Arc::new(LocalFsOutputStore::new(
            tmp.path().to_path_buf(),
            "http://x",
        ));
        let tenant = tenant();
        let sub_id = seed(&backend, &tenant).await;
        let manifest_id = backend.list_manifests(&tenant, &sub_id).await.unwrap()[0]
            .manifest_id
            .clone();

        // What another instance with a different key would have stored.
        let foreign = SecretsKey::random()
            .seal_fetch_secrets(
                &FetchSecretScope {
                    tenant: tenant.tenant_id().as_str(),
                    submitter: &sub_id.submitter,
                    submission_id: &sub_id.submission_id,
                    manifest_id: &manifest_id,
                },
                &[("Authorization".to_string(), "Bearer t".to_string())],
                None,
            )
            .unwrap();
        backend
            .get_connection()
            .unwrap()
            .execute(
                "UPDATE bulk_manifests SET file_request_headers = ?1",
                params![foreign.file_request_headers],
            )
            .unwrap();

        let worker = DefaultSubmitWorker::new(
            backend.clone(),
            Arc::new(UnreachableFetcher),
            output,
            WorkerId::new("w"),
        );
        let lease = backend
            .claim_next_manifest(&WorkerId::new("w"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(lease.attempt, 1);
        worker.run_job(lease).await.unwrap();

        let manifests = backend.list_manifests(&tenant, &sub_id).await.unwrap();
        assert_eq!(manifests[0].status, ManifestStatus::Failed);
        assert_eq!(
            publication_error_message(&backend, &tenant, &sub_id).as_deref(),
            Some(FETCH_SECRETS_UNREADABLE)
        );
        let files = backend.list_submit_files(&tenant, &sub_id).await.unwrap();
        assert!(files.iter().any(|f| f.file_type == "error"));
    }

    /// A manifest past its attempt cap goes terminal on that claim even when
    /// the output store cannot take its error artifact: it is failed with the
    /// abandoned message and no artifact, and is not handed out again. The
    /// message reports the cap, not the number of claims made (#3084).
    #[tokio::test]
    async fn test_a_manifest_past_its_attempt_cap_fails_when_its_error_artifact_cannot_be_written()
    {
        for fault in [OutputFault::Open, OutputFault::Write] {
            let backend = Arc::new(SqliteBackend::in_memory().unwrap());
            backend.init_schema().unwrap();
            let tmp = tempfile::tempdir().unwrap();
            let output = Arc::new(FaultOutputStore::new(
                Arc::new(LocalFsOutputStore::new(
                    tmp.path().to_path_buf(),
                    "http://x",
                )),
                fault,
            ));
            let tenant = tenant();
            let sub_id = seed(&backend, &tenant).await;
            let worker = DefaultSubmitWorker::new(
                backend.clone(),
                Arc::new(UnreachableFetcher),
                output,
                WorkerId::new("w"),
            )
            .with_max_attempts(2);

            for expected in 1..=3 {
                let lapsed = backend
                    .claim_next_manifest(&WorkerId::new("w"), StdDuration::from_millis(1))
                    .await
                    .unwrap()
                    .expect("a manifest whose lease lapsed is claimable");
                assert_eq!(lapsed.attempt, expected);
                tokio::time::sleep(StdDuration::from_millis(20)).await;
            }

            let over = backend
                .claim_next_manifest(&WorkerId::new("w"), StdDuration::from_secs(60))
                .await
                .unwrap()
                .expect("the lapsed manifest is claimable again");
            assert_eq!(over.attempt, 4);
            worker.run_job(over).await.unwrap();

            let manifests = backend.list_manifests(&tenant, &sub_id).await.unwrap();
            assert_eq!(manifests[0].status, ManifestStatus::Failed);
            assert!(
                backend
                    .list_submit_files(&tenant, &sub_id)
                    .await
                    .unwrap()
                    .is_empty(),
                "no artifact is published when the output store refused it"
            );
            assert_eq!(
                publication_error_message(&backend, &tenant, &sub_id),
                Some(abandoned_manifest_message(2))
            );
            assert!(
                backend
                    .claim_next_manifest(&WorkerId::new("w"), StdDuration::from_secs(60))
                    .await
                    .unwrap()
                    .is_none(),
                "a failed manifest is not claimed again"
            );
        }
    }

    /// A manifest that cannot be fetched is failed even when the output store
    /// cannot take its error artifact, rather than left `processing` for the
    /// next claim (#3084).
    #[tokio::test]
    async fn test_a_fetch_error_fails_the_manifest_when_its_error_artifact_cannot_be_written() {
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let output = Arc::new(FaultOutputStore::new(
            Arc::new(LocalFsOutputStore::new(
                tmp.path().to_path_buf(),
                "http://x",
            )),
            OutputFault::Open,
        ));
        let tenant = tenant();
        let sub_id = seed(&backend, &tenant).await;
        let worker = DefaultSubmitWorker::new(
            backend.clone(),
            Arc::new(FailingManifestFetcher),
            output,
            WorkerId::new("w"),
        );
        let lease = backend
            .claim_next_manifest(&WorkerId::new("w"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .unwrap();
        worker.run_job(lease).await.unwrap();

        let manifests = backend.list_manifests(&tenant, &sub_id).await.unwrap();
        assert_eq!(manifests[0].status, ManifestStatus::Failed);
        assert!(
            backend
                .list_submit_files(&tenant, &sub_id)
                .await
                .unwrap()
                .is_empty()
        );
        let message = publication_error_message(&backend, &tenant, &sub_id);
        assert!(
            message
                .as_deref()
                .unwrap_or("")
                .contains("unreachable manifest"),
            "{message:?}"
        );
        assert!(
            backend
                .claim_next_manifest(&WorkerId::new("w"), StdDuration::from_secs(60))
                .await
                .unwrap()
                .is_none(),
            "a failed manifest is not claimed again"
        );
    }

    /// A graceful release does not spend an attempt, so restarts alone never
    /// reach the cap (#2664).
    #[tokio::test]
    async fn test_a_released_claim_is_not_an_attempt() {
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tenant = tenant();
        seed(&backend, &tenant).await;

        for _ in 0..5 {
            let lease = backend
                .claim_next_manifest(&WorkerId::new("w"), StdDuration::from_secs(60))
                .await
                .unwrap()
                .expect("a released manifest is claimable");
            assert_eq!(lease.attempt, 1);
            assert!(
                SubmitClaimStrategy::release(backend.as_ref(), lease)
                    .await
                    .unwrap()
            );
        }
    }

    /// Claims the only claimable manifest on a lease that has lapsed by the
    /// time this returns: a run that ended without releasing.
    async fn claim_and_lapse(backend: &Arc<SqliteBackend>) -> ManifestLease {
        let lease = backend
            .claim_next_manifest(&WorkerId::new("w"), StdDuration::from_millis(1))
            .await
            .unwrap()
            .expect("a manifest whose lease lapsed is claimable");
        tokio::time::sleep(StdDuration::from_millis(20)).await;
        lease
    }

    /// Only consecutive runs that advance nothing count toward the attempt
    /// cap (#3083). Two manifests of two tenants lapse together on every run.
    /// The one that finishes a file in each run keeps a clear count and stays
    /// claimable; the one that achieves nothing is abandoned.
    #[tokio::test]
    async fn test_only_the_manifest_without_progress_is_abandoned() {
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let output = Arc::new(LocalFsOutputStore::new(
            tmp.path().to_path_buf(),
            "http://x",
        ));
        let stuck_tenant = tenant();
        let moving_tenant =
            TenantContext::new(TenantId::new("t2"), TenantPermissions::full_access());
        let stuck = seed(&backend, &stuck_tenant).await;
        let moving = seed(&backend, &moving_tenant).await;
        let worker = DefaultSubmitWorker::new(
            backend.clone(),
            Arc::new(UnreachableFetcher),
            output,
            WorkerId::new("w"),
        )
        .with_max_attempts(2);

        for round in 1..=3_u32 {
            for _ in 0..2 {
                let lease = backend
                    .claim_next_manifest(&WorkerId::new("w"), StdDuration::from_millis(400))
                    .await
                    .unwrap()
                    .expect("both manifests are claimable in every round");
                if lease.tenant.tenant_id().as_str() == "t2" {
                    assert_eq!(
                        lease.attempt, 1,
                        "a manifest that finished a file in its last run starts over"
                    );
                    backend
                        .record_output_file_done(&lease, &format!("http://provider/{round}.ndjson"))
                        .await
                        .unwrap();
                } else {
                    assert_eq!(lease.attempt, round);
                }
            }
            tokio::time::sleep(StdDuration::from_millis(450)).await;
        }

        let mut moving_attempt = None;
        for _ in 0..2 {
            let lease = backend
                .claim_next_manifest(&WorkerId::new("w"), StdDuration::from_secs(60))
                .await
                .unwrap()
                .expect("both lapsed manifests are claimable again");
            if lease.tenant.tenant_id().as_str() == "t2" {
                moving_attempt = Some(lease.attempt);
            } else {
                assert_eq!(lease.attempt, 4);
                worker.run_job(lease).await.unwrap();
            }
        }
        assert_eq!(moving_attempt, Some(1));

        let stuck_manifests = backend.list_manifests(&stuck_tenant, &stuck).await.unwrap();
        assert_eq!(
            stuck_manifests[0].status,
            crate::core::bulk_submit::ManifestStatus::Failed
        );
        let moving_manifests = backend
            .list_manifests(&moving_tenant, &moving)
            .await
            .unwrap();
        assert_eq!(
            moving_manifests[0].status,
            crate::core::bulk_submit::ManifestStatus::Processing
        );
        let message = publication_error_message(&backend, &stuck_tenant, &stuck);
        assert!(
            message
                .as_deref()
                .unwrap_or("")
                .contains("manifest abandoned after 2 attempts"),
            "{message:?}"
        );
    }

    /// A batch that commits entries beyond the lines an earlier run of the
    /// file reached clears the attempt count; a batch that only walks lines
    /// already counted, or one with no file to key a watermark on, leaves the
    /// claim charged (#3083).
    #[tokio::test]
    async fn test_a_batch_past_the_file_watermark_clears_the_attempt_count() {
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tenant = tenant();
        let sub_id = seed(&backend, &tenant).await;
        let manifest_id = backend.list_manifests(&tenant, &sub_id).await.unwrap()[0]
            .manifest_id
            .clone();
        let entry = |line: u64| {
            NdjsonEntry::new(
                line,
                "Patient",
                serde_json::json!({"resourceType": "Patient", "id": format!("p{line}")}),
            )
        };
        let in_file = BulkProcessingOptions::new().with_file_url("http://provider/p.ndjson");

        let first = claim_and_lapse(&backend).await;
        assert_eq!(first.attempt, 1);
        backend
            .process_entries(
                &tenant,
                &sub_id,
                &manifest_id,
                vec![entry(1), entry(2)],
                &in_file,
            )
            .await
            .unwrap();

        let second = claim_and_lapse(&backend).await;
        assert_eq!(
            second.attempt, 1,
            "the run that committed new lines is not counted"
        );
        backend
            .process_entries(
                &tenant,
                &sub_id,
                &manifest_id,
                vec![entry(1), entry(2)],
                &in_file,
            )
            .await
            .unwrap();

        let third = claim_and_lapse(&backend).await;
        assert_eq!(
            third.attempt, 2,
            "a run that only re-walked counted lines is charged"
        );
        backend
            .process_entries(&tenant, &sub_id, &manifest_id, vec![entry(3)], &in_file)
            .await
            .unwrap();

        let fourth = claim_and_lapse(&backend).await;
        assert_eq!(fourth.attempt, 1);
        backend
            .process_entries(
                &tenant,
                &sub_id,
                &manifest_id,
                vec![entry(4)],
                &BulkProcessingOptions::new(),
            )
            .await
            .unwrap();

        let fifth = claim_and_lapse(&backend).await;
        assert_eq!(
            fifth.attempt, 2,
            "entries with no file watermark do not clear the count"
        );
    }

    /// Seeds a submission whose single manifest carries the given `import` directives.
    async fn seed_with_import(
        backend: &Arc<SqliteBackend>,
        tenant: &TenantContext,
        directives: &[(String, String)],
    ) -> SubmissionId {
        let sub_id = SubmissionId::generate("mock-system");
        backend
            .create_submission(tenant, &sub_id, None)
            .await
            .unwrap();
        let manifest = backend
            .add_manifest(tenant, &sub_id, Some("http://provider/manifest.json"), None)
            .await
            .unwrap();
        backend
            .set_manifest_fetch_params(
                tenant,
                &sub_id,
                &manifest.manifest_id,
                ManifestFetchParams {
                    import_directives: directives,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        sub_id
    }

    /// A fetcher serving one NDJSON file of `Patient` resources.
    fn patient_fetcher(ndjson: &str) -> Arc<MockFetcher> {
        let mut files = std::collections::HashMap::new();
        files.insert(
            "http://provider/p.ndjson".to_string(),
            ndjson.as_bytes().to_vec(),
        );
        Arc::new(MockFetcher {
            files,
            manifest: RemoteManifest {
                requires_access_token: false,
                output: vec![RemoteFile {
                    resource_type: Some("Patient".to_string()),
                    url: "http://provider/p.ndjson".to_string(),
                    count: Some(1),
                }],
                deleted: vec![],
            },
        })
    }

    /// Ingests a partial Patient over an existing one and returns the stored content.
    async fn ingest_over_existing(directives: &[(String, String)]) -> Value {
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let output = Arc::new(LocalFsOutputStore::new(
            tmp.path().to_path_buf(),
            "http://x",
        ));
        let tenant = tenant();

        // An existing Patient carrying a name the submission never mentions.
        backend
            .create(
                &tenant,
                "Patient",
                json!({
                    "resourceType": "Patient",
                    "id": "p1",
                    "name": [{"family": "Original"}],
                    "gender": "female"
                }),
                helios_fhir::FhirVersion::default_enabled(),
            )
            .await
            .unwrap();

        let sub_id = seed_with_import(&backend, &tenant, directives).await;
        let fetcher =
            patient_fetcher("{\"resourceType\":\"Patient\",\"id\":\"p1\",\"gender\":\"male\"}\n");
        let worker = DefaultSubmitWorker::new(backend.clone(), fetcher, output, WorkerId::new("w"));
        let lease = backend
            .claim_next_manifest(&WorkerId::new("w"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .unwrap();
        worker.run_job(lease).await.unwrap();

        let manifests = backend.list_manifests(&tenant, &sub_id).await.unwrap();
        assert_eq!(
            backend
                .get_entry_counts(&tenant, &sub_id, &manifests[0].manifest_id)
                .await
                .unwrap()
                .success,
            1
        );
        backend
            .read(&tenant, "Patient", "p1")
            .await
            .unwrap()
            .expect("patient still stored")
            .content()
            .clone()
    }

    #[tokio::test]
    async fn test_import_mode_merge_retains_unsubmitted_elements() {
        let stored = ingest_over_existing(&[(
            crate::core::bulk_submit::IMPORT_MODE_PARAMETER_URL.to_string(),
            "merge".to_string(),
        )])
        .await;
        assert_eq!(stored["gender"], json!("male"));
        assert_eq!(stored["name"], json!([{"family": "Original"}]));
    }

    #[tokio::test]
    async fn test_import_mode_replace_is_the_default() {
        // Explicit `replace` and no directive at all must behave identically:
        // the submitted resource wins wholesale.
        for directives in [
            vec![(
                crate::core::bulk_submit::IMPORT_MODE_PARAMETER_URL.to_string(),
                "replace".to_string(),
            )],
            vec![],
        ] {
            let stored = ingest_over_existing(&directives).await;
            assert_eq!(stored["gender"], json!("male"));
            assert!(
                stored.get("name").is_none(),
                "replace must not retain unsubmitted elements, got {stored}"
            );
        }
    }

    #[tokio::test]
    async fn test_worker_partial_success_on_invalid_ndjson() {
        for independent in [false, true] {
            let backend = Arc::new(SqliteBackend::in_memory().unwrap());
            backend.init_schema().unwrap();
            let tmp = tempfile::tempdir().unwrap();
            let output = Arc::new(LocalFsOutputStore::new(
                tmp.path().to_path_buf(),
                "http://x",
            ));
            let tenant = tenant();
            let sub_id = seed(&backend, &tenant).await;

            // One valid Patient, one malformed JSON line.
            let ndjson = "{\"resourceType\":\"Patient\",\"id\":\"ok\"}\nnot-json\n";
            let mut files = std::collections::HashMap::new();
            files.insert(
                "http://provider/p.ndjson".to_string(),
                ndjson.as_bytes().to_vec(),
            );
            let fetcher = Arc::new(MockFetcher {
                files,
                manifest: RemoteManifest {
                    requires_access_token: false,
                    output: vec![RemoteFile {
                        resource_type: Some("Patient".to_string()),
                        url: "http://provider/p.ndjson".to_string(),
                        count: Some(2),
                    }],
                    deleted: vec![],
                },
            });
            let worker = with_test_file_scheduling(
                DefaultSubmitWorker::new(backend.clone(), fetcher, output, WorkerId::new("w")),
                independent,
                2,
            );
            let lease = backend
                .claim_next_manifest(&WorkerId::new("w"), StdDuration::from_secs(60))
                .await
                .unwrap()
                .unwrap();
            worker.run_job(lease).await.unwrap();

            let manifests = backend.list_manifests(&tenant, &sub_id).await.unwrap();
            let counts = backend
                .get_entry_counts(&tenant, &sub_id, &manifests[0].manifest_id)
                .await
                .unwrap();
            // Partial success: one ingested; the malformed line is counted as a
            // failure on the manifest and surfaced as a summary error artifact, and
            // the manifest still completes.
            assert_eq!(counts.success, 1);
            // Exactly one: the malformed line, charged by the worker because no
            // batch saw it, and by nobody else (#969).
            assert_eq!(manifests[0].failed_entries, 1);
            assert_eq!(manifests[0].processed_entries, 1);
            assert_eq!(
                manifests[0].status,
                crate::core::bulk_submit::ManifestStatus::Completed
            );
            let files = backend.list_submit_files(&tenant, &sub_id).await.unwrap();
            assert!(files.iter().any(|f| f.file_type == "error"));
            assert!(files.iter().any(|f| f.file_type == "output"));
        }
    }

    /// A manifest reclaimed after a worker died keeps the progress its earlier
    /// run recorded (#969).
    ///
    /// The worker used to overwrite the counters with the current run's
    /// absolute totals, so a manifest six million entries in reported a single
    /// entry the moment it was re-walked.
    #[tokio::test]
    async fn test_worker_progress_survives_a_reclaimed_manifest() {
        for independent in [false, true] {
            let backend = Arc::new(SqliteBackend::in_memory().unwrap());
            backend.init_schema().unwrap();
            let tmp = tempfile::tempdir().unwrap();
            let output = Arc::new(LocalFsOutputStore::new(
                tmp.path().to_path_buf(),
                "http://x",
            ));
            let tenant = tenant();
            let sub_id = seed(&backend, &tenant).await;

            let lease = backend
                .claim_next_manifest(&WorkerId::new("w"), StdDuration::from_secs(60))
                .await
                .unwrap()
                .unwrap();
            // Stands in for everything an earlier, interrupted run had ingested.
            backend
                .add_manifest_progress(&lease, 6_034_873, 7, 5_564_073)
                .await
                .unwrap();
            assert_eq!(
                backend
                    .get_manifest_for_worker(&lease)
                    .await
                    .unwrap()
                    .last_processed_line,
                5_564_073
            );

            let worker = with_test_file_scheduling(
                DefaultSubmitWorker::new(
                    backend.clone(),
                    patient_fetcher("{\"resourceType\":\"Patient\",\"id\":\"p1\"}\n"),
                    output,
                    WorkerId::new("w"),
                ),
                independent,
                2,
            );
            worker.run_job(lease).await.unwrap();

            let manifests = backend.list_manifests(&tenant, &sub_id).await.unwrap();
            assert_eq!(
                manifests[0].processed_entries, 6_034_874,
                "the re-walked entry must add to the earlier run's total, not replace it"
            );
            assert_eq!(manifests[0].failed_entries, 7);
        }
    }

    /// Records every input file it is asked to open.
    struct RecordingOpens {
        inner: Arc<MockFetcher>,
        opened: std::sync::Mutex<Vec<String>>,
        /// URLs asked for their size, in order.
        probed: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait]
    impl SubmitInputFetcher for RecordingOpens {
        async fn file_size(
            &self,
            tenant: &crate::tenant::TenantId,
            owner: Option<&str>,
            url: &str,
            headers: &[(String, String)],
            requires_token: bool,
            oauth: &[String],
        ) -> StorageResult<Option<u64>> {
            self.probed.lock().unwrap().push(url.to_string());
            self.inner
                .file_size(tenant, owner, url, headers, requires_token, oauth)
                .await
        }

        async fn fetch_manifest(
            &self,
            tenant: &crate::tenant::TenantId,
            owner: Option<&str>,
            url: &str,
            headers: &[(String, String)],
            oauth: &[String],
            key: Option<&Value>,
        ) -> StorageResult<RemoteManifest> {
            self.inner
                .fetch_manifest(tenant, owner, url, headers, oauth, key)
                .await
        }

        async fn open_file_stream(
            &self,
            tenant: &crate::tenant::TenantId,
            owner: Option<&str>,
            url: &str,
            headers: &[(String, String)],
            requires_token: bool,
            oauth: &[String],
            key: Option<&Value>,
        ) -> StorageResult<(Box<dyn tokio::io::AsyncBufRead + Send + Unpin>, Option<u64>)> {
            self.opened.lock().unwrap().push(url.to_string());
            self.inner
                .open_file_stream(tenant, owner, url, headers, requires_token, oauth, key)
                .await
        }
    }

    /// Records the tenant of every fetch it is asked for.
    struct RecordingTenants {
        inner: Arc<MockFetcher>,
        seen: std::sync::Mutex<Vec<(&'static str, String)>>,
    }

    #[async_trait]
    impl SubmitInputFetcher for RecordingTenants {
        async fn fetch_manifest(
            &self,
            tenant: &crate::tenant::TenantId,
            owner: Option<&str>,
            url: &str,
            headers: &[(String, String)],
            oauth: &[String],
            key: Option<&Value>,
        ) -> StorageResult<RemoteManifest> {
            self.seen
                .lock()
                .unwrap()
                .push(("manifest", tenant.as_str().to_string()));
            self.inner
                .fetch_manifest(tenant, owner, url, headers, oauth, key)
                .await
        }

        async fn open_file_stream(
            &self,
            tenant: &crate::tenant::TenantId,
            owner: Option<&str>,
            url: &str,
            headers: &[(String, String)],
            requires_token: bool,
            oauth: &[String],
            key: Option<&Value>,
        ) -> StorageResult<(Box<dyn tokio::io::AsyncBufRead + Send + Unpin>, Option<u64>)> {
            self.seen
                .lock()
                .unwrap()
                .push(("file", tenant.as_str().to_string()));
            self.inner
                .open_file_stream(tenant, owner, url, headers, requires_token, oauth, key)
                .await
        }

        async fn file_size(
            &self,
            tenant: &crate::tenant::TenantId,
            _owner: Option<&str>,
            _url: &str,
            _headers: &[(String, String)],
            _requires_token: bool,
            _oauth: &[String],
        ) -> StorageResult<Option<u64>> {
            self.seen
                .lock()
                .unwrap()
                .push(("size", tenant.as_str().to_string()));
            Ok(None)
        }
    }

    /// Every fetch of a run names the tenant of the leased manifest: the token
    /// provider maps Data Providers to tenants (#2657), so the fetcher must
    /// know whose submission it fetches for, inline and in independent tasks.
    #[tokio::test]
    async fn test_worker_fetches_for_the_leased_manifests_tenant() {
        for independent in [false, true] {
            let backend = Arc::new(SqliteBackend::in_memory().unwrap());
            backend.init_schema().unwrap();
            let tmp = tempfile::tempdir().unwrap();
            let output = Arc::new(LocalFsOutputStore::new(
                tmp.path().to_path_buf(),
                "http://x",
            ));
            let tenant = tenant();
            seed(&backend, &tenant).await;

            let mut files = std::collections::HashMap::new();
            files.insert(
                "http://provider/a.ndjson".to_string(),
                b"{\"resourceType\":\"Patient\",\"id\":\"a1\"}\n".to_vec(),
            );
            let fetcher = Arc::new(RecordingTenants {
                inner: Arc::new(MockFetcher {
                    files,
                    manifest: RemoteManifest {
                        requires_access_token: true,
                        output: vec![RemoteFile {
                            resource_type: Some("Patient".to_string()),
                            url: "http://provider/a.ndjson".to_string(),
                            count: None,
                        }],
                        deleted: vec![],
                    },
                }),
                seen: std::sync::Mutex::new(Vec::new()),
            });
            let lease = backend
                .claim_next_manifest(&WorkerId::new("w"), StdDuration::from_secs(60))
                .await
                .unwrap()
                .unwrap();
            let worker = with_test_file_scheduling(
                DefaultSubmitWorker::new(
                    backend.clone(),
                    Arc::clone(&fetcher),
                    output,
                    WorkerId::new("w"),
                ),
                independent,
                2,
            );
            worker.run_job(lease).await.unwrap();

            let seen = fetcher.seen.lock().unwrap().clone();
            let tenant_id = tenant.tenant_id().as_str().to_string();
            assert_eq!(
                seen,
                vec![
                    ("manifest", tenant_id.clone()),
                    ("size", tenant_id.clone()),
                    ("file", tenant_id),
                ],
                "independent={independent}"
            );
        }
    }

    /// An output file whose declared `type` is not, exactly, a resource type
    /// of the submission's FHIR version, or that declares no type, is refused
    /// without a request: no probe, no download. It fails the manifest with a
    /// file-level error that quotes the type, and the other files are
    /// ingested.
    #[tokio::test]
    async fn test_worker_refuses_an_output_file_of_an_unknown_type_without_fetching_it() {
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let output = Arc::new(LocalFsOutputStore::new(
            tmp.path().to_path_buf(),
            "http://x",
        ));
        let tenant = tenant();
        let sub_id = seed(&backend, &tenant).await;

        let mut files = std::collections::HashMap::new();
        files.insert(
            "http://provider/patients.ndjson".to_string(),
            b"{\"resourceType\":\"Patient\",\"id\":\"p1\"}\n".to_vec(),
        );
        for url in [
            "http://provider/script.ndjson",
            "http://provider/lower.ndjson",
        ] {
            files.insert(
                url.to_string(),
                b"{\"resourceType\":\"<script>\",\"id\":\"x\"}\n".to_vec(),
            );
        }
        // Without a declared type the ingest reads a file as `Resource`, so
        // this entry would be stored under that abstract type.
        files.insert(
            "http://provider/untyped.ndjson".to_string(),
            b"{\"resourceType\":\"Resource\",\"id\":\"r1\"}\n".to_vec(),
        );
        let remote = |resource_type: &str, url: &str| RemoteFile {
            resource_type: Some(resource_type.to_string()),
            url: url.to_string(),
            count: None,
        };
        let fetcher = Arc::new(RecordingOpens {
            inner: Arc::new(MockFetcher {
                files,
                manifest: RemoteManifest {
                    requires_access_token: false,
                    output: vec![
                        remote("Patient", "http://provider/patients.ndjson"),
                        remote("<script>", "http://provider/script.ndjson"),
                        remote("patient", "http://provider/lower.ndjson"),
                        RemoteFile {
                            resource_type: None,
                            url: "http://provider/untyped.ndjson".to_string(),
                            count: None,
                        },
                    ],
                    deleted: vec![],
                },
            }),
            opened: std::sync::Mutex::new(Vec::new()),
            probed: std::sync::Mutex::new(Vec::new()),
        });
        let lease = backend
            .claim_next_manifest(&WorkerId::new("w"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .unwrap();
        let worker = DefaultSubmitWorker::new(
            backend.clone(),
            Arc::clone(&fetcher),
            output,
            WorkerId::new("w"),
        );
        worker.run_job(lease).await.unwrap();

        assert_eq!(
            *fetcher.opened.lock().unwrap(),
            vec!["http://provider/patients.ndjson".to_string()],
            "a file of a refused type is never opened"
        );
        assert_eq!(
            *fetcher.probed.lock().unwrap(),
            vec!["http://provider/patients.ndjson".to_string()],
            "a file of a refused type is never asked for its size"
        );
        let manifests = backend.list_manifests(&tenant, &sub_id).await.unwrap();
        assert_eq!(manifests[0].status, ManifestStatus::Failed);
        assert!(
            backend
                .read(&tenant, "Patient", "p1")
                .await
                .unwrap()
                .is_some(),
            "the file of a known type is ingested"
        );
        assert!(
            backend
                .read(&tenant, "Resource", "r1")
                .await
                .unwrap()
                .is_none(),
            "an entry of a file that declares no type is not stored"
        );

        let mut artifacts = String::new();
        let mut dirs = vec![tmp.path().to_path_buf()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    dirs.push(path);
                } else {
                    artifacts.push_str(&std::fs::read_to_string(&path).unwrap_or_default());
                }
            }
        }
        assert!(
            artifacts.contains("untyped.ndjson: it declares no type"),
            "{artifacts}"
        );
        for declared in [r#"\"<script>\""#, r#"\"patient\""#] {
            assert!(
                artifacts.contains(&format!(
                    "its type {declared} is not a FHIR {} resource type",
                    FhirVersion::default()
                )),
                "{declared}: {artifacts}"
            );
        }
    }

    /// A reclaimed manifest skips the output files an earlier run walked to
    /// their end and ingests only the rest (#1610). The first run records each
    /// file as it finishes; a stale lease cannot record one.
    #[tokio::test]
    async fn test_worker_skips_output_files_an_earlier_run_completed() {
        for independent in [false, true] {
            let backend = Arc::new(SqliteBackend::in_memory().unwrap());
            backend.init_schema().unwrap();
            let tmp = tempfile::tempdir().unwrap();
            let output = Arc::new(LocalFsOutputStore::new(
                tmp.path().to_path_buf(),
                "http://x",
            ));
            let tenant = tenant();
            let sub_id = seed(&backend, &tenant).await;

            let mut files = std::collections::HashMap::new();
            files.insert(
                "http://provider/a.ndjson".to_string(),
                b"{\"resourceType\":\"Patient\",\"id\":\"a1\"}\n".to_vec(),
            );
            files.insert(
                "http://provider/b.ndjson".to_string(),
                b"{\"resourceType\":\"Patient\",\"id\":\"b1\"}\n{\"resourceType\":\"Patient\",\"id\":\"b2\"}\n"
                    .to_vec(),
            );
            let remote = |url: &str| RemoteFile {
                resource_type: Some("Patient".to_string()),
                url: url.to_string(),
                count: None,
            };
            let fetcher = Arc::new(RecordingOpens {
                inner: Arc::new(MockFetcher {
                    files,
                    manifest: RemoteManifest {
                        requires_access_token: false,
                        output: vec![
                            remote("http://provider/a.ndjson"),
                            remote("http://provider/b.ndjson"),
                        ],
                        deleted: vec![],
                    },
                }),
                opened: std::sync::Mutex::new(Vec::new()),
                probed: std::sync::Mutex::new(Vec::new()),
            });

            // Stands in for an earlier run that finished file a and died in b.
            let lease = backend
                .claim_next_manifest(&WorkerId::new("w"), StdDuration::from_secs(60))
                .await
                .unwrap()
                .unwrap();
            backend
                .record_output_file_done(&lease, "http://provider/a.ndjson")
                .await
                .unwrap();
            backend
                .record_output_file_done(&lease, "http://provider/a.ndjson")
                .await
                .expect("recording a file twice is not an error");
            let mut stale = lease.clone();
            stale.fencing_token += 1;
            assert!(matches!(
                backend
                    .record_output_file_done(&stale, "http://provider/b.ndjson")
                    .await,
                Err(LeaseError::LeaseLost { .. })
            ));
            assert_eq!(
                backend
                    .get_manifest_for_worker(&lease)
                    .await
                    .unwrap()
                    .completed_output_files,
                vec!["http://provider/a.ndjson".to_string()]
            );

            let worker = with_test_file_scheduling(
                DefaultSubmitWorker::new(
                    backend.clone(),
                    Arc::clone(&fetcher),
                    output,
                    WorkerId::new("w"),
                ),
                independent,
                2,
            );
            worker.run_job(lease).await.unwrap();

            assert_eq!(
                *fetcher.opened.lock().unwrap(),
                vec!["http://provider/b.ndjson".to_string()],
                "the completed file must not be fetched again"
            );
            let manifests = backend.list_manifests(&tenant, &sub_id).await.unwrap();
            assert_eq!(manifests[0].status, ManifestStatus::Completed);
            assert_eq!(manifests[0].processed_entries, 2);
            assert_eq!(
                manifests[0].files_done, 2,
                "a skipped file still counts as done"
            );
            let completed: i64 = backend
                .get_connection()
                .unwrap()
                .query_row(
                    "SELECT COUNT(*) FROM bulk_manifest_file_progress WHERE completed = 1",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                completed, 2,
                "the run records the file it walked to its end"
            );
        }
    }

    /// A reclaimed manifest resumes its unfinished file past the lines an
    /// earlier run committed (#1610): those lines are neither parsed nor
    /// ingested again, so the resources they carry keep their version, and
    /// the rest of the file is ingested and counted.
    #[tokio::test]
    async fn test_worker_resumes_the_in_flight_file_past_its_committed_lines() {
        for independent in [false, true] {
            let backend = Arc::new(SqliteBackend::in_memory().unwrap());
            backend.init_schema().unwrap();
            let tmp = tempfile::tempdir().unwrap();
            let output = Arc::new(LocalFsOutputStore::new(
                tmp.path().to_path_buf(),
                "http://x",
            ));
            let tenant = tenant();
            let sub_id = seed(&backend, &tenant).await;
            let manifest_id = backend.list_manifests(&tenant, &sub_id).await.unwrap()[0]
                .manifest_id
                .clone();
            let patient = |id: &str| serde_json::json!({"resourceType": "Patient", "id": id});
            let ndjson: String = ["p1", "p2", "p3", "p4"]
                .iter()
                .map(|id| format!("{}\n", patient(id)))
                .collect();

            // Stands in for an earlier run that committed lines 1 and 2 of the
            // file and died before line 3: its batches were charged under its
            // lease, then the lease went back to the queue.
            let earlier = backend
                .claim_next_manifest(&WorkerId::new("w1"), StdDuration::from_secs(60))
                .await
                .unwrap()
                .unwrap();
            backend
                .process_entries(
                    &tenant,
                    &sub_id,
                    &manifest_id,
                    vec![
                        NdjsonEntry::new(1, "Patient", patient("p1")),
                        NdjsonEntry::new(2, "Patient", patient("p2")),
                    ],
                    &BulkProcessingOptions::new().with_file_url("http://provider/p.ndjson"),
                )
                .await
                .unwrap();
            assert!(
                SubmitClaimStrategy::release(backend.as_ref(), earlier)
                    .await
                    .unwrap()
            );

            let lease = backend
                .claim_next_manifest(&WorkerId::new("w"), StdDuration::from_secs(60))
                .await
                .unwrap()
                .expect("the released manifest is claimable again");
            let view = backend.get_manifest_for_worker(&lease).await.unwrap();
            assert_eq!(
                view.file_resume_lines,
                vec![("http://provider/p.ndjson".to_string(), 2)]
            );
            assert!(view.completed_output_files.is_empty());

            let worker = with_test_file_scheduling(
                DefaultSubmitWorker::new(
                    backend.clone(),
                    patient_fetcher(&ndjson),
                    output,
                    WorkerId::new("w"),
                ),
                independent,
                2,
            )
            .with_batch_size(1);
            worker.run_job(lease).await.unwrap();

            let manifests = backend.list_manifests(&tenant, &sub_id).await.unwrap();
            assert_eq!(manifests[0].status, ManifestStatus::Completed);
            assert_eq!(
                manifests[0].processed_entries, 4,
                "independent={independent}: two lines from the earlier run plus two from this one"
            );
            let counts = backend
                .get_entry_counts(&tenant, &sub_id, &manifest_id)
                .await
                .unwrap();
            assert_eq!(counts.success, 4);
            for (id, version) in [("p1", "1"), ("p2", "1"), ("p3", "1"), ("p4", "1")] {
                let stored = backend
                    .read(&tenant, "Patient", id)
                    .await
                    .unwrap()
                    .unwrap_or_else(|| panic!("{id} is stored"));
                assert_eq!(
                    stored.content_with_meta()["meta"]["versionId"],
                    version,
                    "independent={independent}: {id} is written exactly once"
                );
            }
            let completed: i64 = backend
                .get_connection()
                .unwrap()
                .query_row(
                    "SELECT completed FROM bulk_manifest_file_progress WHERE file_url = ?1",
                    ["http://provider/p.ndjson"],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(completed, 1);
        }
    }

    /// Starts the server's shutdown as the first input file is opened, so the
    /// ingest is under way when the worker notices.
    struct ShutdownOnOpen {
        inner: Arc<MockFetcher>,
        shutdown: tokio_util::sync::CancellationToken,
    }

    #[async_trait]
    impl SubmitInputFetcher for ShutdownOnOpen {
        async fn fetch_manifest(
            &self,
            tenant: &crate::tenant::TenantId,
            owner: Option<&str>,
            url: &str,
            headers: &[(String, String)],
            oauth: &[String],
            key: Option<&Value>,
        ) -> StorageResult<RemoteManifest> {
            self.inner
                .fetch_manifest(tenant, owner, url, headers, oauth, key)
                .await
        }

        async fn open_file_stream(
            &self,
            tenant: &crate::tenant::TenantId,
            owner: Option<&str>,
            url: &str,
            headers: &[(String, String)],
            requires_token: bool,
            oauth: &[String],
            key: Option<&Value>,
        ) -> StorageResult<(Box<dyn tokio::io::AsyncBufRead + Send + Unpin>, Option<u64>)> {
            self.shutdown.cancel();
            tokio::task::yield_now().await;
            self.inner
                .open_file_stream(tenant, owner, url, headers, requires_token, oauth, key)
                .await
        }
    }

    /// A shutdown mid-ingest stops the manifest without publishing anything
    /// and hands the lease back: the manifest is `pending` again, and the next
    /// worker to claim it ingests every entry and completes it (#1531).
    #[tokio::test]
    async fn test_worker_releases_its_lease_on_shutdown() {
        for independent in [false, true] {
            let backend = Arc::new(SqliteBackend::in_memory().unwrap());
            backend.init_schema().unwrap();
            let tmp = tempfile::tempdir().unwrap();
            let output = Arc::new(LocalFsOutputStore::new(
                tmp.path().to_path_buf(),
                "http://x",
            ));
            let tenant = tenant();
            let sub_id = seed(&backend, &tenant).await;
            let ndjson: String = (0..50)
                .map(|i| format!("{{\"resourceType\":\"Patient\",\"id\":\"p{i}\"}}\n"))
                .collect();

            let shutdown = tokio_util::sync::CancellationToken::new();
            let fetcher = Arc::new(ShutdownOnOpen {
                inner: patient_fetcher(&ndjson),
                shutdown: shutdown.clone(),
            });
            let worker = with_test_file_scheduling(
                DefaultSubmitWorker::new(
                    backend.clone(),
                    fetcher,
                    Arc::clone(&output),
                    WorkerId::new("w1"),
                ),
                independent,
                2,
            )
            .with_batch_size(1)
            .with_shutdown(shutdown);
            let lease = backend
                .claim_next_manifest(&WorkerId::new("w1"), StdDuration::from_secs(60))
                .await
                .unwrap()
                .unwrap();
            worker.run_job(lease).await.unwrap();

            let manifests = backend.list_manifests(&tenant, &sub_id).await.unwrap();
            assert_eq!(
                manifests[0].status,
                crate::core::bulk_submit::ManifestStatus::Pending,
                "independent={independent}: the manifest is queued again"
            );
            assert!(
                backend
                    .list_submit_files(&tenant, &sub_id)
                    .await
                    .unwrap()
                    .is_empty(),
                "independent={independent}: a released run publishes nothing"
            );

            let lease = backend
                .claim_next_manifest(&WorkerId::new("w2"), StdDuration::from_secs(60))
                .await
                .unwrap()
                .expect("the released manifest is claimable at once");
            let worker = with_test_file_scheduling(
                DefaultSubmitWorker::new(
                    backend.clone(),
                    patient_fetcher(&ndjson),
                    output,
                    WorkerId::new("w2"),
                ),
                independent,
                2,
            )
            .with_batch_size(1);
            worker.run_job(lease).await.unwrap();

            let manifests = backend.list_manifests(&tenant, &sub_id).await.unwrap();
            assert_eq!(
                manifests[0].status,
                crate::core::bulk_submit::ManifestStatus::Completed
            );
            let counts = backend
                .get_entry_counts(&tenant, &sub_id, &manifests[0].manifest_id)
                .await
                .unwrap();
            assert_eq!(counts.success, 50, "independent={independent}");
        }
    }

    #[tokio::test]
    async fn concurrent_file_errors_use_deterministic_source_indexes() {
        use tokio::io::AsyncReadExt;

        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let tenant = tenant();
        let sub_id = SubmissionId::generate("concurrent-errors");
        backend
            .create_submission(&tenant, &sub_id, None)
            .await
            .unwrap();
        let _manifest = backend
            .add_manifest(
                &tenant,
                &sub_id,
                Some("http://provider/concurrent-errors.json"),
                None,
            )
            .await
            .unwrap();
        let lease = backend
            .claim_next_manifest(
                &WorkerId::new("concurrent-errors-worker"),
                StdDuration::from_secs(60),
            )
            .await
            .unwrap()
            .unwrap();

        let mut failing_urls = std::collections::BTreeSet::new();
        let mut output_files = Vec::new();
        for index in 0..3 {
            let url = format!("http://provider/fail-{index}.ndjson");
            output_files.push(RemoteFile {
                resource_type: Some("Patient".to_string()),
                url: url.clone(),
                count: Some(1),
            });
            failing_urls.insert(url);
        }
        let deleted_url = "http://provider/deleted.ndjson".to_string();
        failing_urls.insert(deleted_url.clone());
        let fetcher = Arc::new(SelectiveFailureFetcher {
            inner: MockFetcher {
                files: std::collections::HashMap::new(),
                manifest: RemoteManifest {
                    requires_access_token: false,
                    output: output_files,
                    deleted: vec![RemoteFile {
                        resource_type: Some("Bundle".to_string()),
                        url: deleted_url.clone(),
                        count: Some(1),
                    }],
                },
            },
            failing_urls,
        });
        let output = Arc::new(LocalFsOutputStore::new(
            tmp.path().join("objects"),
            "http://localhost",
        ));
        let worker = DefaultSubmitWorker::new(
            backend.clone(),
            fetcher,
            output.clone(),
            WorkerId::new("concurrent-errors-worker"),
        )
        .with_file_concurrency(3)
        .with_independent_file_tasks();
        worker.run_job(lease.clone()).await.unwrap();

        // Every input file failed to open: the manifest is failed (#1127), and
        // its error artifacts are still published below.
        let manifests = backend.list_manifests(&tenant, &sub_id).await.unwrap();
        assert_eq!(manifests[0].status, ManifestStatus::Failed);
        let errors = backend
            .list_submit_files(&tenant, &sub_id)
            .await
            .unwrap()
            .into_iter()
            .collect::<Vec<_>>();
        // One artifact per failed file and nothing else: no line was ever read,
        // so there is no uncaptured *entry* failure to summarize. The part-0
        // summary these failures used to also produce claimed they "could not
        // be parsed", which was never true of a file that failed to open (#1127).
        assert_eq!(errors.len(), 4);
        assert!(errors.iter().all(|row| row.file_type == "error"
            && row.resource_type.as_deref() == Some("OperationOutcome")
            && row.line_count == 1));
        let part_indexes = errors
            .iter()
            .map(|row| row.part_index)
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            part_indexes.into_iter().collect::<Vec<_>>(),
            vec![2, 3, 4, 5],
            "the per-file artifacts keep their deterministic source indexes"
        );
        let locators = errors
            .iter()
            .map(|row| row.file_path.as_str())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(locators.len(), 4);

        for row in errors {
            let expected_url = match row.part_index {
                2 => "http://provider/fail-0.ndjson",
                3 => "http://provider/fail-1.ndjson",
                4 => "http://provider/fail-2.ndjson",
                5 => deleted_url.as_str(),
                _ => panic!("unexpected error part {}", row.part_index),
            };
            assert_eq!(row.count_severity, Some(json!({"error": 1})));

            let key = ExportPartKey {
                tenant_id: tenant.tenant_id().as_str().to_string(),
                job_id: submission_output_job_id(&sub_id),
                resource_type: row.file_path.clone(),
                file_type: row.file_type.clone(),
                part_index: row.part_index,
                fencing_token: row.fencing_token,
            };
            let mut reader = output.open_reader(&key).await.unwrap();
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes).await.unwrap();
            assert_eq!(row.byte_count, bytes.len() as u64);
            let outcome: Value =
                serde_json::from_str(std::str::from_utf8(&bytes).unwrap()).unwrap();
            let diagnostic = outcome["issue"][0]["diagnostics"].as_str().unwrap();
            assert!(diagnostic.contains(expected_url));
            assert!(diagnostic.contains("unavailable input"));
        }
    }

    #[tokio::test]
    async fn already_published_helper_replays_return_false() {
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let tenant = tenant();
        let _sub_id = seed(&backend, &tenant).await;
        let lease = backend
            .claim_next_manifest(
                &WorkerId::new("already-published"),
                StdDuration::from_secs(60),
            )
            .await
            .unwrap()
            .unwrap();
        let worker = DefaultSubmitWorker::new(
            backend.clone(),
            patient_fetcher(""),
            Arc::new(LocalFsOutputStore::new(
                tmp.path().to_path_buf(),
                "http://localhost",
            )),
            WorkerId::new("already-published"),
        );

        let keeper = LeaseKeeper::spawn(
            Arc::new(JobStoreRenewal(Arc::clone(&backend))),
            lease.clone(),
            ByteProgress::default(),
            CancelToken::new(),
        );
        let first = worker
            .publish_collected_artifacts(
                &lease,
                keeper,
                Vec::new(),
                ManifestPublicationStatus::Completed,
                None,
            )
            .await;
        assert!(first.unwrap());

        let keeper = LeaseKeeper::spawn(
            Arc::new(JobStoreRenewal(Arc::clone(&backend))),
            lease.clone(),
            ByteProgress::default(),
            CancelToken::new(),
        );
        let second = worker
            .publish_collected_artifacts(
                &lease,
                keeper,
                Vec::new(),
                ManifestPublicationStatus::Completed,
                None,
            )
            .await;
        assert!(!second.unwrap());
    }

    #[tokio::test]
    async fn slow_finalize_keeps_lease_alive_for_reclaimer() {
        use tokio::io::AsyncReadExt;

        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let tenant = tenant();
        let sub_id = SubmissionId::generate("slow-finalize");
        backend
            .create_submission(&tenant, &sub_id, None)
            .await
            .unwrap();
        let manifest = backend
            .add_manifest(
                &tenant,
                &sub_id,
                Some("http://provider/slow-finalize.json"),
                None,
            )
            .await
            .unwrap();
        let lease = backend
            .claim_next_manifest(&WorkerId::new("slow-finalize"), StdDuration::from_secs(2))
            .await
            .unwrap()
            .unwrap();

        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let output = Arc::new(SlowFinalize {
            inner: Arc::new(LocalFsOutputStore::new(
                tmp.path().join("objects"),
                "http://localhost",
            )),
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        });
        let worker = DefaultSubmitWorker::new(
            backend.clone(),
            patient_fetcher("{\"resourceType\":\"Patient\",\"id\":\"slow-finalize\"}\n"),
            output.clone(),
            WorkerId::new("slow-finalize"),
        );
        let run = {
            let lease = lease.clone();
            tokio::spawn(async move { worker.run_job(lease).await })
        };
        tokio::time::timeout(StdDuration::from_secs(10), entered.notified())
            .await
            .unwrap();
        tokio::time::sleep(StdDuration::from_millis(2200)).await;
        assert_eq!(
            backend.list_manifests(&tenant, &sub_id).await.unwrap()[0].status,
            ManifestStatus::Processing
        );
        assert!(
            backend
                .claim_next_manifest(
                    &WorkerId::new("slow-finalize-reclaimer"),
                    StdDuration::from_secs(2),
                )
                .await
                .unwrap()
                .is_none()
        );

        release.notify_one();

        let result = tokio::time::timeout(StdDuration::from_secs(10), run)
            .await
            .unwrap()
            .unwrap();
        result.unwrap();
        let manifests = backend.list_manifests(&tenant, &sub_id).await.unwrap();
        assert_eq!(manifests[0].status, ManifestStatus::Completed);
        let rows = backend.list_submit_files(&tenant, &sub_id).await.unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(
            (
                row.file_type.as_str(),
                row.resource_type.as_deref(),
                row.part_index,
                row.fencing_token
            ),
            ("output", Some("Patient"), 0, lease.fencing_token)
        );
        let expected_key = submit_artifact_key(
            &tenant,
            &sub_id,
            &manifest.manifest_id,
            "output",
            Some("Patient"),
            0,
            lease.fencing_token,
        );
        assert_eq!(row.file_path, expected_key.resource_type);
        let key = ExportPartKey {
            tenant_id: tenant.tenant_id().as_str().to_string(),
            job_id: submission_output_job_id(&sub_id),
            resource_type: row.file_path.clone(),
            file_type: row.file_type.clone(),
            part_index: row.part_index,
            fencing_token: row.fencing_token,
        };
        let mut reader = output.open_reader(&key).await.unwrap();
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(row.line_count, 1);
        assert_eq!(row.byte_count, bytes.len() as u64);
        assert_eq!(
            std::str::from_utf8(&bytes).unwrap(),
            "{\"reference\":\"Patient/slow-finalize\"}\n"
        );
    }

    /// Losing the lease while receipts are being finalized is quiet, exactly
    /// like losing it mid-file: the run abandons the manifest without
    /// publishing anything, and the worker that took the lease over recovers
    /// the manifest on its own.
    #[tokio::test]
    async fn receipt_finalize_abandons_the_run_when_its_lease_is_taken_over() {
        use tokio::io::AsyncReadExt;

        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let tenant = tenant();
        let sub_id = SubmissionId::generate("receipt-lease-loss");
        backend
            .create_submission(&tenant, &sub_id, None)
            .await
            .unwrap();
        let manifest = backend
            .add_manifest(
                &tenant,
                &sub_id,
                Some("http://provider/receipt-lease-loss.json"),
                None,
            )
            .await
            .unwrap();
        let lease = backend
            .claim_next_manifest(
                &WorkerId::new("receipt-lease-loss"),
                StdDuration::from_secs(2),
            )
            .await
            .unwrap()
            .unwrap();

        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let slow_output = Arc::new(SlowFinalize {
            inner: Arc::new(LocalFsOutputStore::new(
                tmp.path().join("objects"),
                "http://localhost",
            )),
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        });
        let worker = DefaultSubmitWorker::new(
            backend.clone(),
            patient_fetcher("{\"resourceType\":\"Patient\",\"id\":\"receipt-lease-loss\"}\n"),
            Arc::clone(&slow_output),
            WorkerId::new("receipt-lease-loss"),
        );
        let run = {
            let lease = lease.clone();
            tokio::spawn(async move { worker.run_job(lease).await })
        };
        tokio::time::timeout(StdDuration::from_secs(10), entered.notified())
            .await
            .expect("the run has to reach receipt finalization");

        // Expire the lease under the blocked finalize and hand it over, as a
        // reclaimer would once the heartbeat window has passed. Rewriting the
        // worker also fails the abandoned run's next heartbeat.
        backend
            .get_connection()
            .unwrap()
            .execute(
                "UPDATE bulk_manifests
                 SET worker_id = 'receipt-lease-loss-reclaimer',
                     lease_expiry = '1970-01-01T00:00:00Z'
                 WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3
                   AND manifest_id = ?4",
                params![
                    tenant.tenant_id().as_str(),
                    sub_id.submitter,
                    sub_id.submission_id,
                    manifest.manifest_id,
                ],
            )
            .unwrap();
        let replacement = backend
            .claim_next_manifest(
                &WorkerId::new("receipt-lease-loss-reclaimer"),
                StdDuration::from_secs(60),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(replacement.manifest_id, manifest.manifest_id);
        assert!(replacement.fencing_token > lease.fencing_token);

        let abandoned = tokio::time::timeout(StdDuration::from_secs(5), run)
            .await
            .expect("the run must abandon a manifest it no longer holds")
            .unwrap();
        abandoned.unwrap();
        assert_eq!(
            backend.list_manifests(&tenant, &sub_id).await.unwrap()[0].status,
            ManifestStatus::Processing,
            "the reclaimer owns the manifest now"
        );
        assert!(
            backend
                .list_submit_files(&tenant, &sub_id)
                .await
                .unwrap()
                .is_empty(),
            "a lease-lost run publishes neither output nor error parts"
        );
        // The abandoned run never finalized its part. A scratch file under the
        // output store may survive the cancellation — that is the store's
        // pre-existing behavior — but the finalized artifact must not.
        let abandoned_key = submit_artifact_key(
            &tenant,
            &sub_id,
            &manifest.manifest_id,
            "output",
            Some("Patient"),
            0,
            lease.fencing_token,
        );
        assert!(
            slow_output.open_reader(&abandoned_key).await.is_err(),
            "the abandoned run must not leave a finalized part behind"
        );

        // The reclaimer recovers the manifest normally: exact references, its
        // own fencing token. It shares the abandoned run's store root on
        // purpose — the fencing token in the part locator is what keeps the two
        // runs' artifacts apart. The slow store never finished a part, so
        // nothing has to release it.
        let live_output = Arc::clone(&slow_output.inner);
        let live_worker = DefaultSubmitWorker::new(
            backend.clone(),
            patient_fetcher("{\"resourceType\":\"Patient\",\"id\":\"receipt-lease-loss\"}\n"),
            live_output.clone(),
            WorkerId::new("receipt-lease-loss-reclaimer"),
        );
        live_worker.run_job(replacement.clone()).await.unwrap();

        let manifests = backend.list_manifests(&tenant, &sub_id).await.unwrap();
        assert_eq!(manifests[0].status, ManifestStatus::Completed);
        let rows = backend.list_submit_files(&tenant, &sub_id).await.unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(
            (
                row.file_type.as_str(),
                row.resource_type.as_deref(),
                row.part_index,
                row.fencing_token
            ),
            ("output", Some("Patient"), 0, replacement.fencing_token)
        );
        assert_eq!(row.line_count, 1);
        let expected_key = submit_artifact_key(
            &tenant,
            &sub_id,
            &manifest.manifest_id,
            "output",
            Some("Patient"),
            0,
            replacement.fencing_token,
        );
        assert_eq!(row.file_path, expected_key.resource_type);
        let key = ExportPartKey {
            tenant_id: tenant.tenant_id().as_str().to_string(),
            job_id: submission_output_job_id(&sub_id),
            resource_type: row.file_path.clone(),
            file_type: row.file_type.clone(),
            part_index: row.part_index,
            fencing_token: row.fencing_token,
        };
        let mut reader = live_output.open_reader(&key).await.unwrap();
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(row.byte_count, bytes.len() as u64);
        assert_eq!(
            std::str::from_utf8(&bytes).unwrap(),
            "{\"reference\":\"Patient/receipt-lease-loss\"}\n"
        );
    }

    #[tokio::test]
    async fn second_finalize_failure_hides_the_set_until_live_recovery() {
        use tokio::io::AsyncReadExt;

        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let tenant = tenant();
        let sub_id = SubmissionId::generate("finalize-failure");
        backend
            .create_submission(&tenant, &sub_id, None)
            .await
            .unwrap();
        let manifest = backend
            .add_manifest(
                &tenant,
                &sub_id,
                Some("http://provider/finalize-failure.json"),
                None,
            )
            .await
            .unwrap();
        let old = backend
            .claim_next_manifest(
                &WorkerId::new("finalize-failure-old"),
                StdDuration::from_secs(60),
            )
            .await
            .unwrap()
            .unwrap();

        let mut files = std::collections::HashMap::new();
        let mut output_files = Vec::new();
        for resource_type in ["Condition", "Patient"] {
            let url = format!("http://provider/{resource_type}.ndjson");
            files.insert(
                url.clone(),
                format!("{{\"resourceType\":\"{resource_type}\",\"id\":\"one\"}}\n").into_bytes(),
            );
            output_files.push(RemoteFile {
                resource_type: Some(resource_type.to_string()),
                url,
                count: Some(1),
            });
        }
        let fetcher = Arc::new(MockFetcher {
            files,
            manifest: RemoteManifest {
                requires_access_token: false,
                output: output_files,
                deleted: vec![],
            },
        });
        let output = Arc::new(LocalFsOutputStore::new(
            tmp.path().join("objects"),
            "http://localhost",
        ));
        let failing_output = Arc::new(FaultOutputStore::new(
            Arc::clone(&output),
            OutputFault::Finalize(1),
        ));
        let failing_worker = DefaultSubmitWorker::new(
            backend.clone(),
            fetcher.clone(),
            failing_output,
            WorkerId::new("finalize-failure-old"),
        );
        let failed_result = failing_worker.run_job(old.clone()).await;
        match failed_result {
            Err(StorageError::Backend(crate::error::BackendError::Internal {
                backend_name,
                message,
                source: None,
            })) => {
                assert_eq!(backend_name, "bulk-submit-worker-test");
                assert_eq!(message, "finalize attempt 1 forced failure");
            }
            other => panic!("expected the forced second-finalize error, got {other:?}"),
        }
        assert!(
            backend
                .list_submit_files(&tenant, &sub_id)
                .await
                .unwrap()
                .is_empty()
        );

        backend
            .get_connection()
            .unwrap()
            .execute(
                "UPDATE bulk_manifests SET lease_expiry = '1970-01-01T00:00:00Z'
                 WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3
                   AND manifest_id = ?4",
                params![
                    tenant.tenant_id().as_str(),
                    sub_id.submitter,
                    sub_id.submission_id,
                    manifest.manifest_id,
                ],
            )
            .unwrap();
        let replacement = backend
            .claim_next_manifest(
                &WorkerId::new("finalize-failure-live"),
                StdDuration::from_secs(60),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(replacement.manifest_id, manifest.manifest_id);
        assert!(replacement.fencing_token > old.fencing_token);

        let live_worker = DefaultSubmitWorker::new(
            backend.clone(),
            fetcher,
            Arc::clone(&output),
            WorkerId::new("finalize-failure-live"),
        );
        live_worker.run_job(replacement.clone()).await.unwrap();

        let manifests = backend.list_manifests(&tenant, &sub_id).await.unwrap();
        assert_eq!(manifests[0].status, ManifestStatus::Completed);
        let mut outputs = backend
            .list_submit_files(&tenant, &sub_id)
            .await
            .unwrap()
            .into_iter()
            .map(|row| {
                (
                    row.resource_type.clone().unwrap(),
                    row.part_index,
                    row.fencing_token,
                    row.file_path,
                    row.line_count,
                    row.byte_count,
                )
            })
            .collect::<Vec<_>>();
        outputs.sort_by_key(|row| (row.0.clone(), row.1));
        let expected_outputs = ["Condition", "Patient"]
            .into_iter()
            .enumerate()
            .map(|(part_index, resource_type)| {
                let key = submit_artifact_key(
                    &tenant,
                    &sub_id,
                    &manifest.manifest_id,
                    "output",
                    Some(resource_type),
                    part_index as u32,
                    replacement.fencing_token,
                );
                (
                    resource_type.to_string(),
                    part_index as u32,
                    replacement.fencing_token,
                    key.resource_type,
                    1,
                    format!("{{\"reference\":\"{resource_type}/one\"}}\n").len() as u64,
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(outputs, expected_outputs);
        for (resource_type, part_index, fencing_token, file_path, line_count, byte_count) in outputs
        {
            let key = ExportPartKey {
                tenant_id: tenant.tenant_id().as_str().to_string(),
                job_id: submission_output_job_id(&sub_id),
                resource_type: file_path,
                file_type: "output".to_string(),
                part_index,
                fencing_token,
            };
            let mut reader = output.open_reader(&key).await.unwrap();
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes).await.unwrap();
            let expected_bytes = format!("{{\"reference\":\"{resource_type}/one\"}}\n");
            assert_eq!(line_count, 1);
            assert_eq!(byte_count, expected_bytes.len() as u64);
            assert_eq!(std::str::from_utf8(&bytes).unwrap(), expected_bytes);
            let references = std::str::from_utf8(&bytes)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .collect::<Vec<_>>();
            assert_eq!(
                references,
                vec![json!({"reference": format!("{resource_type}/one")})]
            );
        }
    }

    #[tokio::test]
    async fn publication_takeover_is_quiet_then_original_lease_retry_reindexes() {
        use tokio::io::AsyncReadExt;

        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let tenant = tenant();
        let sub_id = SubmissionId::generate("publication-takeover");
        backend
            .create_submission(&tenant, &sub_id, None)
            .await
            .unwrap();
        let manifest = backend
            .add_manifest(
                &tenant,
                &sub_id,
                Some("http://provider/publication-takeover.json"),
                None,
            )
            .await
            .unwrap();
        let lease = backend
            .claim_next_manifest(
                &WorkerId::new("publication-takeover"),
                StdDuration::from_secs(60),
            )
            .await
            .unwrap()
            .unwrap();

        let hook = Arc::new(MockReindexHook {
            calls: std::sync::Mutex::new(Vec::new()),
            contexts: std::sync::Mutex::new(Vec::new()),
            resources: std::sync::Mutex::new(Vec::new()),
        });
        let output = Arc::new(LocalFsOutputStore::new(
            tmp.path().join("objects"),
            "http://localhost",
        ));
        let guarded_worker = DefaultSubmitWorker::new(
            backend.clone(),
            patient_fetcher("{\"resourceType\":\"Patient\",\"id\":\"guarded\"}\n"),
            Arc::clone(&output),
            WorkerId::new("publication-takeover"),
        )
        .with_deferred_indexing(true, Some(hook.clone()))
        // Whole-type callbacks, as before #945 L3: this test is about when
        // the hook fires, not how its rebuild is scoped.
        .with_deferred_reindex_scoping(DeferredReindexScoping {
            ids_max: 0,
            ..Default::default()
        });

        backend
            .get_connection()
            .unwrap()
            .execute(
                "CREATE TRIGGER lose_lease_after_output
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
        guarded_worker.run_job(lease.clone()).await.unwrap();
        assert_eq!(
            backend.list_manifests(&tenant, &sub_id).await.unwrap()[0].status,
            ManifestStatus::Processing
        );
        assert!(
            backend
                .list_submit_files(&tenant, &sub_id)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            hook.calls.lock().unwrap().is_empty(),
            "lease lost publication must not fire reindex"
        );

        backend
            .get_connection()
            .unwrap()
            .execute("DROP TRIGGER lose_lease_after_output", [])
            .unwrap();
        let retry_worker = DefaultSubmitWorker::new(
            backend.clone(),
            patient_fetcher("{\"resourceType\":\"Patient\",\"id\":\"guarded\"}\n"),
            Arc::clone(&output),
            WorkerId::new("publication-takeover"),
        )
        .with_deferred_indexing(true, Some(hook.clone()))
        // Whole-type callbacks, as before #945 L3: this test is about when
        // the hook fires, not how its rebuild is scoped.
        .with_deferred_reindex_scoping(DeferredReindexScoping {
            ids_max: 0,
            ..Default::default()
        });
        retry_worker.run_job(lease.clone()).await.unwrap();

        let manifests = backend.list_manifests(&tenant, &sub_id).await.unwrap();
        assert_eq!(manifests[0].status, ManifestStatus::Completed);
        assert_eq!(
            hook.calls.lock().unwrap().clone(),
            vec![vec!["Patient".to_string()]]
        );
        let rows = backend.list_submit_files(&tenant, &sub_id).await.unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(
            (
                row.file_type.as_str(),
                row.resource_type.as_deref(),
                row.part_index,
                row.fencing_token
            ),
            ("output", Some("Patient"), 0, lease.fencing_token)
        );
        let expected_key = submit_artifact_key(
            &tenant,
            &sub_id,
            &manifest.manifest_id,
            "output",
            Some("Patient"),
            0,
            lease.fencing_token,
        );
        assert_eq!(row.file_path, expected_key.resource_type);
        let key = ExportPartKey {
            tenant_id: tenant.tenant_id().as_str().to_string(),
            job_id: submission_output_job_id(&sub_id),
            resource_type: row.file_path.clone(),
            file_type: "output".to_string(),
            part_index: row.part_index,
            fencing_token: row.fencing_token,
        };
        let mut reader = output.open_reader(&key).await.unwrap();
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(row.line_count, 1);
        assert_eq!(row.byte_count, bytes.len() as u64);
        assert_eq!(
            std::str::from_utf8(&bytes).unwrap(),
            "{\"reference\":\"Patient/guarded\"}\n"
        );
    }

    /// How a stubbed heartbeat behaves, for the [`LeaseKeeper`] tests.
    enum Renewal {
        /// Never answers — a heartbeat starved behind the ingest loop's writer,
        /// which is what let the lease expire in #969.
        Hangs,
        /// Answers, but always with a storage error.
        Fails,
        /// Renews normally.
        Lands,
        /// Answers that another worker holds the lease now.
        Lost,
    }

    struct StubRenewal {
        renewal: Renewal,
        /// What the submission behind the lease reads back as (#968).
        status: SubmissionStatus,
    }

    #[async_trait]
    impl LeaseRenewal for StubRenewal {
        async fn heartbeat(&self, lease: &ManifestLease) -> Result<DateTime<Utc>, LeaseError> {
            match self.renewal {
                Renewal::Hangs => std::future::pending().await,
                Renewal::Fails => Err(LeaseError::Storage(StorageError::Backend(
                    crate::error::BackendError::Internal {
                        backend_name: "stub".to_string(),
                        message: "writer busy".to_string(),
                        source: None,
                    },
                ))),
                Renewal::Lands => Ok(lease.renewed_expiry()),
                Renewal::Lost => Err(LeaseError::LeaseLost {
                    job_id: crate::core::bulk_export::ExportJobId::from_string(
                        lease.manifest_id.clone(),
                    ),
                }),
            }
        }

        async fn flush_bytes(&self, _lease: &ManifestLease, _consumed: u64, _total: u64) {}

        async fn submission_status(
            &self,
            _lease: &ManifestLease,
        ) -> StorageResult<Option<SubmissionStatus>> {
            Ok(Some(self.status))
        }
    }

    /// A two-second lease, short enough that a keeper's timings play out inside
    /// a test.
    fn keeper_lease() -> ManifestLease {
        ManifestLease {
            tenant: tenant(),
            submission_id: SubmissionId::generate("mock-system"),
            manifest_id: "m1".to_string(),
            worker_id: WorkerId::new("w"),
            lease_expiry: Utc::now() + chrono::Duration::seconds(2),
            lease_duration: StdDuration::from_secs(2),
            fencing_token: 1,
            attempt: 1,
        }
    }

    /// Spawns a keeper over a two-second lease and reports whether it declared
    /// that lease lost within `wait`.
    async fn keeper_loses_lease(renewal: Renewal, wait: StdDuration) -> bool {
        let keeper = LeaseKeeper::spawn(
            Arc::new(StubRenewal {
                renewal,
                status: SubmissionStatus::InProgress,
            }),
            keeper_lease(),
            ByteProgress::default(),
            CancelToken::new(),
        );
        tokio::time::timeout(wait, keeper.lost()).await.is_ok()
    }

    /// Spawns a keeper over a healthy lease whose submission reads back as
    /// `status`, and reports whether it tripped the ingest's cancel token
    /// within `wait`.
    async fn keeper_cancels(status: SubmissionStatus, wait: StdDuration) -> bool {
        let cancel = CancelToken::new();
        let _keeper = LeaseKeeper::spawn(
            Arc::new(StubRenewal {
                renewal: Renewal::Lands,
                status,
            }),
            keeper_lease(),
            ByteProgress::default(),
            cancel.clone(),
        );
        let deadline = tokio::time::Instant::now() + wait;
        while tokio::time::Instant::now() < deadline && !cancel.is_cancelled() {
            tokio::time::sleep(StdDuration::from_millis(50)).await;
        }
        cancel.is_cancelled()
    }

    struct StatusOnlyRenewal {
        status: Option<SubmissionStatus>,
        fails: bool,
    }

    #[async_trait]
    impl LeaseRenewal for StatusOnlyRenewal {
        async fn heartbeat(&self, lease: &ManifestLease) -> Result<DateTime<Utc>, LeaseError> {
            Ok(lease.renewed_expiry())
        }

        async fn flush_bytes(&self, _lease: &ManifestLease, _consumed: u64, _total: u64) {}

        async fn submission_status(
            &self,
            _lease: &ManifestLease,
        ) -> StorageResult<Option<SubmissionStatus>> {
            if self.fails {
                Err(StorageError::Backend(
                    crate::error::BackendError::Internal {
                        backend_name: "stub".to_string(),
                        message: "status unavailable".to_string(),
                        source: None,
                    },
                ))
            } else {
                Ok(self.status)
            }
        }
    }

    async fn watch_cancels(status: Option<SubmissionStatus>, fails: bool) -> bool {
        let cancel = CancelToken::new();
        watch_submission(
            &StatusOnlyRenewal { status, fails },
            &keeper_lease(),
            &cancel,
        )
        .await;
        cancel.is_cancelled()
    }

    #[tokio::test]
    async fn test_job_store_renewal_reads_submission_status() {
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let tenant = tenant();
        let submission_id = SubmissionId::generate("renewal-status");
        backend
            .create_submission(&tenant, &submission_id, None)
            .await
            .unwrap();
        let lease = ManifestLease {
            tenant,
            submission_id,
            ..keeper_lease()
        };
        let renewal = JobStoreRenewal(backend);

        assert_eq!(
            renewal.submission_status(&lease).await.unwrap(),
            Some(SubmissionStatus::InProgress)
        );
    }

    #[tokio::test]
    async fn test_watch_submission_preserves_status_outcomes() {
        assert!(watch_cancels(Some(SubmissionStatus::Aborted), false).await);
        assert!(!watch_cancels(Some(SubmissionStatus::InProgress), false).await);
        assert!(!watch_cancels(Some(SubmissionStatus::Complete), false).await);
        assert!(!watch_cancels(None, false).await);
        assert!(!watch_cancels(None, true).await);
    }

    /// A heartbeat that cannot land before the lease expires is fatal (#969).
    ///
    /// Retrying it indefinitely left the manifest claimable by a second worker
    /// while this one kept committing batches under a dead lease.
    #[tokio::test]
    async fn test_lease_keeper_gives_up_on_a_starved_heartbeat() {
        assert!(keeper_loses_lease(Renewal::Hangs, StdDuration::from_secs(15)).await);
    }

    #[tokio::test]
    async fn test_lease_keeper_gives_up_when_heartbeats_keep_failing() {
        assert!(keeper_loses_lease(Renewal::Fails, StdDuration::from_secs(15)).await);
    }

    #[tokio::test]
    async fn test_lease_loss_declared_before_subscription_is_retained() {
        let (lost, _) = tokio::sync::watch::channel(false);
        let control = LeaseControl {
            lost,
            cancel: CancelToken::new(),
            renewed_until: Arc::new(AtomicI64::new(Utc::now().timestamp_millis())),
        };

        control.declare_lost();

        tokio::time::timeout(StdDuration::from_secs(1), control.lost())
            .await
            .expect("a loss published before the receiver existed must remain visible");
    }

    /// The converse: a lease that is being renewed is never declared lost, so
    /// the new expiry check cannot abort a healthy run.
    /// A renewal the worker makes itself (before a WAL checkpoint, #1127)
    /// keeps the lease alive even while the keeper's own heartbeat is starved.
    #[tokio::test]
    async fn test_lease_keeper_honours_a_renewal_made_by_the_worker() {
        let keeper = LeaseKeeper::spawn(
            Arc::new(StubRenewal {
                renewal: Renewal::Hangs,
                status: SubmissionStatus::InProgress,
            }),
            keeper_lease(),
            ByteProgress::default(),
            CancelToken::new(),
        );
        let deadline = tokio::time::Instant::now() + StdDuration::from_secs(6);
        while tokio::time::Instant::now() < deadline {
            keeper.note_renewed(Utc::now() + chrono::Duration::seconds(2));
            let lost = tokio::time::timeout(StdDuration::from_millis(500), keeper.lost()).await;
            assert!(
                lost.is_err(),
                "a lease renewed by the worker was declared lost"
            );
        }
    }

    /// A lost lease is declared lost and logged at `warn` (#1127); it used to
    /// take a silent exit. The warn names the expiry the keeper believed it
    /// held and the clock at that moment, so a reclaim can be told apart from
    /// a lease that had genuinely run out (#1229).
    #[tokio::test]
    async fn test_lease_keeper_warns_when_the_lease_was_reclaimed() {
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let _guard = tracing::subscriber::set_default(CaptureEvents {
            events: Arc::clone(&events),
            verbosity: tracing::Level::WARN,
        });
        assert!(keeper_loses_lease(Renewal::Lost, StdDuration::from_secs(15)).await);
        let events = events.lock().unwrap();
        let lost = events
            .iter()
            .find(|e: &&String| e.contains("lease lost"))
            .unwrap_or_else(|| panic!("no warn for a reclaimed lease: {events:?}"));
        assert!(lost.contains("held_until="), "{lost}");
        assert!(lost.contains("now="), "{lost}");
    }

    /// Every renewal that lands is logged at `debug` with the expiry the
    /// store granted, which is how #1229's "renewed, then rolled back by the
    /// batch" pattern was read off a worker log.
    #[tokio::test]
    async fn test_lease_keeper_logs_each_renewal_with_the_expiry_it_was_granted() {
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let _guard = tracing::subscriber::set_default(CaptureEvents {
            events: Arc::clone(&events),
            verbosity: tracing::Level::DEBUG,
        });
        assert!(!keeper_loses_lease(Renewal::Lands, StdDuration::from_secs(5)).await);
        let events = events.lock().unwrap();
        let renewals: Vec<&String> = events
            .iter()
            .filter(|e| e.contains("bulk-submit lease renewed"))
            .collect();
        // A two-second lease renewed at a third of what is left lands several
        // times in five seconds.
        assert!(renewals.len() >= 2, "renewals logged: {events:?}");
        assert!(
            renewals
                .iter()
                .all(|e| e.contains("held_until=") && e.contains("fencing_token=1")),
            "{renewals:?}"
        );
    }

    /// Records the text of every event at `verbosity` or louder on the
    /// current thread.
    struct CaptureEvents {
        events: Arc<std::sync::Mutex<Vec<String>>>,
        verbosity: tracing::Level,
    }

    impl tracing::Subscriber for CaptureEvents {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            struct Text(String);
            impl tracing::field::Visit for Text {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    self.0.push_str(&format!("{}={:?} ", field.name(), value));
                }
            }
            if *event.metadata().level() <= self.verbosity {
                let mut text = Text(String::new());
                event.record(&mut text);
                self.events.lock().unwrap().push(text.0);
            }
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    #[tokio::test]
    async fn test_lease_keeper_holds_a_renewable_lease() {
        assert!(!keeper_loses_lease(Renewal::Lands, StdDuration::from_secs(5)).await);
    }

    /// An aborted submission trips the ingest's cancel token (#968).
    ///
    /// This is the whole mechanism behind Abort reaching a manifest that is
    /// already in flight: nothing else in a running job re-reads the
    /// submission, so without this the ingest runs to the end of the file and
    /// the UI reports "Stopped" over a job still writing rows.
    #[tokio::test]
    async fn test_lease_keeper_cancels_an_aborted_submission() {
        assert!(keeper_cancels(SubmissionStatus::Aborted, StdDuration::from_secs(15)).await);
    }

    /// The converse, and the reason `complete` is not treated as terminal here:
    /// it means the submitter will send no further manifests, not that the
    /// registered ones should be dropped mid-ingest.
    #[tokio::test]
    async fn test_lease_keeper_leaves_an_ingestable_submission_running() {
        assert!(!keeper_cancels(SubmissionStatus::InProgress, StdDuration::from_secs(5)).await);
        assert!(!keeper_cancels(SubmissionStatus::Complete, StdDuration::from_secs(5)).await);
    }

    /// A file's error artifact and its manifest's error message carry a fixed
    /// sentence for a storage fault, and the reader's own text for a broken
    /// input stream.
    #[test]
    fn test_ingest_failure_cause_withholds_storage_detail_and_keeps_input_errors() {
        let internal = StorageError::Backend(crate::error::BackendError::Internal {
            backend_name: "postgres".to_string(),
            message: "Failed to insert resource: duplicate key value violates unique constraint resources_pkey"
                .to_string(),
            source: Some(Box::new(std::io::Error::other(
                "db error at 10.0.3.7:5432",
            ))),
        });
        let chain = error_chain(&internal);
        assert!(chain.contains("resources_pkey"), "{chain}");
        assert!(chain.contains("10.0.3.7"), "{chain}");
        assert_eq!(
            ingest_failure_cause(&internal, &chain),
            crate::error::INTERNAL_STORAGE_TEXT
        );

        let transient = StorageError::Transaction(crate::error::TransactionError::Transient {
            attempts: 3,
            reason: "WriteConflict at 10.0.3.7:27017".to_string(),
        });
        let cause = ingest_failure_cause(&transient, &error_chain(&transient));
        assert!(!cause.contains("WriteConflict"), "{cause}");
        assert!(!cause.contains("10.0.3.7"), "{cause}");

        let unavailable = StorageError::Backend(crate::error::BackendError::Unavailable {
            backend_name: "mongodb".to_string(),
            message: "the database is temporarily unavailable; retry the request".to_string(),
        });
        assert_eq!(
            ingest_failure_cause(&unavailable, &error_chain(&unavailable)),
            "the database is temporarily unavailable; retry the request"
        );

        let input = StorageError::BulkSubmit(BulkSubmitError::InputStream {
            message: "error decoding response body".to_string(),
            source: Some(Box::new(std::io::Error::other("connection reset by peer"))),
        });
        assert_eq!(
            ingest_failure_cause(&input, &error_chain(&input)),
            "error decoding response body: connection reset by peer"
        );
    }

    /// Thin wrapper over `SqliteBackend` that opens a bulk-ingest index window
    /// (`begin_bulk_ingest` -> `Ok(true)`), records begin/end calls, and can
    /// inject a storage error during `process_ndjson_stream`.
    struct IngestWindowTrackingStore {
        inner: Arc<SqliteBackend>,
        begins: AtomicU64,
        ends: AtomicU64,
        fail_stream_with_storage_error: bool,
    }

    impl IngestWindowTrackingStore {
        fn new(inner: Arc<SqliteBackend>, fail_stream_with_storage_error: bool) -> Self {
            Self {
                inner,
                begins: AtomicU64::new(0),
                ends: AtomicU64::new(0),
                fail_stream_with_storage_error,
            }
        }
    }

    #[async_trait]
    impl crate::core::ResourceStorage for IngestWindowTrackingStore {
        fn backend_name(&self) -> &'static str {
            self.inner.backend_name()
        }
        async fn create(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
            resource: Value,
            fhir_version: helios_fhir::FhirVersion,
        ) -> StorageResult<crate::types::StoredResource> {
            self.inner
                .create(tenant, resource_type, resource, fhir_version)
                .await
        }
        async fn create_or_update(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
            id: &str,
            resource: Value,
            fhir_version: helios_fhir::FhirVersion,
        ) -> StorageResult<(crate::types::StoredResource, bool)> {
            self.inner
                .create_or_update(tenant, resource_type, id, resource, fhir_version)
                .await
        }
        async fn read(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
            id: &str,
        ) -> StorageResult<Option<crate::types::StoredResource>> {
            self.inner.read(tenant, resource_type, id).await
        }
        async fn update(
            &self,
            tenant: &TenantContext,
            current: &crate::types::StoredResource,
            resource: Value,
        ) -> StorageResult<crate::types::StoredResource> {
            self.inner.update(tenant, current, resource).await
        }
        async fn delete(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
            id: &str,
        ) -> StorageResult<()> {
            self.inner.delete(tenant, resource_type, id).await
        }
        async fn count(
            &self,
            tenant: &TenantContext,
            resource_type: Option<&str>,
        ) -> StorageResult<u64> {
            self.inner.count(tenant, resource_type).await
        }
    }

    #[async_trait]
    impl BulkSubmitProvider for IngestWindowTrackingStore {
        async fn create_submission(
            &self,
            tenant: &TenantContext,
            id: &SubmissionId,
            metadata: Option<Value>,
        ) -> StorageResult<crate::core::bulk_submit::SubmissionSummary> {
            self.inner.create_submission(tenant, id, metadata).await
        }
        async fn get_submission(
            &self,
            tenant: &TenantContext,
            id: &SubmissionId,
        ) -> StorageResult<Option<crate::core::bulk_submit::SubmissionSummary>> {
            self.inner.get_submission(tenant, id).await
        }
        async fn get_submission_status(
            &self,
            tenant: &TenantContext,
            id: &SubmissionId,
        ) -> StorageResult<Option<SubmissionStatus>> {
            self.inner.get_submission_status(tenant, id).await
        }
        async fn list_submissions(
            &self,
            tenant: &TenantContext,
            submitter: Option<&str>,
            status: Option<SubmissionStatus>,
            limit: u32,
            offset: u32,
        ) -> StorageResult<Vec<crate::core::bulk_submit::SubmissionSummary>> {
            self.inner
                .list_submissions(tenant, submitter, status, limit, offset)
                .await
        }
        async fn complete_submission(
            &self,
            tenant: &TenantContext,
            id: &SubmissionId,
        ) -> StorageResult<()> {
            self.inner.complete_submission(tenant, id).await
        }
        async fn abort_submission(
            &self,
            tenant: &TenantContext,
            id: &SubmissionId,
            reason: &str,
        ) -> StorageResult<u64> {
            self.inner.abort_submission(tenant, id, reason).await
        }
        async fn add_manifest(
            &self,
            tenant: &TenantContext,
            submission_id: &SubmissionId,
            manifest_url: Option<&str>,
            replaces_manifest_url: Option<&str>,
        ) -> StorageResult<SubmissionManifest> {
            self.inner
                .add_manifest(tenant, submission_id, manifest_url, replaces_manifest_url)
                .await
        }
        async fn get_manifest(
            &self,
            tenant: &TenantContext,
            submission_id: &SubmissionId,
            manifest_id: &str,
        ) -> StorageResult<Option<SubmissionManifest>> {
            self.inner
                .get_manifest(tenant, submission_id, manifest_id)
                .await
        }
        async fn list_manifests(
            &self,
            tenant: &TenantContext,
            submission_id: &SubmissionId,
        ) -> StorageResult<Vec<SubmissionManifest>> {
            self.inner.list_manifests(tenant, submission_id).await
        }
        async fn process_entries(
            &self,
            tenant: &TenantContext,
            submission_id: &SubmissionId,
            manifest_id: &str,
            entries: Vec<NdjsonEntry>,
            options: &BulkProcessingOptions,
        ) -> StorageResult<Vec<BulkEntryResult>> {
            self.inner
                .process_entries(tenant, submission_id, manifest_id, entries, options)
                .await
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
            self.inner
                .get_entry_results_page(
                    tenant,
                    submission_id,
                    manifest_id,
                    outcome_filter,
                    limit,
                    continuation,
                )
                .await
        }
        async fn get_entry_counts(
            &self,
            tenant: &TenantContext,
            submission_id: &SubmissionId,
            manifest_id: &str,
        ) -> StorageResult<crate::core::bulk_submit::EntryCountSummary> {
            self.inner
                .get_entry_counts(tenant, submission_id, manifest_id)
                .await
        }
        async fn mark_entries_unindexed(
            &self,
            tenant: &TenantContext,
            submission_id: &SubmissionId,
            manifest_id: &str,
            entries: &[crate::core::bulk_submit::UnindexedEntry],
        ) -> StorageResult<u64> {
            self.inner
                .mark_entries_unindexed(tenant, submission_id, manifest_id, entries)
                .await
        }
    }

    #[async_trait]
    impl StreamingBulkSubmitProvider for IngestWindowTrackingStore {
        async fn process_ndjson_stream(
            &self,
            tenant: &TenantContext,
            submission_id: &SubmissionId,
            manifest_id: &str,
            resource_type: &str,
            reader: Box<dyn tokio::io::AsyncBufRead + Send + Unpin>,
            options: &BulkProcessingOptions,
        ) -> StorageResult<crate::core::bulk_submit::StreamProcessingResult> {
            if self.fail_stream_with_storage_error {
                return Err(StorageError::Backend(
                    crate::error::BackendError::Internal {
                        backend_name: "sqlite".to_string(),
                        message: "injected stream ingest failure".to_string(),
                        source: None,
                    },
                ));
            }
            self.inner
                .process_ndjson_stream(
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
    impl BulkSubmitRollbackProvider for IngestWindowTrackingStore {
        async fn record_change(
            &self,
            tenant: &TenantContext,
            submission_id: &SubmissionId,
            change: &crate::core::bulk_submit::SubmissionChange,
        ) -> StorageResult<()> {
            self.inner
                .record_change(tenant, submission_id, change)
                .await
        }
        async fn list_changes(
            &self,
            tenant: &TenantContext,
            submission_id: &SubmissionId,
            limit: u32,
            offset: u32,
        ) -> StorageResult<Vec<crate::core::bulk_submit::SubmissionChange>> {
            self.inner
                .list_changes(tenant, submission_id, limit, offset)
                .await
        }
        async fn rollback_change(
            &self,
            tenant: &TenantContext,
            submission_id: &SubmissionId,
            change: &crate::core::bulk_submit::SubmissionChange,
        ) -> StorageResult<bool> {
            self.inner
                .rollback_change(tenant, submission_id, change)
                .await
        }
    }

    #[async_trait]
    impl SubmitClaimStrategy for IngestWindowTrackingStore {
        async fn claim_next_manifest(
            &self,
            worker_id: &WorkerId,
            lease_duration: StdDuration,
        ) -> StorageResult<Option<ManifestLease>> {
            self.inner
                .claim_next_manifest(worker_id, lease_duration)
                .await
        }
        async fn heartbeat(&self, lease: &ManifestLease) -> Result<DateTime<Utc>, LeaseError> {
            self.inner.heartbeat(lease).await
        }
        async fn release(&self, lease: ManifestLease) -> StorageResult<bool> {
            self.inner.release(lease).await
        }
    }

    #[async_trait]
    impl SubmitWorkerStorage for IngestWindowTrackingStore {
        async fn get_manifest_for_worker(
            &self,
            lease: &ManifestLease,
        ) -> Result<ManifestWorkerView, LeaseError> {
            self.inner.get_manifest_for_worker(lease).await
        }
        async fn mark_manifest_processing(&self, lease: &ManifestLease) -> Result<(), LeaseError> {
            self.inner.mark_manifest_processing(lease).await
        }
        async fn add_manifest_progress(
            &self,
            lease: &ManifestLease,
            processed_delta: u64,
            failed_delta: u64,
            lines_delta: u64,
        ) -> Result<(), LeaseError> {
            self.inner
                .add_manifest_progress(lease, processed_delta, failed_delta, lines_delta)
                .await
        }
        async fn update_manifest_bytes(
            &self,
            lease: &ManifestLease,
            bytes_processed: u64,
            bytes_total: u64,
        ) -> Result<(), LeaseError> {
            self.inner
                .update_manifest_bytes(lease, bytes_processed, bytes_total)
                .await
        }
        async fn update_manifest_phase(
            &self,
            lease: &ManifestLease,
            phase: ManifestPhase,
            files_done: u64,
            files_total: u64,
        ) -> Result<(), LeaseError> {
            self.inner
                .update_manifest_phase(lease, phase, files_done, files_total)
                .await
        }
        async fn record_output_file_done(
            &self,
            lease: &ManifestLease,
            file_url: &str,
        ) -> Result<(), LeaseError> {
            self.inner.record_output_file_done(lease, file_url).await
        }
        async fn record_submit_file(
            &self,
            lease: &ManifestLease,
            file: &SubmitFileRecord,
        ) -> Result<(), LeaseError> {
            self.inner.record_submit_file(lease, file).await
        }
        async fn publish_manifest_artifacts(
            &self,
            lease: &ManifestLease,
            files: &[SubmitFileRecord],
            terminal: ManifestPublicationStatus,
            index_pending: Option<&[String]>,
        ) -> Result<ManifestPublicationResult, LeaseError> {
            self.inner
                .publish_index_pending(lease, files, terminal, index_pending)
                .await
        }
        async fn finish_manifest(&self, lease: &ManifestLease) -> Result<(), LeaseError> {
            self.inner.finish_manifest(lease).await
        }
        async fn fail_manifest(
            &self,
            lease: &ManifestLease,
            error_message: &str,
        ) -> Result<(), LeaseError> {
            self.inner.fail_manifest(lease, error_message).await
        }
        async fn begin_bulk_ingest(
            &self,
            _estimated_resources: Option<u64>,
        ) -> StorageResult<bool> {
            self.begins.fetch_add(1, Ordering::AcqRel);
            Ok(true)
        }
        async fn end_bulk_ingest(&self) -> StorageResult<()> {
            self.ends.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
        async fn set_manifest_fetch_params(
            &self,
            tenant: &TenantContext,
            id: &SubmissionId,
            manifest_id: &str,
            params: ManifestFetchParams<'_>,
        ) -> StorageResult<()> {
            self.inner
                .set_manifest_fetch_params(tenant, id, manifest_id, params)
                .await
        }
        async fn replace_manifest_by_url(
            &self,
            tenant: &TenantContext,
            id: &SubmissionId,
            manifest_url: &str,
        ) -> StorageResult<Vec<String>> {
            self.inner
                .replace_manifest_by_url(tenant, id, manifest_url)
                .await
        }
        async fn set_submission_kickoff_meta(
            &self,
            tenant: &TenantContext,
            id: &SubmissionId,
            owner_subject: Option<&str>,
            request_url: &str,
            requires_access_token: bool,
        ) -> StorageResult<()> {
            self.inner
                .set_submission_kickoff_meta(
                    tenant,
                    id,
                    owner_subject,
                    request_url,
                    requires_access_token,
                )
                .await
        }
        async fn ensure_poll_token(
            &self,
            tenant: &TenantContext,
            id: &SubmissionId,
        ) -> StorageResult<String> {
            self.inner.ensure_poll_token(tenant, id).await
        }
        async fn resolve_poll_token(&self, token: &str) -> StorageResult<Option<PollTokenTarget>> {
            self.inner.resolve_poll_token(token).await
        }
        async fn clear_poll_token(
            &self,
            tenant: &TenantContext,
            id: &SubmissionId,
        ) -> StorageResult<()> {
            self.inner.clear_poll_token(tenant, id).await
        }
        async fn list_submit_files(
            &self,
            tenant: &TenantContext,
            id: &SubmissionId,
        ) -> StorageResult<Vec<SubmitFileRow>> {
            self.inner.list_submit_files(tenant, id).await
        }
        async fn delete_submission_artifacts(
            &self,
            tenant: &TenantContext,
            id: &SubmissionId,
        ) -> StorageResult<()> {
            self.inner.delete_submission_artifacts(tenant, id).await
        }
        async fn count_active_submissions(&self, tenant: &TenantContext) -> StorageResult<u64> {
            self.inner.count_active_submissions(tenant).await
        }
        async fn count_active_submissions_all_tenants(&self) -> StorageResult<u64> {
            self.inner.count_active_submissions_all_tenants().await
        }
        async fn list_expired_submissions(
            &self,
            now: DateTime<Utc>,
            ttl: StdDuration,
            limit: u32,
        ) -> StorageResult<Vec<ExpiredSubmission>> {
            self.inner.list_expired_submissions(now, ttl, limit).await
        }
        async fn purge_submission(
            &self,
            tenant: &TenantContext,
            id: &SubmissionId,
            cutoff: DateTime<Utc>,
        ) -> StorageResult<bool> {
            self.inner.purge_submission(tenant, id, cutoff).await
        }
        async fn ensure_transaction_time(
            &self,
            tenant: &TenantContext,
            id: &SubmissionId,
        ) -> StorageResult<DateTime<Utc>> {
            self.inner.ensure_transaction_time(tenant, id).await
        }
    }

    /// Fetcher that returns a valid 1-file manifest (so `begin_bulk_ingest`
    /// opens the window) and then panics when the worker opens that file.
    struct PanickingFileOpenFetcher {
        manifest: RemoteManifest,
    }

    #[async_trait]
    impl SubmitInputFetcher for PanickingFileOpenFetcher {
        async fn fetch_manifest(
            &self,
            _tenant: &crate::tenant::TenantId,
            _owner: Option<&str>,
            _url: &str,
            _h: &[(String, String)],
            _o: &[String],
            _k: Option<&Value>,
        ) -> StorageResult<RemoteManifest> {
            Ok(self.manifest.clone())
        }

        async fn open_file_stream(
            &self,
            _tenant: &crate::tenant::TenantId,
            _owner: Option<&str>,
            _url: &str,
            _h: &[(String, String)],
            _r: bool,
            _o: &[String],
            _k: Option<&Value>,
        ) -> StorageResult<(Box<dyn tokio::io::AsyncBufRead + Send + Unpin>, Option<u64>)> {
            panic!("simulated panic inside file ingest after begin_bulk_ingest")
        }
    }

    /// A manifest with one Patient output file: with an output file to
    /// ingest, a worker that defers indexing calls `begin_bulk_ingest`.
    fn one_patient_file_manifest() -> RemoteManifest {
        RemoteManifest {
            requires_access_token: false,
            output: vec![crate::core::bulk_submit_input::RemoteFile {
                resource_type: Some("Patient".to_string()),
                url: "https://provider.example/Patient.ndjson".to_string(),
                count: Some(10),
            }],
            deleted: Vec::new(),
        }
    }

    #[tokio::test]
    async fn test_bulk_ingest_window_closes_on_ingest_error() {
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let store = Arc::new(IngestWindowTrackingStore::new(backend.clone(), true));
        let tmp = tempfile::tempdir().unwrap();
        let output = Arc::new(LocalFsOutputStore::new(
            tmp.path().to_path_buf(),
            "http://x",
        ));
        let tenant = tenant();
        let sub_id = seed(&backend, &tenant).await;

        let manifest = one_patient_file_manifest();
        let mut files = std::collections::HashMap::new();
        files.insert(
            manifest.output[0].url.clone(),
            b"{\"resourceType\":\"Patient\",\"id\":\"p1\"}\n".to_vec(),
        );
        let fetcher = Arc::new(MockFetcher { files, manifest });

        let worker =
            DefaultSubmitWorker::new(store.clone(), fetcher, output, WorkerId::new("w-err"))
                .with_deferred_indexing(true, None);

        let lease = store
            .claim_next_manifest(&WorkerId::new("w-err"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .unwrap();
        // The file ingest hits an internal storage error; the manifest fails
        // and the worker MUST close the opened ingest window before returning.
        worker.run_job(lease).await.unwrap();
        assert_eq!(store.begins.load(Ordering::Acquire), 1);
        assert_eq!(
            store.ends.load(Ordering::Acquire),
            1,
            "end_bulk_ingest must be called when ingest fails with a storage error"
        );
        let manifests = backend.list_manifests(&tenant, &sub_id).await.unwrap();
        assert_eq!(
            manifests[0].status,
            crate::core::bulk_submit::ManifestStatus::Failed
        );
    }

    #[tokio::test]
    async fn test_bulk_ingest_window_closes_on_ingest_panic() {
        let backend = Arc::new(SqliteBackend::in_memory().unwrap());
        backend.init_schema().unwrap();
        let store = Arc::new(IngestWindowTrackingStore::new(backend.clone(), false));
        let tmp = tempfile::tempdir().unwrap();
        let output = Arc::new(LocalFsOutputStore::new(
            tmp.path().to_path_buf(),
            "http://x",
        ));
        let tenant = tenant();
        let sub_id = seed(&backend, &tenant).await;

        let fetcher = Arc::new(PanickingFileOpenFetcher {
            manifest: one_patient_file_manifest(),
        });

        let worker =
            DefaultSubmitWorker::new(store.clone(), fetcher, output, WorkerId::new("w-panic"))
                .with_deferred_indexing(true, None);

        let lease = store
            .claim_next_manifest(&WorkerId::new("w-panic"), StdDuration::from_secs(60))
            .await
            .unwrap()
            .unwrap();
        worker.run_job(lease).await.unwrap();
        assert_eq!(store.begins.load(Ordering::Acquire), 1);
        assert_eq!(
            store.ends.load(Ordering::Acquire),
            1,
            "end_bulk_ingest must be called by the panic guard when ingest panics"
        );
        let manifests = backend.list_manifests(&tenant, &sub_id).await.unwrap();
        assert_eq!(
            manifests[0].status,
            crate::core::bulk_submit::ManifestStatus::Failed
        );
    }
}

#[cfg(test)]
mod pending_order_tests {
    use super::*;
    use crate::tenant::{TenantId, TenantPermissions};

    #[test]
    fn checkpointed_manifests_are_fired_first_in_their_order() {
        let pending = ["m-0", "m-1", "m-2", "m-3"]
            .into_iter()
            .map(|id| PendingReindex {
                tenant: TenantContext::new(TenantId::new("t"), TenantPermissions::full_access()),
                submission: SubmissionId::new("submitter", "submission"),
                manifest_id: id.to_string(),
                resource_types: vec!["Patient".to_string()],
                added_at: None,
            })
            .collect();
        let ordered: Vec<_> = checkpointed_first(pending, |m| {
            ["m-1", "m-3"].contains(&m.manifest_id.as_str())
        })
        .into_iter()
        .map(|m| m.manifest_id)
        .collect();
        assert_eq!(ordered, ["m-1", "m-3", "m-0", "m-2"]);
    }
}
