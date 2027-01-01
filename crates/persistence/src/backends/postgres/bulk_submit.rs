//! Bulk submit implementation for PostgreSQL backend.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use helios_fhir::FhirVersion;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::LazyLock;
use std::sync::atomic::Ordering;
use std::time::Duration as StdDuration;
use tokio::io::AsyncBufRead;
use uuid::Uuid;

use crate::core::ResourceStorage;
use crate::core::bulk_export::ExportJobId;
use crate::core::bulk_export_worker::{LeaseError, WorkerId};
use crate::core::bulk_submit::{
    BulkEntryOutcome, BulkEntryResult, BulkProcessingOptions, BulkSubmitProvider,
    BulkSubmitReceiptMode, BulkSubmitRollbackProvider, ChangeType, EntryCountSummary,
    EntryResultContinuation, EntryResultCursor, EntryResultPage, ImportMode, ManifestPhase,
    ManifestStatus, NdjsonEntry, PagedEntryResult, StreamProcessingResult,
    StreamingBulkSubmitProvider, SubmissionChange, SubmissionId, SubmissionManifest,
    SubmissionStatus, SubmissionSummary, UnindexedEntry, invalid_entry_result_page,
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
use crate::error::{BackendError, BulkSubmitError, StorageError, StorageResult};
use crate::search::reindex_checkpoint::{CheckpointProgress, ReindexCheckpoint};
use crate::tenant::{TenantContext, TenantId, TenantPermissions};

use super::PostgresBackend;
use super::cached::{execute_cached, query_cached, query_one_cached, query_opt_cached};

const MAX_GROUPED_FRESH_CREATES: usize = 100;
const MAX_GROUPED_FRESH_CREATE_CONTENT_BYTES: usize = 8 * 1024 * 1024;

const FRESH_CREATE_CANDIDATES_SQL: &str = "\
SELECT resource.resource_type, resource.id
FROM resources AS resource
JOIN unnest($2::text[], $3::text[]) AS candidate(resource_type, id)
  ON resource.resource_type = candidate.resource_type AND resource.id = candidate.id
WHERE resource.tenant_id = $1";

struct ProcessedEntryBatch {
    results: Vec<BulkEntryResult>,
    aborted_on_max_errors: bool,
    /// The resources as committed, for observers that index them (#1127);
    /// collected only when one asked, so counting-only runs hold nothing.
    committed_resources: Vec<crate::types::StoredResource>,
}

struct MixedEntryBatch {
    results: Vec<BulkEntryResult>,
    changes: Vec<SubmissionChange>,
    /// The resources as committed, in input order of the entries that wrote
    /// one; collected only when an observer asked for them (#939).
    resources: Vec<crate::types::StoredResource>,
}

/// The savepoint a sequenced batch opens around its grouped fresh-create
/// attempt, so a replay keeps the batch's advisory locks (see
/// [`BulkSubmitProvider::process_entries_ticketed`]).
const GROUPED_ATTEMPT_SAVEPOINT: &str = "grouped_attempt";

enum MixedAttemptError {
    ReplayWholeBatch(StorageError),
    Fatal(StorageError),
}

/// Maximum child rows removed per auto-committed transaction during
/// [`PostgresBackend::purge_submission`]. Bounds per-transaction lock duration
/// and WAL burst when expiring submissions with millions of rows in
/// `bulk_submission_changes` or `bulk_entry_results`.
const PURGE_SUBMISSION_CHUNK_SIZE: i64 = 10_000;

/// Per-attempt lock timeout and retry limit when lazily creating the opt-in
/// `bulk_submissions_untracked_changes` marker table.
const UNTRACKED_CHANGES_DDL_LOCK_TIMEOUT_MS: u32 = 2_000;
const UNTRACKED_CHANGES_DDL_ATTEMPTS: u32 = 5;

/// One ingested entry: its receipt, the rollback record its write warrants,
/// and the resource as committed (absent when nothing was written).
type IngestedEntry = (
    BulkEntryResult,
    Option<SubmissionChange>,
    Option<crate::types::StoredResource>,
);

const BOOKKEEPING_FLUSH_SIZE: usize = 1000;

/// Entries one `mark_entries_unindexed` statement carries (#939).
const UNINDEXED_MARK_SLICE: usize = 10_000;

fn internal_error(message: String) -> StorageError {
    StorageError::Backend(BackendError::Internal {
        backend_name: "postgres".to_string(),
        message,
        source: None,
    })
}

fn untracked_changes_error(submission_id: &SubmissionId) -> StorageError {
    StorageError::BulkSubmit(BulkSubmitError::InvalidState {
        submission_id: submission_id.submission_id.clone(),
        expected: "change recording enabled (HFS_BULK_SUBMIT_RECORD_CHANGES=true)".to_string(),
        actual: "change recording disabled (HFS_BULK_SUBMIT_RECORD_CHANGES=false)".to_string(),
    })
}

#[derive(Default)]
struct JsonByteCounter {
    bytes: usize,
}

impl std::io::Write for JsonByteCounter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.bytes = self
            .bytes
            .checked_add(buffer.len())
            .ok_or_else(|| std::io::Error::other("compact JSON byte count overflowed usize"))?;
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn compact_json_bytes(resource: &Value) -> StorageResult<usize> {
    let mut counter = JsonByteCounter::default();
    serde_json::to_writer(&mut counter, resource).map_err(|error| {
        internal_error(format!("Failed to count compact resource JSON: {error}"))
    })?;
    Ok(counter.bytes)
}

/// Partitions one fresh run into ordered resource-write groups. The ranges
/// retain no serialized payload and each non-oversized group fits both the SQL
/// row limit and the compact input-JSON content budget. An oversized resource
/// is deliberately returned as a singleton.
fn grouped_fresh_create_ranges(
    entries: &[NdjsonEntry],
) -> StorageResult<Vec<std::ops::Range<usize>>> {
    let mut ranges = Vec::new();
    let mut group_start = 0;
    let mut group_count = 0;
    let mut group_bytes = 0usize;

    for (index, entry) in entries.iter().enumerate() {
        let entry_bytes = compact_json_bytes(&entry.resource)?;
        let combined_bytes = group_bytes.checked_add(entry_bytes).ok_or_else(|| {
            internal_error("Grouped fresh-create content byte count overflowed usize".to_string())
        })?;

        if group_count > 0
            && (group_count == MAX_GROUPED_FRESH_CREATES
                || combined_bytes > MAX_GROUPED_FRESH_CREATE_CONTENT_BYTES)
        {
            ranges.push(group_start..index);
            group_start = index;
            group_count = 0;
            group_bytes = 0;
        }

        group_count += 1;
        group_bytes = group_bytes.checked_add(entry_bytes).ok_or_else(|| {
            internal_error("Grouped fresh-create content byte count overflowed usize".to_string())
        })?;

        if entry_bytes > MAX_GROUPED_FRESH_CREATE_CONTENT_BYTES {
            debug_assert_eq!(group_count, 1);
            ranges.push(group_start..index + 1);
            group_start = index + 1;
            group_count = 0;
            group_bytes = 0;
        }
    }

    if group_count > 0 {
        ranges.push(group_start..entries.len());
    }

    Ok(ranges)
}

fn is_grouped_fresh_create_eligible(
    entries: &[NdjsonEntry],
    options: &BulkProcessingOptions,
    search_offloaded: bool,
) -> bool {
    if entries.is_empty()
        // A primary that indexes inline (search neither offloaded to a
        // secondary nor deferred to a rebuild) keeps the individual path,
        // whose per-entry writes are what its index rows were measured
        // against. When Postgres indexes nothing, grouped and individual
        // creates write the same rows, so the batch belongs on the grouped
        // path (#939) — also when an observer indexes it (#1127): the grouped
        // run hands over the resources exactly as committed, so the
        // composite's ingest sink no longer forces one savepoint per resource.
        || (!options.defer_indexing && !search_offloaded)
        || options.import_mode != ImportMode::Replace
        || !options.continue_on_error
        || options.max_errors != 0
    {
        return false;
    }

    let mut keys = HashSet::with_capacity(entries.len());
    entries.iter().all(|entry| {
        let Some(cached_id) = entry.resource_id.as_deref() else {
            return false;
        };
        let Some(payload_id) = entry.resource.get("id").and_then(Value::as_str) else {
            return false;
        };
        let Some(payload_type) = entry.resource.get("resourceType").and_then(Value::as_str) else {
            return false;
        };

        cached_id == payload_id
            && entry.resource_type == payload_type
            && keys.insert((entry.resource_type.as_str(), cached_id))
    })
}

/// A shared-gate batch may only use identities known before BEGIN.
fn planned_batch_keys(entries: &[NdjsonEntry]) -> Option<Vec<(String, String)>> {
    entries
        .iter()
        .map(|entry| {
            let id = entry.resource_id.as_deref()?;
            let payload_id = entry.resource.get("id")?.as_str()?;
            let payload_type = entry.resource.get("resourceType")?.as_str()?;
            (entry.resource_type != "SearchParameter"
                && id == payload_id
                && entry.resource_type == payload_type)
                .then(|| (entry.resource_type.clone(), id.to_string()))
        })
        .collect()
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

/// Builds a `LeaseError::LeaseLost` for a submit manifest.
fn lease_lost(lease: &ManifestLease) -> LeaseError {
    LeaseError::LeaseLost {
        job_id: ExportJobId::from_string(format!("{}/{}", lease.submission_id, lease.manifest_id)),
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

/// Projection of a full `SubmissionManifest` row, shared by `get_manifest`
/// and `list_manifests` so both select every field. The columns are decoded
/// by name in [`decode_submission_manifest_row`], so their order here is
/// only cosmetic.
const SUBMISSION_MANIFEST_COLUMNS: &str = "\
manifest_id, manifest_url, replaces_manifest_url, status, added_at, total_entries, \
processed_entries, failed_entries, lease_expiry, bytes_processed, bytes_total, phase, \
files_done, files_total";

static GET_MANIFEST_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {SUBMISSION_MANIFEST_COLUMNS}
         FROM bulk_manifests
         WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3 AND manifest_id = $4"
    )
});

/// Decodes one `bulk_manifests` row selected with
/// [`SUBMISSION_MANIFEST_COLUMNS`], reading every field by column name.
///
/// An unreadable `status` is an error, but an unreadable `phase` is not: it is
/// a cosmetic hint, and a row written by a newer HFS must still be readable
/// here (#953).
fn decode_submission_manifest_row(row: &tokio_postgres::Row) -> StorageResult<SubmissionManifest> {
    let manifest_id: String = row.get("manifest_id");
    let manifest_url: Option<String> = row.get("manifest_url");
    let replaces_manifest_url: Option<String> = row.get("replaces_manifest_url");
    let status_str: String = row.get("status");
    let added_at: DateTime<Utc> = row.get("added_at");
    let total: i32 = row.get("total_entries");
    let processed: i32 = row.get("processed_entries");
    let failed: i32 = row.get("failed_entries");
    let lease_expiry: Option<DateTime<Utc>> = row.get("lease_expiry");
    let bytes_processed: i64 = row.get("bytes_processed");
    let bytes_total: i64 = row.get("bytes_total");
    let phase: Option<String> = row.get("phase");
    let files_done: i64 = row.get("files_done");
    let files_total: i64 = row.get("files_total");

    let status: ManifestStatus = status_str
        .parse()
        .map_err(|_| internal_error(format!("Invalid manifest status: {}", status_str)))?;

    Ok(SubmissionManifest {
        manifest_id,
        manifest_url,
        replaces_manifest_url,
        status,
        added_at,
        total_entries: total as u64,
        processed_entries: processed as u64,
        failed_entries: failed as u64,
        lease_expiry,
        bytes_processed: bytes_processed.max(0) as u64,
        bytes_total: bytes_total.max(0) as u64,
        phase: phase.and_then(|p| p.parse::<ManifestPhase>().ok()),
        files_done: files_done.max(0) as u64,
        files_total: files_total.max(0) as u64,
    })
}

#[async_trait]
impl BulkSubmitProvider for PostgresBackend {
    async fn create_submission(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
        metadata: Option<Value>,
    ) -> StorageResult<SubmissionSummary> {
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();

        // Check for duplicate
        let rows = client
            .query(
                "SELECT 1 FROM bulk_submissions
                 WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3",
                &[
                    &tenant_id,
                    &id.submitter.as_str(),
                    &id.submission_id.as_str(),
                ],
            )
            .await
            .map_err(|e| internal_error(format!("Failed to check duplicate: {}", e)))?;

        if !rows.is_empty() {
            return Err(StorageError::BulkSubmit(
                BulkSubmitError::DuplicateSubmission {
                    submitter: id.submitter.clone(),
                    submission_id: id.submission_id.clone(),
                },
            ));
        }

        let now = Utc::now();
        let metadata_json: Option<Value> = metadata.clone();

        client
            .execute(
                "INSERT INTO bulk_submissions
                 (tenant_id, submitter, submission_id, status, created_at, updated_at, metadata)
                 VALUES ($1, $2, $3, 'in-progress', $4, $5, $6)",
                &[
                    &tenant_id,
                    &id.submitter.as_str(),
                    &id.submission_id.as_str(),
                    &now,
                    &now,
                    &metadata_json,
                ],
            )
            .await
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
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();

        // The summary comes from the manifests' own counters, which every
        // committed batch maintains in its transaction. It used to aggregate
        // `bulk_entry_results`, one row per ingested resource, on every status
        // poll — a cost that grew with the import and competed with the ingest
        // for the same tables (#1127, #998).
        let rows = client
            .query(
                "SELECT s.status, s.created_at, s.updated_at, s.completed_at, s.metadata,
                        m.manifest_count, m.total_entries, m.processed_entries,
                        m.failed_entries, m.skipped_entries
                 FROM bulk_submissions s
                 CROSS JOIN LATERAL (
                     SELECT COUNT(*) AS manifest_count,
                            COALESCE(SUM(total_entries), 0)::BIGINT AS total_entries,
                            COALESCE(SUM(processed_entries), 0)::BIGINT AS processed_entries,
                            COALESCE(SUM(failed_entries), 0)::BIGINT AS failed_entries,
                            COALESCE(SUM(skipped_entries), 0)::BIGINT AS skipped_entries
                     FROM bulk_manifests
                     WHERE tenant_id = s.tenant_id AND submitter = s.submitter
                       AND submission_id = s.submission_id
                 ) m
                 WHERE s.tenant_id = $1 AND s.submitter = $2 AND s.submission_id = $3",
                &[
                    &tenant_id,
                    &id.submitter.as_str(),
                    &id.submission_id.as_str(),
                ],
            )
            .await
            .map_err(|e| internal_error(format!("Failed to get submission: {}", e)))?;

        let Some(row) = rows.first() else {
            return Ok(None);
        };
        let status_str: String = row.get(0);
        if status_str == "purging" {
            return Ok(None);
        }
        let created_at: chrono::DateTime<Utc> = row.get(1);
        let updated_at: chrono::DateTime<Utc> = row.get(2);
        let completed_at: Option<chrono::DateTime<Utc>> = row.get(3);
        let metadata: Option<Value> = row.get(4);
        let manifest_count: i64 = row.get(5);
        let total: i64 = row.get(6);
        let processed: i64 = row.get(7);
        let failed: i64 = row.get(8);
        let skipped: i64 = row.get(9);

        let status: SubmissionStatus = status_str
            .parse()
            .map_err(|_| internal_error(format!("Invalid status: {}", status_str)))?;

        Ok(Some(SubmissionSummary {
            id: id.clone(),
            status,
            created_at,
            updated_at,
            completed_at,
            manifest_count: manifest_count.max(0) as u32,
            total_entries: total.max(0) as u64,
            // `processed_entries` counts successes only; skips have their own
            // counter and errors include what the worker charged per file.
            success_count: processed.max(0) as u64,
            error_count: failed.max(0) as u64,
            skipped_count: skipped.max(0) as u64,
            metadata,
        }))
    }

    async fn get_submission_status(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<Option<SubmissionStatus>> {
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();

        let row = query_opt_cached(
            &client,
            "SELECT status
             FROM bulk_submissions
             WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3",
            &[
                &tenant_id,
                &id.submitter.as_str(),
                &id.submission_id.as_str(),
            ],
        )
        .await
        .map_err(|e| internal_error(format!("Failed to get submission status: {}", e)))?;

        row.filter(|row| row.get::<_, &str>(0) != "purging")
            .map(|row| {
                let status: String = row.get(0);
                status
                    .parse()
                    .map_err(|_| internal_error(format!("Invalid status: {}", status)))
            })
            .transpose()
    }

    async fn list_submissions(
        &self,
        tenant: &TenantContext,
        submitter: Option<&str>,
        status: Option<SubmissionStatus>,
        limit: u32,
        offset: u32,
    ) -> StorageResult<Vec<SubmissionSummary>> {
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();

        let mut sql = "SELECT submitter, submission_id FROM bulk_submissions \
             WHERE tenant_id = $1 AND status <> 'purging'"
            .to_string();
        let mut params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> =
            vec![Box::new(tenant_id.to_string())];
        let mut param_idx = 2;

        if let Some(submitter) = submitter {
            sql.push_str(&format!(" AND submitter = ${}", param_idx));
            params.push(Box::new(submitter.to_string()));
            param_idx += 1;
        }

        if let Some(status) = status {
            sql.push_str(&format!(" AND status = ${}", param_idx));
            params.push(Box::new(status.to_string()));
        }

        sql.push_str(&format!(
            " ORDER BY created_at DESC LIMIT {} OFFSET {}",
            limit, offset
        ));

        let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
            .iter()
            .map(|p| p.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();

        let rows = client
            .query(&sql, &param_refs)
            .await
            .map_err(|e| internal_error(format!("Failed to query submissions: {}", e)))?;

        let mut results = Vec::new();
        for row in &rows {
            let submitter: String = row.get(0);
            let submission_id: String = row.get(1);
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
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();

        // Check current status
        let rows = client
            .query(
                "SELECT status FROM bulk_submissions
                 WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3",
                &[
                    &tenant_id,
                    &id.submitter.as_str(),
                    &id.submission_id.as_str(),
                ],
            )
            .await
            .map_err(|e| internal_error(format!("Failed to get submission status: {}", e)))?;

        if rows.is_empty() || rows[0].get::<_, &str>(0) == "purging" {
            return Err(StorageError::BulkSubmit(
                BulkSubmitError::SubmissionNotFound {
                    submitter: id.submitter.clone(),
                    submission_id: id.submission_id.clone(),
                },
            ));
        }

        let current_status: String = rows[0].get(0);
        if current_status != "in-progress" {
            return Err(StorageError::BulkSubmit(BulkSubmitError::AlreadyComplete {
                submission_id: id.submission_id.clone(),
            }));
        }

        let now = Utc::now();
        client
            .execute(
                "UPDATE bulk_submissions SET status = 'complete', completed_at = $1, updated_at = $2
                 WHERE tenant_id = $3 AND submitter = $4 AND submission_id = $5",
                &[
                    &now,
                    &now,
                    &tenant_id,
                    &id.submitter.as_str(),
                    &id.submission_id.as_str(),
                ],
            )
            .await
            .map_err(|e| internal_error(format!("Failed to complete submission: {}", e)))?;
        Ok(())
    }

    async fn abort_submission(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
        _reason: &str,
    ) -> StorageResult<u64> {
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();

        // Check current status
        let rows = client
            .query(
                "SELECT status FROM bulk_submissions
                 WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3",
                &[
                    &tenant_id,
                    &id.submitter.as_str(),
                    &id.submission_id.as_str(),
                ],
            )
            .await
            .map_err(|e| internal_error(format!("Failed to get submission status: {}", e)))?;

        if rows.is_empty() || rows[0].get::<_, &str>(0) == "purging" {
            return Err(StorageError::BulkSubmit(
                BulkSubmitError::SubmissionNotFound {
                    submitter: id.submitter.clone(),
                    submission_id: id.submission_id.clone(),
                },
            ));
        }

        let current_status: String = rows[0].get(0);
        if current_status != "in-progress" {
            return Err(StorageError::BulkSubmit(BulkSubmitError::AlreadyComplete {
                submission_id: id.submission_id.clone(),
            }));
        }

        // Count pending manifests
        let pending_row = client
            .query_one(
                "SELECT COUNT(*) FROM bulk_manifests
                 WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3
                 AND status IN ('pending', 'processing')",
                &[
                    &tenant_id,
                    &id.submitter.as_str(),
                    &id.submission_id.as_str(),
                ],
            )
            .await
            .map_err(|e| internal_error(format!("Failed to count pending manifests: {}", e)))?;

        let pending_count: i64 = pending_row.get(0);
        let now = Utc::now();

        // Update submission status
        client
            .execute(
                "UPDATE bulk_submissions SET status = 'aborted', completed_at = $1, updated_at = $2
                 WHERE tenant_id = $3 AND submitter = $4 AND submission_id = $5",
                &[
                    &now,
                    &now,
                    &tenant_id,
                    &id.submitter.as_str(),
                    &id.submission_id.as_str(),
                ],
            )
            .await
            .map_err(|e| internal_error(format!("Failed to abort submission: {}", e)))?;

        // Update pending manifests to failed
        client
            .execute(
                "UPDATE bulk_manifests SET status = 'failed',
                     file_request_headers = NULL, file_encryption_key = NULL
                 WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3
                 AND status IN ('pending', 'processing')",
                &[
                    &tenant_id,
                    &id.submitter.as_str(),
                    &id.submission_id.as_str(),
                ],
            )
            .await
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
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();

        // Check submission exists and is in progress
        let rows = client
            .query(
                "SELECT status FROM bulk_submissions
                 WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3",
                &[
                    &tenant_id,
                    &submission_id.submitter.as_str(),
                    &submission_id.submission_id.as_str(),
                ],
            )
            .await
            .map_err(|e| internal_error(format!("Failed to get submission: {}", e)))?;

        if rows.is_empty() || rows[0].get::<_, &str>(0) == "purging" {
            return Err(StorageError::BulkSubmit(
                BulkSubmitError::SubmissionNotFound {
                    submitter: submission_id.submitter.clone(),
                    submission_id: submission_id.submission_id.clone(),
                },
            ));
        }

        let status: String = rows[0].get(0);
        if status != "in-progress" {
            return Err(StorageError::BulkSubmit(BulkSubmitError::InvalidState {
                submission_id: submission_id.submission_id.clone(),
                expected: "in-progress".to_string(),
                actual: status,
            }));
        }

        let manifest_id = Uuid::new_v4().to_string();
        let now = Utc::now();

        client
            .execute(
                "INSERT INTO bulk_manifests
                 (tenant_id, submitter, submission_id, manifest_id, manifest_url, replaces_manifest_url, status, added_at)
                 VALUES ($1, $2, $3, $4, $5, $6, 'pending', $7)",
                &[
                    &tenant_id,
                    &submission_id.submitter.as_str(),
                    &submission_id.submission_id.as_str(),
                    &manifest_id.as_str(),
                    &manifest_url,
                    &replaces_manifest_url,
                    &now,
                ],
            )
            .await
            .map_err(|e| internal_error(format!("Failed to add manifest: {}", e)))?;

        // Update submission updated_at
        client
            .execute(
                "UPDATE bulk_submissions SET updated_at = $1
                 WHERE tenant_id = $2 AND submitter = $3 AND submission_id = $4",
                &[
                    &now,
                    &tenant_id,
                    &submission_id.submitter.as_str(),
                    &submission_id.submission_id.as_str(),
                ],
            )
            .await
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
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();

        let rows = query_cached(
            &client,
            &GET_MANIFEST_SQL,
            &[
                &tenant_id,
                &submission_id.submitter.as_str(),
                &submission_id.submission_id.as_str(),
                &manifest_id,
            ],
        )
        .await
        .map_err(|e| internal_error(format!("Failed to get manifest: {}", e)))?;

        if rows.is_empty() {
            return Ok(None);
        }

        Ok(Some(decode_submission_manifest_row(&rows[0])?))
    }

    async fn list_manifests(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
    ) -> StorageResult<Vec<SubmissionManifest>> {
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();

        // One query, one connection checkout: the previous shape selected the
        // ids first and then called `get_manifest` per row while still holding
        // this client, so on a pool of one connection the list waited for a
        // connection it was itself holding until the pool timed out (#1144).
        let rows = client
            .query(
                &format!(
                    "SELECT {SUBMISSION_MANIFEST_COLUMNS}
                     FROM bulk_manifests
                     WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3
                     ORDER BY added_at"
                ),
                &[
                    &tenant_id,
                    &submission_id.submitter.as_str(),
                    &submission_id.submission_id.as_str(),
                ],
            )
            .await
            .map_err(|e| internal_error(format!("Failed to query manifests: {}", e)))?;

        let mut results = Vec::with_capacity(rows.len());
        for row in &rows {
            results.push(decode_submission_manifest_row(row)?);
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

    /// Up to `max_connections / 2` batches of one file in flight: each holds
    /// a pooled connection for its transaction, and the rest of the pool
    /// stays for the promote and touch statements, the lease heartbeat, and
    /// everything else the server runs.
    fn max_batch_writers(&self) -> u32 {
        (self.config().max_connections / 2).clamp(1, u32::MAX as usize) as u32
    }

    /// One batch of a file stream (see [`crate::core::bulk_submit_stream`]).
    ///
    /// The batch's advisory locks are taken at `BEGIN`, in sorted key order,
    /// and [`BatchTicket::began`] is signalled right after, so the next
    /// batch of the file acquires its own only once this one holds all of
    /// its: a later batch can never hold a key an earlier one still waits
    /// for, whatever the i32 lock keys collide on. The entry writes run
    /// concurrently with the other batches in flight; the file-progress row,
    /// the manifest counters and the `COMMIT` that carries them run inside
    /// the batch's [`crate::core::bulk_submit_stream::ChargeTurn`], so the
    /// file watermark advances in batch order. A refused turn (an earlier
    /// batch failed before charging) rolls this batch back: nothing of it
    /// persists, and the watermark stays below it for the next run.
    async fn process_entries_ticketed(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_id: &str,
        entries: Vec<NdjsonEntry>,
        options: &BulkProcessingOptions,
        ticket: BatchTicket,
    ) -> StorageResult<Vec<BulkEntryResult>> {
        let tenant_id = tenant.tenant_id().as_str();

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

        // Promote a pending manifest to processing, on a client scoped to this
        // one statement.
        //
        // `status = 'pending'` makes this the promotion of the first batch and
        // nothing else. The shared engine runs the statement on *every* batch,
        // both in synchronous `process_entries` calls and in the lease-holding
        // worker that reaches it through `process_ndjson_stream`, and once the
        // manifest is `processing` the later batches must leave the column
        // alone instead of rewriting the value it already has. Every other
        // state, whether `failed` after `abort_submission` moved the manifest,
        // `replaced`, or any terminal status, matches nothing, so an abort
        // cannot read as if it had never happened (#968).
        {
            let client = self.get_client().await?;
            execute_cached(
                &client,
                    "UPDATE bulk_manifests SET status = 'processing'
                     WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3 AND manifest_id = $4
                       AND status = 'pending'",
                    &[
                        &tenant_id,
                        &submission_id.submitter.as_str(),
                        &submission_id.submission_id.as_str(),
                        &manifest_id,
                    ],
            )
            .await
            .map_err(|e| internal_error(format!("Failed to update manifest status: {}", e)))?;
        }

        let file_url = options.file_url.as_deref().unwrap_or("");

        // Opt-in `HFS_BULK_SUBMIT_RECORD_CHANGES=false`: lazily create the
        // marker table once per process outside the resource batch transaction.
        if !options.record_changes && !self.untracked_changes_table_ready.load(Ordering::Acquire) {
            self.ensure_untracked_changes_table().await?;
        }

        // One transaction per batch (#872, mirroring the SQLite batch ingest
        // from #815): entry rows, history, search-index writes, rollback
        // records, and per-line receipts commit together — one WAL flush per
        // batch instead of four-plus autocommit round trips per resource, and
        // the rollback log can never diverge from what was actually written.
        // Existing and legacy-path entries run under savepoints: on Postgres a
        // failed statement aborts the whole transaction, and the savepoint
        // contains a failure to its one entry the way SQLite's per-statement
        // independence does. Eligible fresh runs flush together before the
        // next savepoint opens.
        let transaction_options = crate::core::TransactionOptions {
            fhir_version: Some(FhirVersion::default_enabled()),
            defer_search_indexing: options.defer_indexing,
            ..Default::default()
        };
        let lock_plan = planned_batch_keys(&entries);
        let mut txn = match lock_plan.clone() {
            Some(keys) => {
                self.begin_planned_transaction(tenant, transaction_options.clone(), keys)
                    .await?
            }
            None => {
                self.begin_bulk_exclusive_transaction(tenant, transaction_options.clone())
                    .await?
            }
        };
        // Every lock this batch will hold is held: the file's next batch may
        // take its own.
        ticket.began();
        let grouped_eligible =
            is_grouped_fresh_create_eligible(&entries, options, self.is_search_offloaded());
        // With other batches of the file in flight, a grouped attempt that
        // fails must be undone *without* giving the advisory locks up: a
        // later batch, admitted after `began`, may be blocked on one of them
        // and is waiting for this batch's charge turn to come — re-acquiring
        // that key from scratch would deadlock. A savepoint keeps the locks
        // and rolls the attempt back inside the transaction.
        let grouped_savepoint = grouped_eligible && ticket.is_sequenced();
        if grouped_savepoint {
            txn.savepoint(GROUPED_ATTEMPT_SAVEPOINT).await?;
        }
        let processed = if grouped_eligible {
            let existing_keys = self.classify_existing_keys(&txn, &entries).await;
            let attempt = match existing_keys {
                Ok(existing_keys) if existing_keys.len() == entries.len() => Ok(None),
                Ok(existing_keys) => self
                    .process_mixed_entries_in_tx(
                        &mut txn,
                        manifest_id,
                        &entries,
                        &existing_keys,
                        options,
                    )
                    .await
                    .map(Some),
                Err(error) => Err(error),
            };

            let mixed = match attempt {
                Ok(mixed) => mixed,
                Err(MixedAttemptError::ReplayWholeBatch(grouped_error)) => {
                    let kept_locks = grouped_savepoint
                        && match txn.rollback_to_savepoint(GROUPED_ATTEMPT_SAVEPOINT).await {
                            Ok(()) => true,
                            Err(rollback_error) => {
                                // The connection itself is in trouble: fall
                                // back to a fresh transaction below, as the
                                // serial path does.
                                tracing::warn!(
                                    "grouped PostgreSQL bulk-submit create failed and its savepoint \
                                     could not be rolled back ({rollback_error}); replaying on a \
                                     fresh transaction: {grouped_error}"
                                );
                                false
                            }
                        };
                    if !kept_locks {
                        // The tentative transaction may contain buffered creates
                        // or a partially executed grouped statement. Await its
                        // rollback before trying to acquire the replacement
                        // connection; this is required for a pool of size one.
                        crate::core::Transaction::rollback(Box::new(txn))
                            .await
                            .map_err(|rollback_error| {
                                internal_error(format!(
                                    "Failed to roll back grouped fresh-create attempt after '{grouped_error}': {rollback_error}"
                                ))
                            })?;
                        txn = match lock_plan.clone() {
                            Some(keys) => {
                                self.begin_planned_transaction(tenant, transaction_options, keys)
                                    .await?
                            }
                            None => {
                                self.begin_bulk_exclusive_transaction(tenant, transaction_options)
                                    .await?
                            }
                        };
                    }
                    tracing::debug!(
                        "grouped PostgreSQL bulk-submit create failed; replaying entries individually: {grouped_error}"
                    );
                    None
                }
                Err(MixedAttemptError::Fatal(error)) => return Err(error),
            };

            if let Some(mixed) = mixed {
                // Only stage receipts and rollback records after every fresh
                // run has flushed successfully. Bookkeeping failures are not
                // eligible for whole-batch replay.
                // A batch may now be far larger than `MAX_GROUPED_FRESH_CREATES`
                // (#1455), so bookkeeping is staged in bounded slices rather
                // than one statement per column array. Receipts and rollback
                // records are independent inserts and an existing entry that
                // failed contributes a receipt without a change, so the two
                // sequences are advanced separately instead of zipped.
                let mut result_offset = 0;
                let mut change_offset = 0;
                while result_offset < mixed.results.len() || change_offset < mixed.changes.len() {
                    let result_end =
                        (result_offset + BOOKKEEPING_FLUSH_SIZE).min(mixed.results.len());
                    let change_end =
                        (change_offset + BOOKKEEPING_FLUSH_SIZE).min(mixed.changes.len());
                    self.flush_entry_rows_tx(
                        &txn,
                        submission_id,
                        manifest_id,
                        file_url,
                        &mixed.results[result_offset..result_end],
                        &mixed.changes[change_offset..change_end],
                        options.receipt_mode,
                    )
                    .await?;
                    result_offset = result_end;
                    change_offset = change_end;
                }
                ProcessedEntryBatch {
                    results: mixed.results,
                    aborted_on_max_errors: false,
                    committed_resources: mixed.resources,
                }
            } else {
                self.process_entries_individually(
                    &mut txn,
                    submission_id,
                    manifest_id,
                    &entries,
                    options,
                )
                .await?
            }
        } else {
            self.process_entries_individually(
                &mut txn,
                submission_id,
                manifest_id,
                &entries,
                options,
            )
            .await?
        };

        let ProcessedEntryBatch {
            results,
            aborted_on_max_errors,
            committed_resources,
        } = processed;

        // Charge the batch to the manifest's counters inside the batch
        // transaction, so they commit (or vanish) with the rows they describe.
        //
        // Counters accumulate across runs and never move backwards (#969), but
        // a line of a file is charged only once: `bulk_manifest_file_progress`
        // remembers the highest line already counted per file, and a re-walk
        // of that file (lost lease, reclaim, whole-file retry) adds only the
        // lines beyond it. Without that, every pass added the whole file again
        // and `total_entries` reported a multiple of the manifest (#1127).
        // Callers without a file URL have no line identity to key on and keep
        // plain accumulation.
        //
        // Last before the commit on purpose: the manifest row lock taken here is
        // held only for the commit, not for the batch's entry writes, so the
        // lease heartbeat never waits behind a batch.
        //
        // And in file order: the watermark below is "every line up to here is
        // committed", which only holds if the batches of a file charge in the
        // order they were read. With other batches in flight, this one waits
        // for its turn; a refused turn means an earlier batch failed before
        // charging, and this batch rolls back rather than move the watermark
        // past lines that are not in.
        let turn = match ticket.wait_charge().await {
            Ok(turn) => turn,
            Err(error) => {
                let _ = crate::core::Transaction::rollback(Box::new(txn)).await;
                return Err(error);
            }
        };
        {
            let client = txn.raw_client()?;
            let submitter = submission_id.submitter.as_str();
            let sub_id_str = submission_id.submission_id.as_str();
            let tally = match options.file_url.as_deref() {
                Some(url) => {
                    // Creates the file's row or locks the existing one, and
                    // returns what earlier passes already counted.
                    let row = query_one_cached(
                        client,
                            "INSERT INTO bulk_manifest_file_progress
                                (tenant_id, submitter, submission_id, manifest_id, file_url)
                             VALUES ($1, $2, $3, $4, $5)
                             ON CONFLICT (tenant_id, submitter, submission_id, manifest_id, file_url)
                             DO UPDATE SET max_line = bulk_manifest_file_progress.max_line
                             RETURNING max_line",
                            &[&tenant_id, &submitter, &sub_id_str, &manifest_id, &url],
                    )
                    .await
                    .map_err(|e| {
                        internal_error(format!("Failed to lock file progress: {}", e))
                    })?;
                    let counted: i64 = row.get(0);
                    let tally = BatchTally::beyond(&results, Some(counted.max(0) as u64));
                    execute_cached(
                        client,
                        "UPDATE bulk_manifest_file_progress SET
                                max_line = GREATEST(max_line, $1::BIGINT),
                                total_entries = total_entries + $2::BIGINT,
                                processed_entries = processed_entries + $3::BIGINT,
                                failed_entries = failed_entries + $4::BIGINT,
                                skipped_entries = skipped_entries + $5::BIGINT
                             WHERE tenant_id = $6 AND submitter = $7 AND submission_id = $8
                               AND manifest_id = $9 AND file_url = $10",
                        &[
                            &tally.last_line,
                            &tally.entries,
                            &tally.succeeded,
                            &tally.failed,
                            &tally.skipped,
                            &tenant_id,
                            &submitter,
                            &sub_id_str,
                            &manifest_id,
                            &url,
                        ],
                    )
                    .await
                    .map_err(|e| {
                        internal_error(format!("Failed to update file progress: {}", e))
                    })?;
                    tally
                }
                None => BatchTally::beyond(&results, None),
            };
            let watermark_moved = options.file_url.is_some() && tally.entries > 0;
            // `processed_entries` counts successes, `skipped_entries` the
            // deliberate skips, and `last_processed_line` advances by the
            // entries newly charged (#969, #954).
            match execute_cached(
                client,
                    "UPDATE bulk_manifests SET
                        total_entries = total_entries + $1,
                        processed_entries = processed_entries + $2,
                        failed_entries = failed_entries + $3,
                        skipped_entries = skipped_entries + $4,
                        last_processed_line = last_processed_line + $5,
                        attempts = CASE WHEN $10::BOOLEAN THEN 0 ELSE attempts END
                     WHERE tenant_id = $6 AND submitter = $7 AND submission_id = $8 AND manifest_id = $9",
                    &[
                        &(tally.entries as i32),
                        &(tally.succeeded as i32),
                        &(tally.failed as i32),
                        &(tally.skipped as i32),
                        &tally.entries,
                        &tenant_id,
                        &submitter,
                        &sub_id_str,
                        &manifest_id,
                        &watermark_moved,
                    ],
            )
            .await
            .map_err(|e| internal_error(format!("Failed to update manifest counts: {}", e)))
            {
                Ok(_) => {}
                Err(error) => {
                    // A late bookkeeping failure leaves the batch transaction
                    // aborted. Roll it back on this connection so the pooled
                    // session (and its six cached statements) is recycled
                    // clean instead of being discarded by Drop.
                    let _ =
                        crate::core::Transaction::rollback(Box::new(txn)).await;
                    return Err(error);
                }
            }
            // Another instance can expire and reuse the id between submissions.
            // The database marker is authoritative for each committed batch.
            if !options.record_changes {
                match execute_cached(
                    client,
                    "INSERT INTO bulk_submissions_untracked_changes
                        (tenant_id, submitter, submission_id)
                     VALUES ($1, $2, $3)
                     ON CONFLICT (tenant_id, submitter, submission_id) DO NOTHING",
                    &[&tenant_id, &submitter, &sub_id_str],
                )
                .await
                .map_err(|e| {
                    internal_error(format!("Failed to mark submission untracked changes: {e}"))
                }) {
                    Ok(_) => {}
                    Err(error) => {
                        let _ = crate::core::Transaction::rollback(Box::new(txn)).await;
                        return Err(error);
                    }
                }
            }
        }

        crate::core::Transaction::commit(Box::new(txn)).await?;
        // The watermark is durable: the next batch of the file may charge.
        turn.complete();
        // A committed SearchParameter in this batch changes the tenant's
        // overlay. Postgres's per-tenant loader reads the in-memory
        // `stored_by_tenant` cache, which only `reload_stored_cache` refreshes,
        // so reload it here as the CRUD and bundle paths do (#1682). Once per
        // batch, since the reload reads every stored SearchParameter, and
        // before the max-errors return, since that batch has committed too. A
        // reload failure must not fail a committed batch.
        if entries
            .iter()
            .any(|entry| entry.resource_type == "SearchParameter")
        {
            if let Err(e) = self.reload_stored_cache().await {
                tracing::warn!("SearchParameter cache reload failed: {e}");
            }
        }
        // Durable now: report it before the max-errors return, so it cannot
        // lose committed work (#1078).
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

        let now = Utc::now();
        let client = self.get_client().await?;
        // Update submission updated_at
        execute_cached(
            &client,
            "UPDATE bulk_submissions SET updated_at = $1
                 WHERE tenant_id = $2 AND submitter = $3 AND submission_id = $4",
            &[
                &now,
                &tenant_id,
                &submission_id.submitter.as_str(),
                &submission_id.submission_id.as_str(),
            ],
        )
        .await
        .map_err(|e| internal_error(format!("Failed to update submission: {}", e)))?;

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
                i32::try_from(cursor.line_number).map_err(|_| {
                    invalid_entry_result_page(
                        "Receipt cursor line exceeds PostgreSQL INTEGER range",
                    )
                })?,
            )),
            Some(EntryResultContinuation::Offset(_) | EntryResultContinuation::Listing(_)) => {
                return Err(invalid_entry_result_page(
                    "PostgreSQL receipt pages require a keyset continuation",
                ));
            }
        };
        let client = self.get_client().await?;
        let mut params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> = vec![
            Box::new(tenant.tenant_id().as_str().to_string()),
            Box::new(submission_id.submitter.clone()),
            Box::new(submission_id.submission_id.clone()),
            Box::new(manifest_id.to_string()),
        ];
        let sql = if let Some(outcome) = outcome_filter {
            let mut sql = "SELECT file_url, line_number, resource_type, resource_id, created, outcome, operation_outcome
                 FROM bulk_entry_results
                 WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3 AND manifest_id = $4"
                .to_string();
            sql.push_str(&format!(" AND outcome = ${}", params.len() + 1));
            params.push(Box::new(outcome.to_string()));
            if let Some((file, line)) = after {
                sql.push_str(&format!(
                    " AND (file_url, line_number) > (${}, ${})",
                    params.len() + 1,
                    params.len() + 2
                ));
                params.push(Box::new(file.to_string()));
                params.push(Box::new(line));
            }
            sql.push_str(&format!(
                " ORDER BY file_url, line_number LIMIT ${}",
                params.len() + 1
            ));
            params.push(Box::new(i64::from(limit)));
            sql
        } else {
            // Unfiltered keyset pagination (used by `write_result_artifacts` to
            // walk every receipt of a manifest). When `bulk_entry_results` has
            // not yet been analyzed (`reltuples = -1`), four plain equality
            // predicates estimate 1 row, causing PostgreSQL to pick the
            // smaller `idx_bulk_entry_results_outcome` + `Sort` (scanning and
            // sorting the entire manifest on every 1,000-row page). Expressing
            // the manifest + keyset bound as a 3-tuple row comparison paired
            // with `manifest_id <= $4` and `ORDER BY manifest_id, file_url,
            // line_number` selects the exact same rows in the exact same order
            // while keeping the planner on `bulk_entry_results_pkey` with zero
            // sort on both unanalyzed and analyzed tables.
            let (op, cursor_file, cursor_line) = match after {
                Some((file, line)) => (">", file.to_string(), line),
                None => (">=", String::new(), i32::MIN),
            };
            params.push(Box::new(cursor_file));
            params.push(Box::new(cursor_line));
            params.push(Box::new(i64::from(limit)));
            format!(
                "SELECT file_url, line_number, resource_type, resource_id, created, outcome, operation_outcome
                 FROM bulk_entry_results
                 WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3
                   AND (manifest_id, file_url, line_number) {op} ($4, $5, $6)
                   AND manifest_id <= $4
                 ORDER BY manifest_id, file_url, line_number
                 LIMIT $7"
            )
        };
        let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
            .iter()
            .map(|p| p.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();
        let rows = client
            .query(&sql, &param_refs)
            .await
            .map_err(|e| internal_error(format!("Failed to query receipt page: {e}")))?;
        let entries: Vec<PagedEntryResult> = rows
            .iter()
            .map(|row| -> StorageResult<_> {
                let decode = |e| internal_error(format!("Failed to decode receipt page: {e}"));
                let file_url: String = row.try_get(0).map_err(decode)?;
                let line: i32 = row.try_get(1).map_err(decode)?;
                let line_number = u64::try_from(line).map_err(|_| {
                    internal_error("Negative stored receipt line number".to_string())
                })?;
                let resource_type = row.try_get(2).map_err(decode)?;
                let resource_id = row.try_get(3).map_err(decode)?;
                let created: Option<bool> = row.try_get(4).map_err(decode)?;
                let outcome_str: String = row.try_get(5).map_err(decode)?;
                let operation_outcome = row.try_get(6).map_err(decode)?;
                // Preserve the existing interpretation of unknown outcome labels.
                let outcome = outcome_str
                    .parse()
                    .unwrap_or(BulkEntryOutcome::ProcessingError);
                Ok(PagedEntryResult {
                    stored_identity: Some(EntryResultCursor {
                        file_url,
                        line_number,
                    }),
                    result: BulkEntryResult {
                        line_number,
                        resource_type,
                        resource_id,
                        created: created.unwrap_or(false),
                        unchanged: false,
                        outcome,
                        operation_outcome,
                    },
                })
            })
            .collect::<StorageResult<_>>()?;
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
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();

        if self.bulk_submit_receipt_mode == BulkSubmitReceiptMode::ErrorsOnly {
            // In opt-in `errors_only` mode, plain success receipts are not
            // stored; derive `success` from the manifest's entry counter minus
            // stored non-success receipts.
            let row = client
                .query_one(
                    "SELECT
                        COALESCE(m.total_entries, 0)::BIGINT,
                        COALESCE(r.validation_error, 0)::BIGINT,
                        COALESCE(r.processing_error, 0)::BIGINT,
                        COALESCE(r.skipped, 0)::BIGINT
                     FROM (
                         SELECT total_entries
                         FROM bulk_manifests
                         WHERE tenant_id = $1 AND submitter = $2
                           AND submission_id = $3 AND manifest_id = $4
                     ) m
                     FULL OUTER JOIN (
                         SELECT
                             SUM(CASE WHEN outcome = 'validation-error' THEN 1 ELSE 0 END) AS validation_error,
                             SUM(CASE WHEN outcome = 'processing-error' THEN 1 ELSE 0 END) AS processing_error,
                             SUM(CASE WHEN outcome = 'skipped' THEN 1 ELSE 0 END) AS skipped
                         FROM bulk_entry_results
                         WHERE tenant_id = $1 AND submitter = $2
                           AND submission_id = $3 AND manifest_id = $4
                           AND outcome <> 'success'
                     ) r ON TRUE",
                    &[
                        &tenant_id,
                        &submission_id.submitter.as_str(),
                        &submission_id.submission_id.as_str(),
                        &manifest_id,
                    ],
                )
                .await
                .map_err(|e| internal_error(format!("Failed to count entries: {}", e)))?;

            let manifest_total = row.get::<_, i64>(0).max(0) as u64;
            let validation_error = row.get::<_, i64>(1).max(0) as u64;
            let processing_error = row.get::<_, i64>(2).max(0) as u64;
            let skipped = row.get::<_, i64>(3).max(0) as u64;
            let non_success = validation_error + processing_error + skipped;
            let total = manifest_total.max(non_success);
            let success = total.saturating_sub(non_success);

            return Ok(EntryCountSummary {
                total,
                success,
                validation_error,
                processing_error,
                skipped,
            });
        }

        let row = client
            .query_one(
                "SELECT
                    COUNT(*),
                    SUM(CASE WHEN outcome = 'success' THEN 1 ELSE 0 END),
                    SUM(CASE WHEN outcome = 'validation-error' THEN 1 ELSE 0 END),
                    SUM(CASE WHEN outcome = 'processing-error' THEN 1 ELSE 0 END),
                    SUM(CASE WHEN outcome = 'skipped' THEN 1 ELSE 0 END)
                 FROM bulk_entry_results
                 WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3 AND manifest_id = $4",
                &[
                    &tenant_id,
                    &submission_id.submitter.as_str(),
                    &submission_id.submission_id.as_str(),
                    &manifest_id,
                ],
            )
            .await
            .map_err(|e| internal_error(format!("Failed to count entries: {}", e)))?;

        let total: i64 = row.get(0);
        let success: Option<i64> = row.get(1);
        let validation_error: Option<i64> = row.get(2);
        let processing_error: Option<i64> = row.get(3);
        let skipped: Option<i64> = row.get(4);

        Ok(EntryCountSummary {
            total: total as u64,
            success: success.unwrap_or(0) as u64,
            validation_error: validation_error.unwrap_or(0) as u64,
            processing_error: processing_error.unwrap_or(0) as u64,
            skipped: skipped.unwrap_or(0) as u64,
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
        let mut client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();
        let txn = client
            .transaction()
            .await
            .map_err(|e| internal_error(format!("Failed to begin unindexed-mark txn: {}", e)))?;

        // One statement per slice of entries, joined against the ids as
        // arrays: no index covers (`resource_type`, `resource_id`) on this
        // table, so each statement is one pass over the manifest's rows — one
        // statement per entry was one pass per entry, measured at 4.8 s each
        // on a 19 M-row manifest, 56 h for 43 k rejected entries (#939).
        let mut affected = 0u64;
        if self.bulk_submit_receipt_mode == BulkSubmitReceiptMode::ErrorsOnly {
            // In `errors_only` mode, plain success receipts are not stored, so
            // entries without a matching receipt get a synthetic
            // `processing-error` receipt keyed by `('unindexed:<type>/<id>', 0)`
            // gated on the manifest having ingested entries.
            for slice in entries.chunks(UNINDEXED_MARK_SLICE) {
                let resource_types: Vec<&str> =
                    slice.iter().map(|e| e.resource_type.as_str()).collect();
                let resource_ids: Vec<&str> =
                    slice.iter().map(|e| e.resource_id.as_str()).collect();
                let outcomes: Vec<&serde_json::Value> =
                    slice.iter().map(|e| &e.operation_outcome).collect();
                let updated_rows = txn
                    .query(
                        "UPDATE bulk_entry_results AS r
                         SET outcome = 'processing-error', operation_outcome = u.operation_outcome
                         FROM unnest($5::text[], $6::text[], $7::jsonb[])
                              AS u(resource_type, resource_id, operation_outcome)
                         WHERE r.tenant_id = $1 AND r.submitter = $2 AND r.submission_id = $3
                           AND r.manifest_id = $4
                           AND r.resource_type = u.resource_type AND r.resource_id = u.resource_id
                         RETURNING r.resource_type, r.resource_id",
                        &[
                            &tenant_id,
                            &submission_id.submitter.as_str(),
                            &submission_id.submission_id.as_str(),
                            &manifest_id,
                            &resource_types,
                            &resource_ids,
                            &outcomes,
                        ],
                    )
                    .await
                    .map_err(|e| {
                        internal_error(format!("Failed to mark entries unindexed: {}", e))
                    })?;
                affected += updated_rows.len() as u64;

                let mut matched: HashSet<(String, String)> =
                    HashSet::with_capacity(updated_rows.len());
                for row in updated_rows {
                    matched.insert((row.get::<_, String>(0), row.get::<_, String>(1)));
                }

                let mut missing_urls: Vec<String> = Vec::new();
                let mut missing_types: Vec<&str> = Vec::new();
                let mut missing_ids: Vec<&str> = Vec::new();
                let mut missing_outcomes: Vec<&serde_json::Value> = Vec::new();
                let mut seen_missing: HashSet<(&str, &str)> = HashSet::new();
                for entry in slice {
                    let key = (entry.resource_type.as_str(), entry.resource_id.as_str());
                    if !matched.contains(&(entry.resource_type.clone(), entry.resource_id.clone()))
                        && seen_missing.insert(key)
                    {
                        missing_urls.push(format!(
                            "unindexed:{}/{}",
                            entry.resource_type, entry.resource_id
                        ));
                        missing_types.push(entry.resource_type.as_str());
                        missing_ids.push(entry.resource_id.as_str());
                        missing_outcomes.push(&entry.operation_outcome);
                    }
                }

                if !missing_urls.is_empty() {
                    let inserted = txn
                        .execute(
                            "INSERT INTO bulk_entry_results
                             (tenant_id, submitter, submission_id, manifest_id, file_url,
                              line_number, resource_type, resource_id, created, outcome,
                              operation_outcome)
                             SELECT $1, $2, $3, $4, u.file_url, 0, u.resource_type,
                                    u.resource_id, NULL, 'processing-error', u.operation_outcome
                             FROM unnest($5::text[], $6::text[], $7::text[], $8::jsonb[])
                                  AS u(file_url, resource_type, resource_id, operation_outcome)
                             WHERE EXISTS (
                                 SELECT 1 FROM bulk_manifests m
                                 WHERE m.tenant_id = $1 AND m.submitter = $2
                                   AND m.submission_id = $3 AND m.manifest_id = $4
                                   AND m.total_entries > 0
                             )
                             ON CONFLICT (tenant_id, submitter, submission_id, manifest_id, file_url, line_number)
                             DO UPDATE SET resource_type = EXCLUDED.resource_type,
                                           resource_id = EXCLUDED.resource_id,
                                           outcome = EXCLUDED.outcome,
                                           operation_outcome = EXCLUDED.operation_outcome",
                            &[
                                &tenant_id,
                                &submission_id.submitter.as_str(),
                                &submission_id.submission_id.as_str(),
                                &manifest_id,
                                &missing_urls,
                                &missing_types,
                                &missing_ids,
                                &missing_outcomes,
                            ],
                        )
                        .await
                        .map_err(|e| {
                            internal_error(format!(
                                "Failed to record unindexed error receipts: {}",
                                e
                            ))
                        })?;
                    affected += inserted;
                }
            }
        } else {
            for slice in entries.chunks(UNINDEXED_MARK_SLICE) {
                let resource_types: Vec<&str> =
                    slice.iter().map(|e| e.resource_type.as_str()).collect();
                let resource_ids: Vec<&str> =
                    slice.iter().map(|e| e.resource_id.as_str()).collect();
                let outcomes: Vec<&serde_json::Value> =
                    slice.iter().map(|e| &e.operation_outcome).collect();
                let rows = txn
                    .execute(
                        "UPDATE bulk_entry_results AS r
                         SET outcome = 'processing-error', operation_outcome = u.operation_outcome
                         FROM unnest($5::text[], $6::text[], $7::jsonb[])
                              AS u(resource_type, resource_id, operation_outcome)
                         WHERE r.tenant_id = $1 AND r.submitter = $2 AND r.submission_id = $3
                           AND r.manifest_id = $4
                           AND r.resource_type = u.resource_type AND r.resource_id = u.resource_id",
                        &[
                            &tenant_id,
                            &submission_id.submitter.as_str(),
                            &submission_id.submission_id.as_str(),
                            &manifest_id,
                            &resource_types,
                            &resource_ids,
                            &outcomes,
                        ],
                    )
                    .await
                    .map_err(|e| {
                        internal_error(format!("Failed to mark entries unindexed: {}", e))
                    })?;
                affected += rows;
            }
        }

        txn.commit()
            .await
            .map_err(|e| internal_error(format!("Failed to commit unindexed-mark txn: {}", e)))?;
        Ok(affected)
    }
}

impl PostgresBackend {
    /// Classifies the keys already present for this tenant, including
    /// tombstones. This is only a routing snapshot: absent keys are not
    /// reserved, so a later fresh-run conflict still requires replay.
    async fn classify_existing_keys(
        &self,
        txn: &super::transaction::PostgresTransaction,
        entries: &[NdjsonEntry],
    ) -> Result<HashSet<(String, String)>, MixedAttemptError> {
        use crate::core::Transaction;

        let tenant_id = txn.tenant().tenant_id().as_str();
        let client = txn
            .raw_client()
            .map_err(MixedAttemptError::ReplayWholeBatch)?;
        let mut existing_keys = HashSet::new();
        // A batch is no longer capped at `MAX_GROUPED_FRESH_CREATES` entries
        // (#1455), so the unnest arrays are chunked to keep one lookup's
        // parameter payload bounded. Every chunk must run: this snapshot has
        // to name each existing key, not merely prove that one exists.
        for chunk in entries.chunks(MAX_GROUPED_FRESH_CREATES) {
            let resource_types: Vec<&str> = chunk
                .iter()
                .map(|entry| entry.resource_type.as_str())
                .collect();
            let resource_ids: Vec<&str> = chunk
                .iter()
                .map(|entry| {
                    entry
                        .resource_id
                        .as_deref()
                        .expect("grouped-create eligibility requires an explicit id")
                })
                .collect();
            let rows = query_cached(
                client,
                FRESH_CREATE_CANDIDATES_SQL,
                &[&tenant_id, &resource_types, &resource_ids],
            )
            .await
            .map_err(|error| {
                MixedAttemptError::ReplayWholeBatch(internal_error(format!(
                    "Failed to query grouped fresh-create candidates: {error}"
                )))
            })?;

            existing_keys.reserve(rows.len());
            for row in rows {
                existing_keys.insert((row.get(0), row.get(1)));
            }
        }
        Ok(existing_keys)
    }

    /// Processes an eligible batch in input order. Existing keys retain the
    /// original savepoint behavior; each maximal fresh run is flushed as one
    /// grouped create before the next existing entry opens its savepoint.
    async fn process_mixed_entries_in_tx(
        &self,
        txn: &mut super::transaction::PostgresTransaction,
        manifest_id: &str,
        entries: &[NdjsonEntry],
        existing_keys: &HashSet<(String, String)>,
        options: &BulkProcessingOptions,
    ) -> Result<MixedEntryBatch, MixedAttemptError> {
        let existing_by_position: Vec<bool> = entries
            .iter()
            .map(|entry| {
                let id = entry
                    .resource_id
                    .as_deref()
                    .expect("mixed-create eligibility requires an explicit id");
                existing_keys.contains(&(entry.resource_type.clone(), id.to_string()))
            })
            .collect();

        let want_resources = options.wants_committed_resources();
        let mut results = Vec::with_capacity(entries.len());
        let mut changes = Vec::with_capacity(if options.record_changes {
            entries.len()
        } else {
            0
        });
        let mut resources = Vec::new();
        let mut position = 0;

        while position < entries.len() {
            if existing_by_position[position] {
                let (result, change, stored) = self
                    .ingest_entry_with_savepoint(txn, manifest_id, &entries[position], options)
                    .await
                    .map_err(MixedAttemptError::Fatal)?;
                results.push(result);
                if let Some(change) = change {
                    changes.push(change);
                }
                if want_resources && let Some(stored) = stored {
                    resources.push(stored);
                }
                position += 1;
                continue;
            }

            let start = position;
            position += 1;
            while position < entries.len() && !existing_by_position[position] {
                position += 1;
            }
            let fresh = self
                .create_fresh_run(txn, manifest_id, &entries[start..position], options)
                .await?;
            results.extend(fresh.results);
            changes.extend(fresh.changes);
            resources.extend(fresh.resources);
        }

        Ok(MixedEntryBatch {
            results,
            changes,
            resources,
        })
    }

    /// Stages one maximal fresh run, then flushes it before control can move
    /// to an existing entry's savepoint. A run longer than one grouped write
    /// may hold (#1455) is partitioned by `grouped_fresh_create_ranges` and
    /// flushed a group at a time, still ahead of the next savepoint. Any error
    /// here invalidates the routing snapshot and replays the whole batch
    /// through the individual path.
    ///
    /// `options.wants_committed_resources()` keeps what `create` returns — the resource with the
    /// version and timestamp the flush writes — so an observer that indexes
    /// committed batches (#1127) gets the grouped run's contents exactly as
    /// committed, in input order (#939).
    async fn create_fresh_run(
        &self,
        txn: &mut super::transaction::PostgresTransaction,
        manifest_id: &str,
        entries: &[NdjsonEntry],
        options: &BulkProcessingOptions,
    ) -> Result<MixedEntryBatch, MixedAttemptError> {
        use crate::core::Transaction;

        let want_resources = options.wants_committed_resources();

        let ranges =
            grouped_fresh_create_ranges(entries).map_err(MixedAttemptError::ReplayWholeBatch)?;
        let mut results = Vec::with_capacity(entries.len());
        let mut changes = Vec::with_capacity(if options.record_changes {
            entries.len()
        } else {
            0
        });
        let mut resources = Vec::with_capacity(if want_resources { entries.len() } else { 0 });
        for range in ranges {
            for entry in &entries[range] {
                let created = txn
                    .create(
                        &entry.resource_type,
                        options.content_to_write(None, &entry.resource),
                    )
                    .await
                    .map_err(MixedAttemptError::ReplayWholeBatch)?;
                results.push(BulkEntryResult::success(
                    entry.line_number,
                    &entry.resource_type,
                    created.id(),
                    true,
                ));
                if options.record_changes {
                    changes.push(SubmissionChange::create(
                        manifest_id,
                        &entry.resource_type,
                        created.id(),
                        created.version_id(),
                    ));
                }
                if want_resources {
                    resources.push(created);
                }
            }

            txn.flush()
                .await
                .map_err(MixedAttemptError::ReplayWholeBatch)?;
        }

        Ok(MixedEntryBatch {
            results,
            changes,
            resources,
        })
    }

    /// Runs one entry under the original savepoint boundary. An ingestion or
    /// release error becomes a processing-error receipt after a successful
    /// rollback; failure to create or roll back the savepoint remains fatal.
    async fn ingest_entry_with_savepoint(
        &self,
        txn: &mut super::transaction::PostgresTransaction,
        manifest_id: &str,
        entry: &NdjsonEntry,
        options: &BulkProcessingOptions,
    ) -> StorageResult<IngestedEntry> {
        txn.savepoint("bulk_entry").await?;
        let outcome = match self
            .ingest_entry_in_tx(txn, manifest_id, entry, options)
            .await
        {
            Ok(ingested) => txn.release_savepoint("bulk_entry").await.map(|_| ingested),
            Err(error) => Err(error),
        };

        match outcome {
            Ok(ingested) => Ok(ingested),
            Err(error) => {
                txn.rollback_to_savepoint("bulk_entry")
                    .await
                    .map_err(|savepoint_error| {
                        internal_error(format!("{savepoint_error} after '{error}'"))
                    })?;
                Ok((
                    BulkEntryResult::processing_error(
                        entry.line_number,
                        &entry.resource_type,
                        serde_json::json!({
                            "resourceType": "OperationOutcome",
                            "issue": [{
                                "severity": "error",
                                "code": "exception",
                                "diagnostics": error.client_text()
                            }]
                        }),
                    ),
                    None,
                    None,
                ))
            }
        }
    }

    /// Runs the original per-entry path inside one batch transaction. Each
    /// entry keeps its own savepoint, point read, conflict containment,
    /// bookkeeping, and max-error behavior.
    async fn process_entries_individually(
        &self,
        txn: &mut super::transaction::PostgresTransaction,
        submission_id: &SubmissionId,
        manifest_id: &str,
        entries: &[NdjsonEntry],
        options: &BulkProcessingOptions,
    ) -> StorageResult<ProcessedEntryBatch> {
        let mut results = Vec::with_capacity(entries.len());
        let mut unflushed_result_start = 0;
        let mut pending_changes = Vec::with_capacity(if options.record_changes {
            BOOKKEEPING_FLUSH_SIZE
        } else {
            0
        });
        let mut error_count = 0u32;
        let mut aborted_on_max_errors = false;
        let file_url = options.file_url.as_deref().unwrap_or("");
        // Collected only when an observer asked for them (#1127).
        let want_resources = options.wants_committed_resources();
        let mut committed_resources = Vec::new();

        for entry in entries {
            if options.max_errors > 0 && error_count >= options.max_errors {
                if !options.continue_on_error {
                    aborted_on_max_errors = true;
                    break;
                }
                let skip_result = BulkEntryResult::skipped(
                    entry.line_number,
                    &entry.resource_type,
                    "max errors exceeded",
                );
                results.push(skip_result);
                if results.len() - unflushed_result_start == BOOKKEEPING_FLUSH_SIZE {
                    self.flush_entry_rows_tx(
                        txn,
                        submission_id,
                        manifest_id,
                        file_url,
                        &results[unflushed_result_start..],
                        &pending_changes,
                        options.receipt_mode,
                    )
                    .await?;
                    unflushed_result_start = results.len();
                    pending_changes.clear();
                }
                continue;
            }

            // The transaction buffers creates and sends them in batches, so
            // an entry's conflict can surface after its `create` returned.
            // The savepoint methods flush at the savepoint boundaries: the
            // release raises this entry's conflict inside its own savepoint,
            // and the rollback undoes only this entry's rows.
            let (entry_result, change, stored) = self
                .ingest_entry_with_savepoint(txn, manifest_id, entry, options)
                .await?;

            if entry_result.is_error() {
                error_count += 1;
            }

            if let Some(change) = change {
                pending_changes.push(change);
            }
            results.push(entry_result);
            if want_resources && let Some(stored) = stored {
                committed_resources.push(stored);
            }
            if results.len() - unflushed_result_start == BOOKKEEPING_FLUSH_SIZE {
                self.flush_entry_rows_tx(
                    txn,
                    submission_id,
                    manifest_id,
                    file_url,
                    &results[unflushed_result_start..],
                    &pending_changes,
                    options.receipt_mode,
                )
                .await?;
                unflushed_result_start = results.len();
                pending_changes.clear();
            }
        }

        self.flush_entry_rows_tx(
            txn,
            submission_id,
            manifest_id,
            file_url,
            &results[unflushed_result_start..],
            &pending_changes,
            options.receipt_mode,
        )
        .await?;

        Ok(ProcessedEntryBatch {
            results,
            aborted_on_max_errors,
            committed_resources,
        })
    }

    /// Applies one NDJSON entry inside the batch transaction, returning the
    /// entry's result plus the rollback record to write with it.
    ///
    /// Mirrors the SQLite `ingest_entry_in_txn` exactly: read-for-upsert,
    /// import-mode-aware update, create for new ids. A soft-deleted row reads
    /// as `None` and then fails the create with `AlreadyExists` — the same
    /// outcome the storage-path create produced, recorded as this entry's
    /// error by the caller's savepoint arm.
    async fn ingest_entry_in_tx(
        &self,
        txn: &mut super::transaction::PostgresTransaction,
        manifest_id: &str,
        entry: &NdjsonEntry,
        options: &BulkProcessingOptions,
    ) -> StorageResult<IngestedEntry> {
        use crate::core::Transaction;

        if let Some(id) = entry.resource_id.as_ref() {
            match txn.read(&entry.resource_type, id).await? {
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

                    // Opt-in (#1127): a replayed manifest re-sends byte-identical
                    // resources; writing them again only adds a history version
                    // and index churn. Nothing is written, so there is nothing
                    // to roll back and nothing new to index.
                    if options.skip_unchanged && content_unchanged(current.content(), &content) {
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

                    let change = options.record_changes.then(|| {
                        SubmissionChange::update(
                            manifest_id,
                            &entry.resource_type,
                            id,
                            current.version_id(),
                            (current.version_id().parse::<i32>().unwrap_or(0) + 1).to_string(),
                            current.content().clone(),
                        )
                    });
                    let updated = txn.update(&current, content).await?;

                    Ok((
                        BulkEntryResult::success(
                            entry.line_number,
                            &entry.resource_type,
                            updated.id(),
                            false,
                        ),
                        change,
                        Some(updated),
                    ))
                }
                None => {
                    let created = txn
                        .create(
                            &entry.resource_type,
                            options.content_to_write(None, &entry.resource),
                        )
                        .await?;
                    let change = options.record_changes.then(|| {
                        SubmissionChange::create(
                            manifest_id,
                            &entry.resource_type,
                            created.id(),
                            created.version_id(),
                        )
                    });

                    Ok((
                        BulkEntryResult::success(
                            entry.line_number,
                            &entry.resource_type,
                            created.id(),
                            true,
                        ),
                        change,
                        Some(created),
                    ))
                }
            }
        } else {
            let created = txn
                .create(
                    &entry.resource_type,
                    options.content_to_write(None, &entry.resource),
                )
                .await?;
            let change = options.record_changes.then(|| {
                SubmissionChange::create(
                    manifest_id,
                    &entry.resource_type,
                    created.id(),
                    created.version_id(),
                )
            });

            Ok((
                BulkEntryResult::success(
                    entry.line_number,
                    &entry.resource_type,
                    created.id(),
                    true,
                ),
                change,
                Some(created),
            ))
        }
    }

    /// Flushes rollback records and per-line receipts on the batch transaction's
    /// client, so they commit (or vanish) with the entry writes.
    #[allow(clippy::too_many_arguments)]
    async fn flush_entry_rows_tx(
        &self,
        txn: &super::transaction::PostgresTransaction,
        submission_id: &SubmissionId,
        manifest_id: &str,
        file_url: &str,
        results: &[BulkEntryResult],
        changes: &[SubmissionChange],
        receipt_mode: BulkSubmitReceiptMode,
    ) -> StorageResult<()> {
        use crate::core::Transaction;

        if results.is_empty() && changes.is_empty() {
            return Ok(());
        }

        let client = txn.raw_client()?;
        let tenant_id = txn.tenant().tenant_id().as_str().to_string();

        // The two bookkeeping inserts are independent: pipelined on the
        // transaction's connection they cost one round trip, not two.
        let record_change = async {
            if changes.is_empty() {
                return Ok(0);
            }
            let change_ids: Vec<String> = changes.iter().map(|c| c.change_id.clone()).collect();
            let change_manifest_ids: Vec<String> =
                changes.iter().map(|c| c.manifest_id.clone()).collect();
            let change_types: Vec<String> =
                changes.iter().map(|c| c.change_type.to_string()).collect();
            let change_resource_types: Vec<String> =
                changes.iter().map(|c| c.resource_type.clone()).collect();
            let change_resource_ids: Vec<String> =
                changes.iter().map(|c| c.resource_id.clone()).collect();
            let previous_versions: Vec<Option<String>> =
                changes.iter().map(|c| c.previous_version.clone()).collect();
            let new_versions: Vec<String> = changes.iter().map(|c| c.new_version.clone()).collect();
            let previous_contents: Vec<Option<Value>> =
                changes.iter().map(|c| c.previous_content.clone()).collect();
            let changed_at: Vec<DateTime<Utc>> = changes.iter().map(|c| c.changed_at).collect();
            super::cached::execute_cached(
                client,
                    "INSERT INTO bulk_submission_changes
                     (tenant_id, submitter, submission_id, change_id, manifest_id, change_type, resource_type, resource_id, previous_version, new_version, previous_content, changed_at)
                     SELECT $1, $2, $3, *
                     FROM UNNEST(
                         $4::text[], $5::text[], $6::text[], $7::text[],
                         $8::text[], $9::text[], $10::text[], $11::jsonb[],
                         $12::timestamptz[]
                     )",
                    &[
                        &tenant_id,
                        &submission_id.submitter.as_str(),
                        &submission_id.submission_id.as_str(),
                        &change_ids,
                        &change_manifest_ids,
                        &change_types,
                        &change_resource_types,
                        &change_resource_ids,
                        &previous_versions,
                        &new_versions,
                        &previous_contents,
                        &changed_at,
                    ],
                )
                .await
        };

        let receipts: Vec<&BulkEntryResult> = match receipt_mode {
            BulkSubmitReceiptMode::All => results.iter().collect(),
            BulkSubmitReceiptMode::ErrorsOnly => results
                .iter()
                .filter(|r| !r.is_success() || r.operation_outcome.is_some())
                .collect(),
        };
        let stale_error_lines: Vec<i32> = if receipt_mode == BulkSubmitReceiptMode::ErrorsOnly {
            let clean_file = {
                let guard = self
                    .clean_errors_only_files
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                guard.contains(&(
                    tenant_id.clone(),
                    submission_id.submitter.clone(),
                    submission_id.submission_id.clone(),
                    manifest_id.to_string(),
                    file_url.to_string(),
                ))
            };
            if clean_file {
                Vec::new()
            } else {
                results
                    .iter()
                    .filter(|r| r.is_success() && r.operation_outcome.is_none())
                    .map(|r| r.line_number as i32)
                    .collect()
            }
        } else {
            Vec::new()
        };

        let line_numbers: Vec<i32> = receipts.iter().map(|r| r.line_number as i32).collect();
        let result_types: Vec<String> = receipts.iter().map(|r| r.resource_type.clone()).collect();
        let resource_ids: Vec<Option<String>> =
            receipts.iter().map(|r| r.resource_id.clone()).collect();
        let created: Vec<bool> = receipts.iter().map(|r| r.created).collect();
        let outcome_codes: Vec<String> = receipts.iter().map(|r| r.outcome.to_string()).collect();
        let outcome_json: Vec<Option<Value>> = receipts
            .iter()
            .map(|r| r.operation_outcome.clone())
            .collect();
        let receipt_params: [&(dyn tokio_postgres::types::ToSql + Sync); 11] = [
            &tenant_id,
            &submission_id.submitter.as_str(),
            &submission_id.submission_id.as_str(),
            &manifest_id,
            &file_url,
            &line_numbers,
            &result_types,
            &resource_ids,
            &created,
            &outcome_codes,
            &outcome_json,
        ];
        let store_receipt = async {
            if !stale_error_lines.is_empty() {
                super::cached::execute_cached(
                    client,
                    "DELETE FROM bulk_entry_results
                     WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3
                       AND manifest_id = $4 AND file_url = $5
                       AND line_number = ANY($6::integer[])",
                    &[
                        &tenant_id,
                        &submission_id.submitter.as_str(),
                        &submission_id.submission_id.as_str(),
                        &manifest_id,
                        &file_url,
                        &stale_error_lines,
                    ],
                )
                .await?;
            }
            if receipts.is_empty() {
                return Ok(0);
            }
            super::cached::execute_cached(
                client,
                // Upsert: the worker re-fetches a whole file after a transient
                // failure, and the retry must overwrite its own earlier rows
                // instead of colliding with them (#457).
                "WITH receipt_rows AS (
                     SELECT $5::text AS file_url, rows.*
                     FROM UNNEST(
                         $6::integer[], $7::text[], $8::text[], $9::boolean[],
                         $10::text[], $11::jsonb[]
                     ) WITH ORDINALITY AS rows(
                         line_number, resource_type, resource_id, created,
                         outcome, operation_outcome, ordinal
                     )
                 ), latest_receipts AS (
                     SELECT DISTINCT ON (file_url, line_number)
                         file_url, line_number, resource_type, resource_id,
                         created, outcome, operation_outcome
                     FROM receipt_rows
                     ORDER BY file_url, line_number, ordinal DESC
                 )
                 INSERT INTO bulk_entry_results
                 (tenant_id, submitter, submission_id, manifest_id, file_url, line_number, resource_type, resource_id, created, outcome, operation_outcome)
                 SELECT $1, $2, $3, $4, file_url, line_number, resource_type,
                        resource_id, created, outcome, operation_outcome
                 FROM latest_receipts
                 ON CONFLICT (tenant_id, submitter, submission_id, manifest_id, file_url, line_number)
                 DO UPDATE SET resource_type = EXCLUDED.resource_type,
                               resource_id = EXCLUDED.resource_id,
                               created = EXCLUDED.created,
                               outcome = EXCLUDED.outcome,
                               operation_outcome = EXCLUDED.operation_outcome",
                &receipt_params,
            )
            .await
        };
        let (change_res, receipt_res) = futures::future::join(record_change, store_receipt).await;
        change_res.map_err(|e| internal_error(format!("Failed to record change: {}", e)))?;
        receipt_res.map_err(|e| internal_error(format!("Failed to store entry result: {}", e)))?;

        Ok(())
    }
}

struct CleanErrorsOnlyFileGuard {
    files: super::backend::CleanErrorsOnlyFiles,
    key: super::backend::CleanErrorsOnlyFileKey,
}

impl Drop for CleanErrorsOnlyFileGuard {
    fn drop(&mut self) {
        let mut guard = self.files.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&self.key);
    }
}

#[async_trait]
impl StreamingBulkSubmitProvider for PostgresBackend {
    async fn process_ndjson_stream(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_id: &str,
        resource_type: &str,
        reader: Box<dyn AsyncBufRead + Send + Unpin>,
        options: &BulkProcessingOptions,
    ) -> StorageResult<StreamProcessingResult> {
        let _clean_guard = if options.receipt_mode == BulkSubmitReceiptMode::ErrorsOnly
            && let Some(file_url) = options.file_url.as_deref()
        {
            let tenant_id = tenant.tenant_id().as_str();
            let client = self.get_client().await?;
            let has_prior_errors: bool = client
                .query_one(
                    "SELECT EXISTS (
                         SELECT 1 FROM bulk_entry_results
                         WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3
                           AND manifest_id = $4 AND file_url = $5
                           AND outcome <> 'success'
                         LIMIT 1
                     )",
                    &[
                        &tenant_id,
                        &submission_id.submitter.as_str(),
                        &submission_id.submission_id.as_str(),
                        &manifest_id,
                        &file_url,
                    ],
                )
                .await
                .map_err(|e| {
                    internal_error(format!("Failed to probe prior error receipts: {}", e))
                })?
                .get(0);
            if !has_prior_errors {
                let key = (
                    tenant_id.to_string(),
                    submission_id.submitter.clone(),
                    submission_id.submission_id.clone(),
                    manifest_id.to_string(),
                    file_url.to_string(),
                );
                {
                    let mut guard = self
                        .clean_errors_only_files
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    guard.insert(key.clone());
                }
                Some(CleanErrorsOnlyFileGuard {
                    files: self.clean_errors_only_files.clone(),
                    key,
                })
            } else {
                None
            }
        } else {
            None
        };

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
impl BulkSubmitRollbackProvider for PostgresBackend {
    async fn record_change(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        change: &SubmissionChange,
    ) -> StorageResult<()> {
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();

        let previous_content_json: Option<Value> = change.previous_content.clone();

        client
            .execute(
                "INSERT INTO bulk_submission_changes
                 (tenant_id, submitter, submission_id, change_id, manifest_id, change_type, resource_type, resource_id, previous_version, new_version, previous_content, changed_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
                &[
                    &tenant_id,
                    &submission_id.submitter.as_str(),
                    &submission_id.submission_id.as_str(),
                    &change.change_id.as_str(),
                    &change.manifest_id.as_str(),
                    &change.change_type.to_string().as_str(),
                    &change.resource_type.as_str(),
                    &change.resource_id.as_str(),
                    &change.previous_version,
                    &change.new_version.as_str(),
                    &previous_content_json,
                    &change.changed_at,
                ],
            )
            .await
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
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();

        self.require_recorded_changes(&client, tenant_id, submission_id)
            .await?;

        let sql = format!(
            "SELECT c.change_id, c.manifest_id, c.change_type, c.resource_type, c.resource_id, c.previous_version, c.new_version, c.previous_content, c.changed_at
             FROM bulk_submission_changes c
             INNER JOIN bulk_submissions s
               ON s.tenant_id = c.tenant_id
              AND s.submitter = c.submitter
              AND s.submission_id = c.submission_id
             WHERE c.tenant_id = $1 AND c.submitter = $2 AND c.submission_id = $3
               AND s.status <> 'purging'
             ORDER BY c.changed_at DESC
             LIMIT {} OFFSET {}",
            limit, offset
        );

        let rows = client
            .query(
                &sql,
                &[
                    &tenant_id,
                    &submission_id.submitter.as_str(),
                    &submission_id.submission_id.as_str(),
                ],
            )
            .await
            .map_err(|e| internal_error(format!("Failed to query changes: {}", e)))?;

        let changes: Vec<SubmissionChange> = rows
            .iter()
            .map(|row| {
                let change_id: String = row.get(0);
                let manifest_id: String = row.get(1);
                let change_type_str: String = row.get(2);
                let resource_type: String = row.get(3);
                let resource_id: String = row.get(4);
                let previous_version: Option<String> = row.get(5);
                let new_version: String = row.get(6);
                let previous_content: Option<Value> = row.get(7);
                let changed_at: chrono::DateTime<Utc> = row.get(8);

                let change_type: ChangeType = change_type_str.parse().unwrap_or(ChangeType::Create);

                SubmissionChange {
                    change_id,
                    manifest_id,
                    change_type,
                    resource_type,
                    resource_id,
                    previous_version,
                    new_version,
                    previous_content,
                    changed_at,
                }
            })
            .collect();

        Ok(changes)
    }

    async fn rollback_change(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        change: &SubmissionChange,
    ) -> StorageResult<bool> {
        {
            let client = self.get_client().await?;
            let tenant_id = tenant.tenant_id().as_str();
            if self.untracked_changes_table_ready.load(Ordering::Acquire) {
                let row = client
                    .query_one(
                        "SELECT
                             EXISTS (
                                 SELECT 1 FROM bulk_submissions
                                 WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3
                                   AND status <> 'purging'
                             ),
                             EXISTS (
                                 SELECT 1 FROM bulk_submissions_untracked_changes
                                 WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3
                             )",
                        &[
                            &tenant_id,
                            &submission_id.submitter.as_str(),
                            &submission_id.submission_id.as_str(),
                        ],
                    )
                    .await
                    .map_err(|e| {
                        internal_error(format!("Failed to check submission rollback state: {e}"))
                    })?;
                let visible: bool = row.get(0);
                let untracked: bool = row.get(1);
                if !visible {
                    return Err(StorageError::BulkSubmit(
                        BulkSubmitError::SubmissionNotFound {
                            submitter: submission_id.submitter.clone(),
                            submission_id: submission_id.submission_id.clone(),
                        },
                    ));
                }
                if untracked {
                    return Err(untracked_changes_error(submission_id));
                }
            } else {
                let row = client
                    .query_one(
                        "SELECT
                             EXISTS (
                                 SELECT 1 FROM bulk_submissions
                                 WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3
                                   AND status <> 'purging'
                             ),
                             to_regclass('bulk_submissions_untracked_changes') IS NOT NULL",
                        &[
                            &tenant_id,
                            &submission_id.submitter.as_str(),
                            &submission_id.submission_id.as_str(),
                        ],
                    )
                    .await
                    .map_err(|e| {
                        internal_error(format!("Failed to check submission rollback state: {e}"))
                    })?;
                let visible: bool = row.get(0);
                let untracked_table_exists: bool = row.get(1);
                if untracked_table_exists {
                    self.untracked_changes_table_ready
                        .store(true, Ordering::Release);
                }
                if !visible {
                    return Err(StorageError::BulkSubmit(
                        BulkSubmitError::SubmissionNotFound {
                            submitter: submission_id.submitter.clone(),
                            submission_id: submission_id.submission_id.clone(),
                        },
                    ));
                }
                if untracked_table_exists {
                    self.require_recorded_changes(&client, tenant_id, submission_id)
                        .await?;
                }
            }
        }
        match change.change_type {
            ChangeType::Create => {
                match self
                    .delete(tenant, &change.resource_type, &change.resource_id)
                    .await
                {
                    Ok(()) => Ok(true),
                    Err(StorageError::Resource(crate::error::ResourceError::NotFound {
                        ..
                    })) => Ok(true),
                    Err(e) => Err(e),
                }
            }
            ChangeType::Update => {
                if let Some(ref previous_content) = change.previous_content {
                    let current = self
                        .read(tenant, &change.resource_type, &change.resource_id)
                        .await?;
                    if let Some(current) = current {
                        self.update_verbatim(tenant, &current, previous_content.clone())
                            .await?;
                        Ok(true)
                    } else {
                        Ok(false)
                    }
                } else {
                    Ok(false)
                }
            }
        }
    }
}

/// First key of the two-part `pg_advisory_xact_lock` that
/// [`SubmitClaimStrategy::claim_next_manifest`] holds while it picks a
/// manifest. The two-int4 form is its own lock space, shared with the
/// namespaces in `lock_protocol` and `user_settings`; this value is none of
/// theirs. Arbitrary, but it must stay the same across releases so that old and
/// new servers in a rolling deploy exclude each other.
const SUBMIT_CLAIM_LOCK_NAMESPACE: i32 = 0x4846_534D; // "HFSM" (HFS Submit Manifest)

#[async_trait]
impl SubmitClaimStrategy for PostgresBackend {
    async fn claim_next_manifest(
        &self,
        worker_id: &WorkerId,
        lease_duration: StdDuration,
    ) -> StorageResult<Option<ManifestLease>> {
        let mut client = self.get_client().await?;
        let txn = client
            .transaction()
            .await
            .map_err(|e| internal_error(format!("Failed to begin claim txn: {}", e)))?;

        // One claim at a time, across every worker and every server on this
        // database. Idle workers poll on the same cadence, so without this
        // several claims run at the same instant, each in a snapshot that
        // predates the others' leases: all of them see the same tenant as
        // idle and take its manifests, leaving the other tenants queued. The
        // lock ends with this transaction, a few statements below.
        txn.execute(
            "SELECT pg_advisory_xact_lock($1, 0)",
            &[&SUBMIT_CLAIM_LOCK_NAMESPACE],
        )
        .await
        .map_err(|e| internal_error(format!("Failed to lock the claim queue: {}", e)))?;
        // Read after the lock: a lease another worker took while this one
        // waited must count as live below.
        let now = Utc::now();
        let lease_expiry = now
            + chrono::Duration::from_std(lease_duration)
                .unwrap_or_else(|_| chrono::Duration::seconds(60));

        // Two passes over the same candidates. The first takes the oldest
        // manifest of a tenant that holds no live lease, so one tenant's slow
        // origins cannot take every worker while another tenant's manifests
        // queue; the second, reached only when every waiting tenant already
        // has work in flight, is plain arrival order. Two `LIMIT 1` queries
        // rather than one `ORDER BY <tenant is busy>, added_at`: sorting on
        // the computed key measured 138 ms against 100,000 queued manifests,
        // each of these 20-26 ms.
        const CANDIDATES: &str =
            "SELECT m.tenant_id, m.submitter, m.submission_id, m.manifest_id, m.fencing_token,
                    m.attempts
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
                    OR (m.status = 'processing' AND m.lease_expiry < $1))";
        const TENANT_IS_IDLE: &str = "AND NOT EXISTS (SELECT 1 FROM bulk_manifests p
                             WHERE p.tenant_id = m.tenant_id
                               AND p.status = 'processing'
                               AND p.lease_expiry >= $1)";
        const OLDEST: &str = "ORDER BY m.added_at LIMIT 1 FOR UPDATE OF m SKIP LOCKED";

        let mut rows = txn
            .query(&format!("{CANDIDATES} {TENANT_IS_IDLE} {OLDEST}"), &[&now])
            .await
            .map_err(|e| internal_error(format!("Failed to select claimable manifest: {}", e)))?;
        if rows.is_empty() {
            rows = txn
                .query(&format!("{CANDIDATES} {OLDEST}"), &[&now])
                .await
                .map_err(|e| {
                    internal_error(format!("Failed to select claimable manifest: {}", e))
                })?;
        }

        let Some(row) = rows.first() else {
            txn.commit()
                .await
                .map_err(|e| internal_error(format!("Failed to commit claim txn: {}", e)))?;
            return Ok(None);
        };
        let tenant_id: String = row.get(0);
        let submitter: String = row.get(1);
        let submission_id: String = row.get(2);
        let manifest_id: String = row.get(3);
        let fencing_token: i64 = row.get(4);
        let attempts: i32 = row.get(5);
        let new_token = fencing_token + 1;
        let attempt = attempts.max(0).saturating_add(1);

        txn.execute(
            "UPDATE bulk_manifests
             SET status = 'processing', worker_id = $1, lease_expiry = $2, fencing_token = $3,
                 attempts = $8
             WHERE tenant_id = $4 AND submitter = $5 AND submission_id = $6 AND manifest_id = $7",
            &[
                &worker_id.as_str(),
                &lease_expiry,
                &new_token,
                &tenant_id,
                &submitter,
                &submission_id,
                &manifest_id,
                &attempt,
            ],
        )
        .await
        .map_err(|e| internal_error(format!("Failed to claim manifest: {}", e)))?;

        txn.commit()
            .await
            .map_err(|e| internal_error(format!("Failed to commit claim txn: {}", e)))?;

        Ok(Some(ManifestLease {
            tenant: TenantContext::new(TenantId::new(tenant_id), TenantPermissions::full_access()),
            submission_id: SubmissionId::new(submitter, submission_id),
            manifest_id,
            worker_id: worker_id.clone(),
            lease_expiry,
            lease_duration,
            fencing_token: new_token as u64,
            attempt: attempt as u32,
        }))
    }

    async fn heartbeat(&self, lease: &ManifestLease) -> Result<DateTime<Utc>, LeaseError> {
        let client = self.get_client().await.map_err(LeaseError::Storage)?;
        let new_expiry = lease.renewed_expiry();
        let affected = client
            .execute(
                "UPDATE bulk_manifests SET lease_expiry = $1
                 WHERE tenant_id = $2 AND submitter = $3 AND submission_id = $4
                   AND manifest_id = $5 AND status = 'processing'
                   AND worker_id = $6 AND fencing_token = $7",
                &[
                    &new_expiry,
                    &lease.tenant.tenant_id().as_str(),
                    &lease.submission_id.submitter,
                    &lease.submission_id.submission_id,
                    &lease.manifest_id,
                    &lease.worker_id.as_str(),
                    &(lease.fencing_token as i64),
                ],
            )
            .await
            .map_err(|e| LeaseError::Storage(internal_error(format!("heartbeat failed: {e}"))))?;
        if affected == 0 {
            Err(lease_lost(lease))
        } else {
            Ok(new_expiry)
        }
    }

    async fn release(&self, lease: ManifestLease) -> StorageResult<bool> {
        let client = self.get_client().await?;
        let released = client
            .execute(
                "UPDATE bulk_manifests
                 SET status = 'pending', worker_id = NULL, lease_expiry = NULL,
                     attempts = GREATEST(attempts - 1, 0)
                 WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3
                   AND manifest_id = $4 AND worker_id = $5 AND fencing_token = $6
                   AND status = 'processing'",
                &[
                    &lease.tenant.tenant_id().as_str(),
                    &lease.submission_id.submitter,
                    &lease.submission_id.submission_id,
                    &lease.manifest_id,
                    &lease.worker_id.as_str(),
                    &(lease.fencing_token as i64),
                ],
            )
            .await
            .map_err(|e| internal_error(format!("Failed to release manifest lease: {}", e)))?;
        Ok(released == 1)
    }
}

#[async_trait]
impl SubmitWorkerStorage for PostgresBackend {
    async fn begin_bulk_ingest(&self, estimated_resources: Option<u64>) -> StorageResult<bool> {
        self.begin_patient_export_index_defer_pg(estimated_resources)
            .await
    }

    async fn end_bulk_ingest(&self) -> StorageResult<()> {
        self.end_patient_export_index_defer_pg().await
    }

    /// #1125: the marker that says this manifest still owes a search-index
    /// rebuild, with the types it covers (#1283). It lives on the manifest
    /// row, so it survives a restart that loses the in-process job map.
    ///
    /// The same transaction drops a rebuild checkpoint that names the manifest:
    /// it may have been ingested again behind the checkpoint's cursor (#4342).
    async fn mark_manifest_index_pending(
        &self,
        lease: &ManifestLease,
        resource_types: &[String],
    ) -> StorageResult<()> {
        let mut client = self.guarded_client().await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| internal_error(format!("begin mark index pending: {e}")))?;
        mark_index_pending_in_tx(&tx, lease, resource_types).await?;
        tx.commit()
            .await
            .map_err(|e| internal_error(format!("commit mark index pending: {e}")))?;
        client.mark_settled();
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
        let client = self.get_client().await?;
        client
            .execute(
                "UPDATE bulk_manifests SET index_pending = FALSE, index_pending_types = '{}'
                 WHERE tenant_id = $1 AND manifest_id = $2 AND index_pending",
                &[&tenant.tenant_id().as_str(), &manifest_id],
            )
            .await
            .map_err(|e| internal_error(format!("clear index pending: {e}")))?;
        Ok(())
    }

    async fn list_manifests_awaiting_reindex(
        &self,
        limit: u32,
    ) -> StorageResult<Vec<PendingReindex>> {
        let client = self.get_client().await?;
        let rows = client
            .query(
                "SELECT tenant_id, submitter, submission_id, manifest_id, index_pending_types, added_at
                 FROM bulk_manifests
                 WHERE index_pending ORDER BY added_at LIMIT $1",
                &[&i64::from(limit)],
            )
            .await
            .map_err(|e| internal_error(format!("query pending reindex: {e}")))?;
        Ok(rows
            .iter()
            .map(|row| {
                let mut resource_types: Vec<String> = row.get(4);
                resource_types.sort();
                resource_types.dedup();
                PendingReindex {
                    tenant: TenantContext::new(
                        TenantId::new(row.get::<_, String>(0)),
                        TenantPermissions::full_access(),
                    ),
                    submission: SubmissionId::new(row.get::<_, String>(1), row.get::<_, String>(2)),
                    manifest_id: row.get(3),
                    resource_types,
                    added_at: row.get(5),
                }
            })
            .collect())
    }

    async fn load_reindex_checkpoint(
        &self,
        tenant: &TenantContext,
    ) -> StorageResult<Option<ReindexCheckpoint>> {
        let client = self.get_client().await?;
        let row = client
            .query_opt(
                "SELECT run_id, scope::text, progress FROM search_reindex_checkpoints
                 WHERE tenant_id = $1",
                &[&tenant.tenant_id().as_str()],
            )
            .await
            .map_err(|e| internal_error(format!("load reindex checkpoint: {e}")))?;
        Ok(row.and_then(|row| {
            ReindexCheckpoint::decode(row.get::<_, String>(0), row.get(1), row.get(2))
        }))
    }

    async fn begin_reindex_checkpoint(
        &self,
        tenant: &TenantContext,
        checkpoint: &ReindexCheckpoint,
        continues: Option<&str>,
    ) -> StorageResult<bool> {
        let scope = serde_json::to_value(&checkpoint.scope)?;
        let progress = ReindexCheckpoint::encode_progress(&checkpoint.progress)?;
        let client = self.get_client().await?;
        if let Some(previous) = continues {
            let taken = client
                .execute(
                    "UPDATE search_reindex_checkpoints
                     SET run_id = $2, scope = $3, progress = $4, updated_at = NOW()
                     WHERE tenant_id = $1 AND run_id = $5",
                    &[
                        &tenant.tenant_id().as_str(),
                        &checkpoint.run_id,
                        &scope,
                        &progress,
                        &previous,
                    ],
                )
                .await
                .map_err(|e| internal_error(format!("take reindex checkpoint over: {e}")))?;
            return Ok(taken == 1);
        }
        client
            .execute(
                "INSERT INTO search_reindex_checkpoints (tenant_id, run_id, scope, progress)
                 VALUES ($1, $2, $3, $4)
                 ON CONFLICT (tenant_id) DO UPDATE SET
                     run_id = EXCLUDED.run_id, scope = EXCLUDED.scope,
                     progress = EXCLUDED.progress, updated_at = NOW()",
                &[
                    &tenant.tenant_id().as_str(),
                    &checkpoint.run_id,
                    &scope,
                    &progress,
                ],
            )
            .await
            .map_err(|e| internal_error(format!("begin reindex checkpoint: {e}")))?;
        Ok(true)
    }

    async fn save_reindex_checkpoint(
        &self,
        tenant: &TenantContext,
        run_id: &str,
        progress: &CheckpointProgress,
    ) -> StorageResult<bool> {
        let progress = ReindexCheckpoint::encode_progress(progress)?;
        let client = self.get_client().await?;
        let saved = client
            .execute(
                "UPDATE search_reindex_checkpoints SET progress = $3, updated_at = NOW()
                 WHERE tenant_id = $1 AND run_id = $2",
                &[&tenant.tenant_id().as_str(), &run_id, &progress],
            )
            .await
            .map_err(|e| internal_error(format!("save reindex checkpoint: {e}")))?;
        Ok(saved == 1)
    }

    async fn clear_reindex_checkpoint(
        &self,
        tenant: &TenantContext,
        run_id: &str,
    ) -> StorageResult<()> {
        let client = self.get_client().await?;
        client
            .execute(
                "DELETE FROM search_reindex_checkpoints WHERE tenant_id = $1 AND run_id = $2",
                &[&tenant.tenant_id().as_str(), &run_id],
            )
            .await
            .map_err(|e| internal_error(format!("clear reindex checkpoint: {e}")))?;
        Ok(())
    }

    async fn clear_orphaned_reindex_checkpoints(&self) -> StorageResult<u64> {
        let client = self.get_client().await?;
        client
            .execute(
                "DELETE FROM search_reindex_checkpoints AS checkpoint
                 WHERE NOT EXISTS (
                     SELECT 1 FROM bulk_manifests AS manifest
                     WHERE manifest.tenant_id = checkpoint.tenant_id AND manifest.index_pending)",
                &[],
            )
            .await
            .map_err(|e| internal_error(format!("clear orphaned reindex checkpoints: {e}")))
    }

    async fn get_manifest_for_worker(
        &self,
        lease: &ManifestLease,
    ) -> Result<ManifestWorkerView, LeaseError> {
        let client = self.get_client().await.map_err(LeaseError::Storage)?;
        let rows = client
            .query(
                "SELECT manifest_url, fhir_base_url, output_format, file_request_headers,
                        oauth_metadata_urls, file_encryption_key, last_processed_line,
                        import_directives, submission_metadata,
                        (SELECT s.owner_subject FROM bulk_submissions s
                         WHERE s.tenant_id = bulk_manifests.tenant_id
                           AND s.submitter = bulk_manifests.submitter
                           AND s.submission_id = bulk_manifests.submission_id)
                FROM bulk_manifests
                WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3
                  AND manifest_id = $4 AND status = 'processing'
                  AND worker_id = $5 AND fencing_token = $6",
                &[
                    &lease.tenant.tenant_id().as_str(),
                    &lease.submission_id.submitter,
                    &lease.submission_id.submission_id,
                    &lease.manifest_id,
                    &lease.worker_id.as_str(),
                    &(lease.fencing_token as i64),
                ],
            )
            .await
            .map_err(|e| LeaseError::Storage(internal_error(format!("load manifest: {e}"))))?;
        let row = rows.first().ok_or_else(|| lease_lost(lease))?;

        let manifest_url: Option<String> = row.get(0);
        let fhir_base_url: Option<String> = row.get(1);
        let output_format: Option<String> = row.get(2);
        let headers_json: Option<String> = row.get(3);
        let oauth_json: Option<String> = row.get(4);
        let encryption_json: Option<String> = row.get(5);
        let last_processed_line: i64 = row.get(6);
        let import_json: Option<String> = row.get(7);
        let metadata_json: Option<String> = row.get(8);
        let owner_subject: Option<String> = row.get(9);

        // Sealed at rest (GHSA-g93p-8hm6-4f25); a value that does not open
        // fails the manifest rather than fetching without it.
        let secrets = bulk_submit_secrets::open_fetch_secrets(
            &fetch_secret_scope(&lease.tenant, &lease.submission_id, &lease.manifest_id),
            headers_json.as_deref(),
            encryption_json.as_deref(),
        );
        let oauth_metadata_urls: Vec<String> = oauth_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        let import_directives: Vec<(String, String)> = import_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        let metadata: Vec<(String, String)> = metadata_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        let fhir_version = fhir_version_from_output_format(output_format.as_deref());
        let progress: Vec<(String, u64, bool)> = client
            .query(
                "SELECT file_url, max_line, completed FROM bulk_manifest_file_progress
                 WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3
                   AND manifest_id = $4
                 ORDER BY file_url",
                &[
                    &lease.tenant.tenant_id().as_str(),
                    &lease.submission_id.submitter,
                    &lease.submission_id.submission_id,
                    &lease.manifest_id,
                ],
            )
            .await
            .map_err(|e| LeaseError::Storage(internal_error(format!("load file progress: {e}"))))?
            .iter()
            .map(|row| {
                (
                    row.get::<_, String>(0),
                    row.get::<_, i64>(1).max(0) as u64,
                    row.get::<_, bool>(2),
                )
            })
            .collect();
        let (completed_output_files, file_resume_lines) = split_file_progress(&progress);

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
            last_processed_line: last_processed_line.max(0) as u64,
            file_resume_lines,
            completed_output_files,
            fhir_version,
            owner_subject,
            fetch_secrets_error: secrets.error,
        })
    }

    async fn mark_manifest_processing(&self, lease: &ManifestLease) -> Result<(), LeaseError> {
        let client = self.get_client().await.map_err(LeaseError::Storage)?;
        // Promotion only, same as the per-batch stamp: an abort landing in the
        // window between the claim and this call already moved the manifest to
        // `'failed'`, and re-marking it `'processing'` would strand it there
        // with nobody able to claim it again (#968).
        let affected = client
            .execute(
                "UPDATE bulk_manifests SET status = 'processing'
                 WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3
                   AND manifest_id = $4 AND status = 'processing'
                   AND worker_id = $5 AND fencing_token = $6",
                &[
                    &lease.tenant.tenant_id().as_str(),
                    &lease.submission_id.submitter,
                    &lease.submission_id.submission_id,
                    &lease.manifest_id,
                    &lease.worker_id.as_str(),
                    &(lease.fencing_token as i64),
                ],
            )
            .await
            .map_err(|e| LeaseError::Storage(internal_error(format!("mark processing: {e}"))))?;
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
        let client = self.get_client().await.map_err(LeaseError::Storage)?;
        // Deltas, not absolutes: the ingestion engine's per-batch bookkeeping
        // accumulates into the same columns, so an absolute `SET` here would
        // stomp its writes and walk the counters backwards on resume (#969).
        let affected = client
            .execute(
                "UPDATE bulk_manifests
                 SET processed_entries = processed_entries + $1,
                     failed_entries = failed_entries + $2,
                     last_processed_line = last_processed_line + $3
                 WHERE tenant_id = $4 AND submitter = $5 AND submission_id = $6
                   AND manifest_id = $7 AND worker_id = $8 AND fencing_token = $9",
                &[
                    &(processed_delta as i32),
                    &(failed_delta as i32),
                    &(lines_delta as i64),
                    &lease.tenant.tenant_id().as_str(),
                    &lease.submission_id.submitter,
                    &lease.submission_id.submission_id,
                    &lease.manifest_id,
                    &lease.worker_id.as_str(),
                    &(lease.fencing_token as i64),
                ],
            )
            .await
            .map_err(|e| LeaseError::Storage(internal_error(format!("update progress: {e}"))))?;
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
        let client = self.get_client().await.map_err(LeaseError::Storage)?;
        let affected = client
            .execute(
                "UPDATE bulk_manifests
                 SET bytes_processed = GREATEST(bytes_processed, $1),
                     bytes_total = GREATEST(bytes_total, $2)
                 WHERE tenant_id = $3 AND submitter = $4 AND submission_id = $5
                   AND manifest_id = $6 AND worker_id = $7 AND fencing_token = $8",
                &[
                    &(bytes_processed as i64),
                    &(bytes_total as i64),
                    &lease.tenant.tenant_id().as_str(),
                    &lease.submission_id.submitter,
                    &lease.submission_id.submission_id,
                    &lease.manifest_id,
                    &lease.worker_id.as_str(),
                    &(lease.fencing_token as i64),
                ],
            )
            .await
            .map_err(|e| LeaseError::Storage(internal_error(format!("update bytes: {e}"))))?;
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
        let client = self.get_client().await.map_err(LeaseError::Storage)?;
        // A plain overwrite, not the monotonic GREATEST the byte counters use:
        // the phases advance and their file counters restart per phase, so the
        // last write from the lease holder is the truth.
        let affected = client
            .execute(
                "UPDATE bulk_manifests
                 SET phase = $1, files_done = $2, files_total = $3
                 WHERE tenant_id = $4 AND submitter = $5 AND submission_id = $6
                   AND manifest_id = $7 AND worker_id = $8 AND fencing_token = $9",
                &[
                    &phase.to_string(),
                    &(files_done as i64),
                    &(files_total as i64),
                    &lease.tenant.tenant_id().as_str(),
                    &lease.submission_id.submitter,
                    &lease.submission_id.submission_id,
                    &lease.manifest_id,
                    &lease.worker_id.as_str(),
                    &(lease.fencing_token as i64),
                ],
            )
            .await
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
        let client = self.get_client().await.map_err(LeaseError::Storage)?;
        // The fence is the SELECT from the leased manifest row: once the lease
        // has moved on it yields no row to insert, and nothing is written.
        let affected = client
            .execute(
                "INSERT INTO bulk_manifest_file_progress
                    (tenant_id, submitter, submission_id, manifest_id, file_url, completed)
                 SELECT $1, $2, $3, $4, $5, TRUE
                 FROM bulk_manifests
                 WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3
                   AND manifest_id = $4 AND worker_id = $6 AND fencing_token = $7
                 ON CONFLICT (tenant_id, submitter, submission_id, manifest_id, file_url)
                 DO UPDATE SET completed = TRUE",
                &[
                    &lease.tenant.tenant_id().as_str(),
                    &lease.submission_id.submitter,
                    &lease.submission_id.submission_id,
                    &lease.manifest_id,
                    &file_url,
                    &lease.worker_id.as_str(),
                    &(lease.fencing_token as i64),
                ],
            )
            .await
            .map_err(|e| {
                LeaseError::Storage(internal_error(format!("record completed file: {e}")))
            })?;
        if affected == 0 {
            return Err(lease_lost(lease));
        }
        client
            .execute(
                "UPDATE bulk_manifests SET attempts = 0
                 WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3
                   AND manifest_id = $4 AND worker_id = $5 AND fencing_token = $6",
                &[
                    &lease.tenant.tenant_id().as_str(),
                    &lease.submission_id.submitter,
                    &lease.submission_id.submission_id,
                    &lease.manifest_id,
                    &lease.worker_id.as_str(),
                    &(lease.fencing_token as i64),
                ],
            )
            .await
            .map_err(|e| {
                LeaseError::Storage(internal_error(format!("refund manifest attempts: {e}")))
            })?;
        Ok(())
    }

    async fn record_submit_file(
        &self,
        lease: &ManifestLease,
        file: &SubmitFileRecord,
    ) -> Result<(), LeaseError> {
        let mut client = self.get_client().await.map_err(LeaseError::Storage)?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| LeaseError::Storage(internal_error(format!("begin staging: {e}"))))?;
        let lease_token = i64::try_from(lease.fencing_token).map_err(|_| {
            LeaseError::Storage(internal_error(
                "lease fencing_token does not fit i64".to_string(),
            ))
        })?;
        let Some(state) = manifest_publication_state(&tx, lease).await? else {
            return Err(lease_lost(lease));
        };
        if state.status != "processing"
            || state.fencing_token != lease_token
            || state.worker_id.as_deref() != Some(lease.worker_id.as_str())
        {
            return Err(lease_lost(lease));
        }

        let canonical =
            canonical_publication_files(std::slice::from_ref(file)).map_err(LeaseError::Storage)?;
        validate_publication_records(state.manifest_url.as_deref(), &canonical)
            .map_err(LeaseError::Storage)?;
        let staged = read_manifest_generation_records(&tx, lease, lease_token).await?;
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
                return Err(LeaseError::Storage(publication_conflict(
                    "staged artifact identity has conflicting content",
                )));
            }
        } else {
            insert_publication_files(&tx, lease, lease_token, &canonical).await?;
        }
        tx.commit()
            .await
            .map_err(|e| LeaseError::Storage(internal_error(format!("commit staging: {e}"))))?;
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
        let client = self.get_client().await?;
        let fhir_base_url = fetch.fhir_base_url.map(|s| s.to_string());
        let output_format = fetch.output_format.map(|s| s.to_string());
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
        client
            .execute(
                "UPDATE bulk_manifests
                 SET fhir_base_url = $1, output_format = $2, file_request_headers = $3,
                     oauth_metadata_urls = $4, file_encryption_key = $5,
                     import_directives = $6, submission_metadata = $7
                 WHERE tenant_id = $8 AND submitter = $9 AND submission_id = $10
                   AND manifest_id = $11",
                &[
                    &fhir_base_url,
                    &output_format,
                    &headers_json,
                    &oauth_json,
                    &encryption_json,
                    &import_json,
                    &metadata_json,
                    &tenant.tenant_id().as_str(),
                    &id.submitter,
                    &id.submission_id,
                    &manifest_id,
                ],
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
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();
        let rows = client
            .query(
                "SELECT manifest_id FROM bulk_manifests
                 WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3
                   AND manifest_url = $4 AND status != 'replaced'",
                &[&tenant_id, &id.submitter, &id.submission_id, &manifest_url],
            )
            .await
            .map_err(|e| internal_error(format!("replace lookup: {e}")))?;
        let ids: Vec<String> = rows.iter().map(|r| r.get::<_, String>(0)).collect();
        client
            .execute(
                "UPDATE bulk_manifests SET status = 'replaced',
                     file_request_headers = NULL, file_encryption_key = NULL
                 WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3 AND manifest_url = $4",
                &[&tenant_id, &id.submitter, &id.submission_id, &manifest_url],
            )
            .await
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
        let client = self.get_client().await?;
        let owner = owner_subject.map(|s| s.to_string());
        client
            .execute(
                "UPDATE bulk_submissions
                 SET owner_subject = $1, request_url = $2, requires_access_token = $3
                 WHERE tenant_id = $4 AND submitter = $5 AND submission_id = $6",
                &[
                    &owner,
                    &request_url,
                    &requires_access_token,
                    &tenant.tenant_id().as_str(),
                    &id.submitter,
                    &id.submission_id,
                ],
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
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();
        let rows = client
            .query(
                "SELECT poll_token FROM bulk_submissions
                 WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3
                   AND status <> 'purging'",
                &[&tenant_id, &id.submitter, &id.submission_id],
            )
            .await
            .map_err(|e| internal_error(format!("read poll token: {e}")))?;
        if let Some(row) = rows.first() {
            let existing: Option<String> = row.get(0);
            if let Some(token) = existing {
                return Ok(token);
            }
        }
        // Two first calls can both read no token. `COALESCE` keeps the token
        // the first write stored, and `RETURNING` hands it to the second
        // caller too, so every caller returns the same status URL.
        let token = Uuid::new_v4().to_string();
        let stored = client
            .query(
                "UPDATE bulk_submissions SET poll_token = COALESCE(poll_token, $1)
                 WHERE tenant_id = $2 AND submitter = $3 AND submission_id = $4
                   AND status <> 'purging'
                 RETURNING poll_token",
                &[&token, &tenant_id, &id.submitter, &id.submission_id],
            )
            .await
            .map_err(|e| internal_error(format!("set poll token: {e}")))?;
        Ok(stored
            .first()
            .and_then(|row| row.get::<_, Option<String>>(0))
            .unwrap_or(token))
    }

    async fn list_expired_submissions(
        &self,
        now: DateTime<Utc>,
        ttl: StdDuration,
        limit: u32,
    ) -> StorageResult<Vec<crate::core::bulk_submit_worker::ExpiredSubmission>> {
        let client = self.get_client().await?;
        let cutoff = now
            - chrono::Duration::from_std(ttl).unwrap_or_else(|_| chrono::Duration::seconds(86400));
        // Aborted submissions, plus `complete` or `in-progress` ones with no
        // unfinished manifest. A submission with a `pending`/`processing`
        // manifest is live work even when `updated_at` is old (heartbeats do
        // not bump it), so it is never listed (#2280) -- `complete` included:
        // it only means no further manifests will come. Nor is one, aborted or
        // not, that still owes a search-index rebuild: its manifests are the
        // only record of that (#4342). Stale `'purging'` rows
        // left by an interrupted chunked purge (which keep their original
        // `updated_at`) are always included so a flag-off restart or mixed
        // deployment still recovers them cleanly.
        // Unknown statuses are excluded in SQL rather than after the LIMIT: a
        // row the sweep cannot act on would otherwise shorten every page and
        // stop it after one.
        let sql = "SELECT s.tenant_id, s.submitter, s.submission_id, s.status
                 FROM bulk_submissions s
                 WHERE s.updated_at < $1
                   AND (s.status IN ('aborted', 'purging')
                        OR (s.status IN ('complete', 'in-progress', 'in_progress')
                            AND NOT EXISTS (
                                SELECT 1 FROM bulk_manifests m
                                WHERE m.tenant_id = s.tenant_id
                                  AND m.submitter = s.submitter
                                  AND m.submission_id = s.submission_id
                                  AND m.status IN ('pending', 'processing'))))
                   AND (s.status = 'purging' OR NOT EXISTS (
                       SELECT 1 FROM bulk_manifests m
                       WHERE m.tenant_id = s.tenant_id
                         AND m.submitter = s.submitter
                         AND m.submission_id = s.submission_id
                         AND m.index_pending))
                 ORDER BY s.updated_at LIMIT $2";
        let rows = client
            .query(sql, &[&cutoff, &(limit as i64)])
            .await
            .map_err(|e| internal_error(format!("list expired: {e}")))?;
        rows.iter()
            .map(|r| {
                let tenant_id: String = r.get(0);
                let submitter: String = r.get(1);
                let submission_id: String = r.get(2);
                let status: String = r.get(3);
                let parsed_status = if status == "purging" {
                    SubmissionStatus::Aborted
                } else {
                    status
                        .parse()
                        .map_err(|e| internal_error(format!("list expired: {e}")))?
                };
                Ok(crate::core::bulk_submit_worker::ExpiredSubmission {
                    tenant: TenantContext::new(
                        TenantId::new(tenant_id),
                        TenantPermissions::full_access(),
                    ),
                    id: SubmissionId::new(submitter, submission_id),
                    status: parsed_status,
                })
            })
            .collect()
    }

    async fn purge_submission(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
        cutoff: DateTime<Utc>,
    ) -> StorageResult<bool> {
        if self.bulk_submit_chunked_purge {
            return self
                .purge_submission_with_chunk_size(tenant, id, cutoff, PURGE_SUBMISSION_CHUNK_SIZE)
                .await;
        }
        let deleted = {
            let client = self.get_client().await?;
            // One conditional DELETE re-checks "still terminal and idle" atomically
            // (a complete submission with a manifest still being ingested is not
            // idle, nor is any that owes a search-index rebuild); manifests, entry receipts, changes, per-file progress and
            // submit files go with it through ON DELETE CASCADE.
            client
                .execute(
                    "DELETE FROM bulk_submissions
                     WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3
                       AND status IN ('complete', 'aborted') AND updated_at < $4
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
                             AND m.index_pending)",
                    &[
                        &tenant.tenant_id().as_str(),
                        &id.submitter.as_str(),
                        &id.submission_id.as_str(),
                        &cutoff,
                    ],
                )
                .await
                .map_err(|e| internal_error(format!("purge submission: {e}")))?
        };
        if deleted > 0 {
            return Ok(true);
        }
        // Recover stale `'purging'` rows left by an earlier chunked purge even
        // when `HFS_BULK_SUBMIT_CHUNKED_PURGE` is currently disabled.
        self.purge_submission_with_chunk_size(tenant, id, cutoff, PURGE_SUBMISSION_CHUNK_SIZE)
            .await
    }

    async fn resolve_poll_token(&self, token: &str) -> StorageResult<Option<PollTokenTarget>> {
        let client = self.get_client().await?;
        let rows = client
            .query(
                "SELECT tenant_id, submitter, submission_id, owner_subject
                 FROM bulk_submissions WHERE poll_token = $1 AND status <> 'purging'",
                &[&token],
            )
            .await
            .map_err(|e| internal_error(format!("resolve poll token: {e}")))?;
        Ok(rows.first().map(|row| {
            let tenant_id: String = row.get(0);
            let submitter: String = row.get(1);
            let submission_id: String = row.get(2);
            let owner_subject: Option<String> = row.get(3);
            PollTokenTarget {
                tenant: TenantContext::new(
                    TenantId::new(tenant_id),
                    TenantPermissions::full_access(),
                ),
                submission_id: SubmissionId::new(submitter, submission_id),
                owner_subject,
            }
        }))
    }

    async fn clear_poll_token(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<()> {
        let client = self.get_client().await?;
        client
            .execute(
                "UPDATE bulk_submissions SET poll_token = NULL
                 WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3",
                &[
                    &tenant.tenant_id().as_str(),
                    &id.submitter,
                    &id.submission_id,
                ],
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
        let client = self.get_client().await?;
        let rows = client
            .query(
                "SELECT f.manifest_url, f.file_type, f.resource_type, f.part_index,
                        f.fencing_token,
                        file_path, line_count, byte_count, count_severity,
                        f.manifest_id, m.publication_worker_id
                 FROM bulk_submit_files AS f
                 INNER JOIN bulk_manifests AS m
                   ON m.tenant_id = f.tenant_id
                      AND m.submitter = f.submitter
                      AND m.submission_id = f.submission_id
                      AND m.manifest_id = f.manifest_id
                      AND m.published_token = f.fencing_token
                 WHERE f.manifest_id IS NOT NULL
                   AND f.tenant_id = $1
                   AND f.submitter = $2
                   AND f.submission_id = $3
                   AND f.publication_excluded_reason IS NULL
                   AND m.published_token IS NOT NULL
                   AND m.publication_status IN ('completed', 'failed')
                 ORDER BY f.id",
                &[
                    &tenant.tenant_id().as_str(),
                    &id.submitter,
                    &id.submission_id,
                ],
            )
            .await
            .map_err(|e| internal_error(format!("list submit files: {e}")))?;
        rows.iter()
            .map(|row| {
                let manifest_url: Option<String> = row.get(0);
                let file_type: String = row.get(1);
                let resource_type: Option<String> = row.get(2);
                let part_index: i32 = row.get(3);
                let fencing_token: i64 = row.get(4);
                let file_path: String = row.get(5);
                let line_count: i64 = row.get(6);
                let byte_count: i64 = row.get(7);
                let count_severity: Option<String> = row.get(8);
                let manifest_id: Option<String> = row.get(9);
                let publication_worker_id: Option<String> = row.get(10);
                publication_row_from_parts(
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
                )
            })
            .collect::<StorageResult<Vec<_>>>()
    }

    async fn delete_submission_artifacts(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<()> {
        let mut client = self.get_client().await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| internal_error(format!("begin artifact cleanup: {e}")))?;
        tx.query(
            "SELECT manifest_id FROM bulk_manifests
             WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3
             ORDER BY added_at, manifest_id
             FOR UPDATE",
            &[
                &tenant.tenant_id().as_str(),
                &id.submitter,
                &id.submission_id,
            ],
        )
        .await
        .map_err(|e| internal_error(format!("lock manifest rows: {e}")))?;
        tx.execute(
            "DELETE FROM bulk_submit_files
                 WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3",
            &[
                &tenant.tenant_id().as_str(),
                &id.submitter,
                &id.submission_id,
            ],
        )
        .await
        .map_err(|e| internal_error(format!("delete artifacts: {e}")))?;
        tx.execute(
            "UPDATE bulk_manifests
                 SET published_token = NULL, publication_status = NULL,
                     publication_error_message = NULL, publication_worker_id = NULL
                 WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3",
            &[
                &tenant.tenant_id().as_str(),
                &id.submitter,
                &id.submission_id,
            ],
        )
        .await
        .map_err(|e| internal_error(format!("clear publication markers: {e}")))?;
        tx.commit()
            .await
            .map_err(|e| internal_error(format!("commit artifact cleanup: {e}")))?;
        Ok(())
    }

    async fn count_active_submissions(&self, tenant: &TenantContext) -> StorageResult<u64> {
        // Two terms. The first is the open submissions that hold a place:
        // no manifests yet, or one still pending or processing. The second is
        // the `complete` submissions with a manifest still pending or
        // processing; it starts from those manifests, not from the
        // submissions, so that completed submissions kept until the TTL sweep
        // are not each looked up on every kick-off.
        let client = self.get_client().await?;
        let row = client
            .query_one(
                "SELECT
                  (SELECT COUNT(*) FROM bulk_submissions s
                   WHERE s.tenant_id = $1 AND s.status = 'in-progress'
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
                       WHERE m.tenant_id = $1 AND m.status IN ('pending', 'processing')
                         AND s.tenant_id = m.tenant_id
                         AND s.submitter = m.submitter
                         AND s.submission_id = m.submission_id
                         AND s.status = 'complete') AS queued_on_complete)",
                &[&tenant.tenant_id().as_str()],
            )
            .await
            .map_err(|e| internal_error(format!("count active submissions: {e}")))?;
        let count: i64 = row.get(0);
        Ok(count.max(0) as u64)
    }

    async fn count_active_submissions_all_tenants(&self) -> StorageResult<u64> {
        let client = self.get_client().await?;
        let row = client
            .query_one(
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
                &[],
            )
            .await
            .map_err(|e| internal_error(format!("count active submissions: {e}")))?;
        let count: i64 = row.get(0);
        Ok(count.max(0) as u64)
    }

    async fn ensure_transaction_time(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<DateTime<Utc>> {
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();
        let rows = client
            .query(
                "SELECT transaction_time FROM bulk_submissions
                 WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3",
                &[&tenant_id, &id.submitter, &id.submission_id],
            )
            .await
            .map_err(|e| internal_error(format!("read transaction_time: {e}")))?;
        if let Some(row) = rows.first() {
            let existing: Option<DateTime<Utc>> = row.get(0);
            if let Some(dt) = existing {
                return Ok(dt);
            }
        }
        let now = Utc::now();
        client
            .execute(
                "UPDATE bulk_submissions SET transaction_time = $1
                 WHERE tenant_id = $2 AND submitter = $3 AND submission_id = $4",
                &[&now, &tenant_id, &id.submitter, &id.submission_id],
            )
            .await
            .map_err(|e| internal_error(format!("set transaction_time: {e}")))?;
        Ok(now)
    }
}

impl PostgresBackend {
    /// Lazily creates `bulk_submissions_untracked_changes` once per process
    /// when a batch opts into `HFS_BULK_SUBMIT_RECORD_CHANGES=false`. Never
    /// called on the default (`record_changes=true`) path, leaving
    /// `schema_version` unchanged.
    async fn ensure_untracked_changes_table(&self) -> StorageResult<()> {
        let _ddl_guard = self.untracked_changes_ddl_lock.lock().await;
        if self.untracked_changes_table_ready.load(Ordering::Acquire) {
            return Ok(());
        }

        for attempt in 1..=UNTRACKED_CHANGES_DDL_ATTEMPTS {
            let mut client = self.get_client().await?;
            let ddl_res: Result<(), tokio_postgres::Error> = async {
                let tx = client.transaction().await?;
                tx.batch_execute(&format!(
                    "SET LOCAL lock_timeout = '{UNTRACKED_CHANGES_DDL_LOCK_TIMEOUT_MS}ms'"
                ))
                .await?;
                tx.batch_execute(
                    "CREATE TABLE IF NOT EXISTS bulk_submissions_untracked_changes (
                         tenant_id TEXT NOT NULL,
                         submitter TEXT NOT NULL,
                         submission_id TEXT NOT NULL,
                         PRIMARY KEY (tenant_id, submitter, submission_id),
                         FOREIGN KEY (tenant_id, submitter, submission_id)
                             REFERENCES bulk_submissions(tenant_id, submitter, submission_id)
                             ON DELETE CASCADE
                     )",
                )
                .await?;
                tx.commit().await
            }
            .await;

            match ddl_res {
                Ok(()) => {
                    self.untracked_changes_table_ready
                        .store(true, Ordering::Release);
                    return Ok(());
                }
                Err(err)
                    if attempt < UNTRACKED_CHANGES_DDL_ATTEMPTS
                        && matches!(
                            err.code(),
                            Some(
                                &tokio_postgres::error::SqlState::LOCK_NOT_AVAILABLE
                                    | &tokio_postgres::error::SqlState::QUERY_CANCELED
                                    | &tokio_postgres::error::SqlState::UNIQUE_VIOLATION
                                    | &tokio_postgres::error::SqlState::DUPLICATE_TABLE
                            )
                        ) =>
                {
                    tracing::warn!(
                        attempt,
                        %err,
                        "retrying lazy creation of bulk_submissions_untracked_changes"
                    );
                    tokio::time::sleep(StdDuration::from_millis(200)).await;
                }
                Err(err) => {
                    return Err(internal_error(format!(
                        "Failed to ensure bulk_submissions_untracked_changes table: {err}"
                    )));
                }
            }
        }
        unreachable!("UNTRACKED_CHANGES_DDL_ATTEMPTS >= 1")
    }

    async fn require_recorded_changes(
        &self,
        client: &deadpool_postgres::Client,
        tenant_id: &str,
        submission_id: &SubmissionId,
    ) -> StorageResult<()> {
        if !self.untracked_changes_table_ready.load(Ordering::Acquire) {
            let exists: bool = client
                .query_one(
                    "SELECT to_regclass('bulk_submissions_untracked_changes') IS NOT NULL",
                    &[],
                )
                .await
                .map_err(|e| {
                    internal_error(format!(
                        "Failed to inspect bulk_submissions_untracked_changes: {e}"
                    ))
                })?
                .get(0);
            if !exists {
                return Ok(());
            }
            self.untracked_changes_table_ready
                .store(true, Ordering::Release);
        }
        let untracked: bool = client
            .query_one(
                "SELECT EXISTS (
                     SELECT 1
                     FROM bulk_submissions_untracked_changes u
                     INNER JOIN bulk_submissions s
                       ON s.tenant_id = u.tenant_id
                      AND s.submitter = u.submitter
                      AND s.submission_id = u.submission_id
                     WHERE u.tenant_id = $1 AND u.submitter = $2 AND u.submission_id = $3
                       AND s.status <> 'purging'
                 )",
                &[
                    &tenant_id,
                    &submission_id.submitter.as_str(),
                    &submission_id.submission_id.as_str(),
                ],
            )
            .await
            .map_err(|e| {
                internal_error(format!("Failed to check submission change recording: {e}"))
            })?
            .get(0);
        if untracked {
            return Err(untracked_changes_error(submission_id));
        }
        Ok(())
    }

    /// Marks an expired terminal submission `'purging'` (hiding it from
    /// status, change-log, rollback, and poll-token readers and clearing its
    /// `poll_token`), removes its large child tables
    /// (`bulk_submission_changes`, `bulk_entry_results`) in bounded
    /// `chunk_size`-row auto-committed transactions serialized per chunk by a
    /// 56-bit tagged transaction-scoped `pg_try_advisory_xact_lock` with yields
    /// between chunks, and finally deletes the parent `bulk_submissions` row.
    ///
    /// Claiming `'purging'` and deleting the parent row also use
    /// `FOR UPDATE SKIP LOCKED` on `bulk_submissions` so an uncommitted child
    /// `INSERT` holding `FOR KEY SHARE` causes an immediate non-blocking skip
    /// rather than stalling the sweeper, while child chunks hold no row lock
    /// on `bulk_submissions` so concurrent `clear_poll_token` calls never
    /// block. Each child deletion rechecks that the parent row is still
    /// `'purging'` in its own snapshot so a delayed purger cannot touch a live
    /// replacement reusing the same key, and holds no session lock across
    /// transactions. The keyset cursor trails by one chunk so each chunk marks
    /// the immediately preceding chunk's dead index entries `LP_DEAD` before
    /// deleting the next `chunk_size` live rows, then stops once a chunk
    /// selects fewer than `chunk_size` rows and deletes every selected row,
    /// followed by a single bounded `LIMIT 1` pass over that last chunk's
    /// range. If a concurrent `UPDATE` (such as resource purge clearing
    /// `previous_content`) moves a selected `ctid` or a peer deletes a row
    /// first (`deleted < selected`), the chunk retries from the same cursor
    /// rather than terminating early. Rows concurrently inserted behind an
    /// already-advanced cursor (for example by a direct SQL writer or zombie
    /// ingest) are still removed by the final parent `ON DELETE CASCADE` with
    /// no orphans. If interrupted midway or skipped due to lock contention,
    /// the row remains eligible for `list_expired_submissions` and a later
    /// sweep finishes cleanly (even when `HFS_BULK_SUBMIT_CHUNKED_PURGE` is
    /// disabled) without losing work.
    #[doc(hidden)]
    pub async fn purge_submission_with_chunk_size(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
        cutoff: DateTime<Utc>,
        chunk_size: i64,
    ) -> StorageResult<bool> {
        // 56-bit FNV-1a-64 hash tagged with top byte 0x50 ('P' for Purge),
        // disjoint from 0x48-prefixed 64-bit schema/identity locks and from
        // all two-argument (int4, int4) advisory locks.
        fn purge_lock_key(tenant_id: &str, submitter: &str, submission_id: &str) -> i64 {
            let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
            for part in [
                tenant_id.as_bytes(),
                submitter.as_bytes(),
                submission_id.as_bytes(),
            ] {
                for &b in part {
                    hash ^= u64::from(b);
                    hash = hash.wrapping_mul(0x0100_0000_01b3);
                }
                hash ^= 0xff;
                hash = hash.wrapping_mul(0x0100_0000_01b3);
            }
            ((0x50u64 << 56) | (hash & 0x00ff_ffff_ffff_ffff)) as i64
        }

        let tenant_id = tenant.tenant_id().as_str();
        let chunk_size = chunk_size.max(1);
        let lock_key = purge_lock_key(tenant_id, &id.submitter, &id.submission_id);

        {
            let client = self.get_client().await?;
            let row = query_one_cached(
                &client,
                "WITH gate AS MATERIALIZED (
                     SELECT pg_try_advisory_xact_lock($1) AS acquired
                 ),
                 target AS (
                     SELECT ctid
                     FROM bulk_submissions
                     WHERE (SELECT acquired FROM gate)
                       AND tenant_id = $2 AND submitter = $3 AND submission_id = $4
                       AND ((status IN ('complete', 'aborted') AND updated_at < $5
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
                                   AND m.index_pending))
                            OR status = 'purging')
                     FOR UPDATE SKIP LOCKED
                 ),
                 claimed AS (
                     UPDATE bulk_submissions
                     SET status = 'purging', poll_token = NULL
                     WHERE ctid IN (SELECT ctid FROM target)
                     RETURNING 1
                 )
                 SELECT (SELECT acquired FROM gate),
                        (SELECT COUNT(*)::BIGINT FROM claimed)",
                &[
                    &lock_key,
                    &tenant_id,
                    &id.submitter.as_str(),
                    &id.submission_id.as_str(),
                    &cutoff,
                ],
            )
            .await
            .map_err(|e| internal_error(format!("mark submission purging: {e}")))?;
            let acquired: bool = row.get(0);
            let claimed: i64 = row.get(1);
            if !acquired || claimed == 0 {
                return Ok(false);
            }
        }

        // A peer may finish and the same key may be reused between chunks.
        // Serialize each chunk with a transaction-scoped 64-bit advisory lock
        // and recheck the parent `'purging'` row in each chunk's own snapshot
        // (without locking the parent row so concurrent `clear_poll_token`
        // never blocks). Trailing the cursor by one chunk sets `LP_DEAD` on
        // the immediately preceding chunk's hot index entries in
        // `O(chunk_size)` without ever rescanning earlier chunks, so the final
        // parent `ON DELETE CASCADE` avoids an `O(N)` heap scan.
        let mut prev_change_id: Option<String> = None;
        let mut last_change_id: Option<String> = None;
        loop {
            let (acquired, parent_ok, selected, deleted, max_change_id) = {
                let client = self.get_client().await?;
                let row = if let Some(ref after_id) = prev_change_id {
                    query_one_cached(
                        &client,
                        "WITH gate AS MATERIALIZED (
                             SELECT pg_try_advisory_xact_lock($1) AS acquired
                         ),
                         parent_ok AS MATERIALIZED (
                             SELECT EXISTS (
                                 SELECT 1
                                 FROM bulk_submissions
                                 WHERE (SELECT acquired FROM gate)
                                   AND tenant_id = $2 AND submitter = $3 AND submission_id = $4
                                   AND status = 'purging'
                             ) AS ok
                         ),
                         doomed AS MATERIALIZED (
                             SELECT ctid
                             FROM bulk_submission_changes
                             WHERE (SELECT ok FROM parent_ok)
                               AND tenant_id = $2 AND submitter = $3 AND submission_id = $4
                               AND change_id > $5
                             ORDER BY change_id
                             LIMIT $6
                         ),
                         removed AS (
                             DELETE FROM bulk_submission_changes
                             WHERE ctid IN (SELECT ctid FROM doomed)
                             RETURNING change_id
                         )
                         SELECT (SELECT acquired FROM gate),
                                (SELECT ok FROM parent_ok),
                                (SELECT COUNT(*)::BIGINT FROM doomed),
                                (SELECT COUNT(*)::BIGINT FROM removed),
                                (SELECT MAX(change_id) FROM removed)",
                        &[
                            &lock_key,
                            &tenant_id,
                            &id.submitter.as_str(),
                            &id.submission_id.as_str(),
                            after_id,
                            &chunk_size,
                        ],
                    )
                    .await
                } else {
                    query_one_cached(
                        &client,
                        "WITH gate AS MATERIALIZED (
                             SELECT pg_try_advisory_xact_lock($1) AS acquired
                         ),
                         parent_ok AS MATERIALIZED (
                             SELECT EXISTS (
                                 SELECT 1
                                 FROM bulk_submissions
                                 WHERE (SELECT acquired FROM gate)
                                   AND tenant_id = $2 AND submitter = $3 AND submission_id = $4
                                   AND status = 'purging'
                             ) AS ok
                         ),
                         doomed AS MATERIALIZED (
                             SELECT ctid
                             FROM bulk_submission_changes
                             WHERE (SELECT ok FROM parent_ok)
                               AND tenant_id = $2 AND submitter = $3 AND submission_id = $4
                             ORDER BY change_id
                             LIMIT $5
                         ),
                         removed AS (
                             DELETE FROM bulk_submission_changes
                             WHERE ctid IN (SELECT ctid FROM doomed)
                             RETURNING change_id
                         )
                         SELECT (SELECT acquired FROM gate),
                                (SELECT ok FROM parent_ok),
                                (SELECT COUNT(*)::BIGINT FROM doomed),
                                (SELECT COUNT(*)::BIGINT FROM removed),
                                (SELECT MAX(change_id) FROM removed)",
                        &[
                            &lock_key,
                            &tenant_id,
                            &id.submitter.as_str(),
                            &id.submission_id.as_str(),
                            &chunk_size,
                        ],
                    )
                    .await
                }
                .map_err(|e| internal_error(format!("purge bulk_submission_changes chunk: {e}")))?;
                (
                    row.get::<_, bool>(0),
                    row.get::<_, bool>(1),
                    row.get::<_, i64>(2),
                    row.get::<_, i64>(3),
                    row.get::<_, Option<String>>(4),
                )
            };
            if !acquired || !parent_ok {
                return Ok(false);
            }
            if selected < chunk_size && deleted == selected {
                if deleted > 0 {
                    tokio::task::yield_now().await;
                    let (acquired, parent_ok) = {
                        let client = self.get_client().await?;
                        let row = if let Some(ref after_id) = last_change_id {
                            query_one_cached(
                                &client,
                                "WITH gate AS MATERIALIZED (
                                     SELECT pg_try_advisory_xact_lock($1) AS acquired
                                 ),
                                 parent_ok AS MATERIALIZED (
                                     SELECT EXISTS (
                                         SELECT 1
                                         FROM bulk_submissions
                                         WHERE (SELECT acquired FROM gate)
                                           AND tenant_id = $2 AND submitter = $3 AND submission_id = $4
                                           AND status = 'purging'
                                     ) AS ok
                                 ),
                                 touched AS (
                                     SELECT 1
                                     FROM bulk_submission_changes
                                     WHERE (SELECT ok FROM parent_ok)
                                       AND tenant_id = $2 AND submitter = $3 AND submission_id = $4
                                       AND change_id > $5
                                     ORDER BY change_id
                                     LIMIT 1
                                 )
                                 SELECT (SELECT acquired FROM gate),
                                        (SELECT ok FROM parent_ok),
                                        (SELECT COUNT(*)::BIGINT FROM touched)",
                                &[
                                    &lock_key,
                                    &tenant_id,
                                    &id.submitter.as_str(),
                                    &id.submission_id.as_str(),
                                    after_id,
                                ],
                            )
                            .await
                        } else {
                            query_one_cached(
                                &client,
                                "WITH gate AS MATERIALIZED (
                                     SELECT pg_try_advisory_xact_lock($1) AS acquired
                                 ),
                                 parent_ok AS MATERIALIZED (
                                     SELECT EXISTS (
                                         SELECT 1
                                         FROM bulk_submissions
                                         WHERE (SELECT acquired FROM gate)
                                           AND tenant_id = $2 AND submitter = $3 AND submission_id = $4
                                           AND status = 'purging'
                                     ) AS ok
                                 ),
                                 touched AS (
                                     SELECT 1
                                     FROM bulk_submission_changes
                                     WHERE (SELECT ok FROM parent_ok)
                                       AND tenant_id = $2 AND submitter = $3 AND submission_id = $4
                                     ORDER BY change_id
                                     LIMIT 1
                                 )
                                 SELECT (SELECT acquired FROM gate),
                                        (SELECT ok FROM parent_ok),
                                        (SELECT COUNT(*)::BIGINT FROM touched)",
                                &[
                                    &lock_key,
                                    &tenant_id,
                                    &id.submitter.as_str(),
                                    &id.submission_id.as_str(),
                                ],
                            )
                            .await
                        }
                        .map_err(|e| {
                            internal_error(format!(
                                "finalize bulk_submission_changes purge tail: {e}"
                            ))
                        })?;
                        (row.get::<_, bool>(0), row.get::<_, bool>(1))
                    };
                    if !acquired || !parent_ok {
                        return Ok(false);
                    }
                }
                break;
            }
            if deleted < selected {
                // At least one selected ctid moved under a concurrent UPDATE
                // (e.g., resource purge clearing `previous_content`) or was
                // deleted by a peer. Retry from the same cursor so the moved
                // row is deleted in a chunk rather than dumped onto the final
                // parent cascade.
                tokio::task::yield_now().await;
                continue;
            }
            prev_change_id = last_change_id;
            last_change_id = max_change_id;
            tokio::task::yield_now().await;
        }

        let mut prev_receipt: Option<(String, String, i32)> = None;
        let mut last_receipt: Option<(String, String, i32)> = None;
        loop {
            let (acquired, parent_ok, selected, deleted, next_cursor) = {
                let client = self.get_client().await?;
                let row = if let Some((ref m, ref f, l)) = prev_receipt {
                    query_one_cached(
                        &client,
                        "WITH gate AS MATERIALIZED (
                             SELECT pg_try_advisory_xact_lock($1) AS acquired
                         ),
                         parent_ok AS MATERIALIZED (
                             SELECT EXISTS (
                                 SELECT 1
                                 FROM bulk_submissions
                                 WHERE (SELECT acquired FROM gate)
                                   AND tenant_id = $2 AND submitter = $3 AND submission_id = $4
                                   AND status = 'purging'
                             ) AS ok
                         ),
                         doomed AS MATERIALIZED (
                             SELECT ctid
                             FROM bulk_entry_results
                             WHERE (SELECT ok FROM parent_ok)
                               AND tenant_id = $2 AND submitter = $3 AND submission_id = $4
                               AND (manifest_id, file_url, line_number) > ($5, $6, $7)
                             ORDER BY manifest_id, file_url, line_number
                             LIMIT $8
                         ),
                         removed AS (
                             DELETE FROM bulk_entry_results
                             WHERE ctid IN (SELECT ctid FROM doomed)
                             RETURNING manifest_id, file_url, line_number
                         ),
                         last_key AS (
                             SELECT manifest_id, file_url, line_number
                             FROM removed
                             ORDER BY manifest_id DESC, file_url DESC, line_number DESC
                             LIMIT 1
                         )
                         SELECT (SELECT acquired FROM gate),
                                (SELECT ok FROM parent_ok),
                                (SELECT COUNT(*)::BIGINT FROM doomed),
                                (SELECT COUNT(*)::BIGINT FROM removed),
                                (SELECT manifest_id FROM last_key),
                                (SELECT file_url FROM last_key),
                                (SELECT line_number FROM last_key)",
                        &[
                            &lock_key,
                            &tenant_id,
                            &id.submitter.as_str(),
                            &id.submission_id.as_str(),
                            m,
                            f,
                            &l,
                            &chunk_size,
                        ],
                    )
                    .await
                } else {
                    query_one_cached(
                        &client,
                        "WITH gate AS MATERIALIZED (
                             SELECT pg_try_advisory_xact_lock($1) AS acquired
                         ),
                         parent_ok AS MATERIALIZED (
                             SELECT EXISTS (
                                 SELECT 1
                                 FROM bulk_submissions
                                 WHERE (SELECT acquired FROM gate)
                                   AND tenant_id = $2 AND submitter = $3 AND submission_id = $4
                                   AND status = 'purging'
                             ) AS ok
                         ),
                         doomed AS MATERIALIZED (
                             SELECT ctid
                             FROM bulk_entry_results
                             WHERE (SELECT ok FROM parent_ok)
                               AND tenant_id = $2 AND submitter = $3 AND submission_id = $4
                               AND (manifest_id, file_url, line_number) >= ('', '', -2147483648)
                             ORDER BY manifest_id, file_url, line_number
                             LIMIT $5
                         ),
                         removed AS (
                             DELETE FROM bulk_entry_results
                             WHERE ctid IN (SELECT ctid FROM doomed)
                             RETURNING manifest_id, file_url, line_number
                         ),
                         last_key AS (
                             SELECT manifest_id, file_url, line_number
                             FROM removed
                             ORDER BY manifest_id DESC, file_url DESC, line_number DESC
                             LIMIT 1
                         )
                         SELECT (SELECT acquired FROM gate),
                                (SELECT ok FROM parent_ok),
                                (SELECT COUNT(*)::BIGINT FROM doomed),
                                (SELECT COUNT(*)::BIGINT FROM removed),
                                (SELECT manifest_id FROM last_key),
                                (SELECT file_url FROM last_key),
                                (SELECT line_number FROM last_key)",
                        &[
                            &lock_key,
                            &tenant_id,
                            &id.submitter.as_str(),
                            &id.submission_id.as_str(),
                            &chunk_size,
                        ],
                    )
                    .await
                }
                .map_err(|e| internal_error(format!("purge bulk_entry_results chunk: {e}")))?;
                let acquired: bool = row.get(0);
                let parent_ok: bool = row.get(1);
                let selected: i64 = row.get(2);
                let deleted: i64 = row.get(3);
                let cursor = match (
                    row.get::<_, Option<String>>(4),
                    row.get::<_, Option<String>>(5),
                    row.get::<_, Option<i32>>(6),
                ) {
                    (Some(m), Some(f), Some(l)) => Some((m, f, l)),
                    _ => None,
                };
                (acquired, parent_ok, selected, deleted, cursor)
            };
            if !acquired || !parent_ok {
                return Ok(false);
            }
            if selected < chunk_size && deleted == selected {
                if deleted > 0 {
                    tokio::task::yield_now().await;
                    let (acquired, parent_ok) = {
                        let client = self.get_client().await?;
                        let row = if let Some((ref m, ref f, l)) = last_receipt {
                            query_one_cached(
                                &client,
                                "WITH gate AS MATERIALIZED (
                                     SELECT pg_try_advisory_xact_lock($1) AS acquired
                                 ),
                                 parent_ok AS MATERIALIZED (
                                     SELECT EXISTS (
                                         SELECT 1
                                         FROM bulk_submissions
                                         WHERE (SELECT acquired FROM gate)
                                           AND tenant_id = $2 AND submitter = $3 AND submission_id = $4
                                           AND status = 'purging'
                                     ) AS ok
                                 ),
                                 touched AS (
                                     SELECT 1
                                     FROM bulk_entry_results
                                     WHERE (SELECT ok FROM parent_ok)
                                       AND tenant_id = $2 AND submitter = $3 AND submission_id = $4
                                       AND (manifest_id, file_url, line_number) > ($5, $6, $7)
                                     ORDER BY manifest_id, file_url, line_number
                                     LIMIT 1
                                 )
                                 SELECT (SELECT acquired FROM gate),
                                        (SELECT ok FROM parent_ok),
                                        (SELECT COUNT(*)::BIGINT FROM touched)",
                                &[
                                    &lock_key,
                                    &tenant_id,
                                    &id.submitter.as_str(),
                                    &id.submission_id.as_str(),
                                    m,
                                    f,
                                    &l,
                                ],
                            )
                            .await
                        } else {
                            query_one_cached(
                                &client,
                                "WITH gate AS MATERIALIZED (
                                     SELECT pg_try_advisory_xact_lock($1) AS acquired
                                 ),
                                 parent_ok AS MATERIALIZED (
                                     SELECT EXISTS (
                                         SELECT 1
                                         FROM bulk_submissions
                                         WHERE (SELECT acquired FROM gate)
                                           AND tenant_id = $2 AND submitter = $3 AND submission_id = $4
                                           AND status = 'purging'
                                     ) AS ok
                                 ),
                                 touched AS (
                                     SELECT 1
                                     FROM bulk_entry_results
                                     WHERE (SELECT ok FROM parent_ok)
                                       AND tenant_id = $2 AND submitter = $3 AND submission_id = $4
                                       AND (manifest_id, file_url, line_number) >= ('', '', -2147483648)
                                     ORDER BY manifest_id, file_url, line_number
                                     LIMIT 1
                                 )
                                 SELECT (SELECT acquired FROM gate),
                                        (SELECT ok FROM parent_ok),
                                        (SELECT COUNT(*)::BIGINT FROM touched)",
                                &[
                                    &lock_key,
                                    &tenant_id,
                                    &id.submitter.as_str(),
                                    &id.submission_id.as_str(),
                                ],
                            )
                            .await
                        }
                        .map_err(|e| {
                            internal_error(format!("finalize bulk_entry_results purge tail: {e}"))
                        })?;
                        (row.get::<_, bool>(0), row.get::<_, bool>(1))
                    };
                    if !acquired || !parent_ok {
                        return Ok(false);
                    }
                }
                break;
            }
            if deleted < selected {
                tokio::task::yield_now().await;
                continue;
            }
            let Some(cursor) = next_cursor else {
                break;
            };
            prev_receipt = last_receipt;
            last_receipt = Some(cursor);
            tokio::task::yield_now().await;
        }

        let (acquired, deleted) = {
            let client = self.get_client().await?;
            let row = query_one_cached(
                &client,
                "WITH gate AS MATERIALIZED (
                     SELECT pg_try_advisory_xact_lock($1) AS acquired
                 ),
                 target AS (
                     SELECT ctid
                     FROM bulk_submissions
                     WHERE (SELECT acquired FROM gate)
                       AND tenant_id = $2 AND submitter = $3 AND submission_id = $4
                       AND status = 'purging'
                     FOR UPDATE SKIP LOCKED
                 ),
                 removed AS (
                     DELETE FROM bulk_submissions
                     WHERE ctid IN (SELECT ctid FROM target)
                     RETURNING 1
                 )
                 SELECT (SELECT acquired FROM gate),
                        (SELECT COUNT(*)::BIGINT FROM removed)",
                &[
                    &lock_key,
                    &tenant_id,
                    &id.submitter.as_str(),
                    &id.submission_id.as_str(),
                ],
            )
            .await
            .map_err(|e| internal_error(format!("purge submission: {e}")))?;
            (row.get::<_, bool>(0), row.get::<_, i64>(1))
        };
        Ok(acquired && deleted > 0)
    }

    /// Atomically replaces and publishes the complete artifact set for a lease.
    ///
    /// State selection, staged-row replacement, and the terminal fencing update
    /// all run on one locked manifest row. A successful commit is the only point
    /// at which the generation becomes visible to publication queries. The
    /// manifest owes no index rebuild.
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
    async fn publish_index_pending(
        &self,
        lease: &ManifestLease,
        files: &[SubmitFileRecord],
        terminal: ManifestPublicationStatus,
        index_pending: Option<&[String]>,
    ) -> Result<ManifestPublicationResult, LeaseError> {
        let canonical = canonical_publication_files(files).map_err(LeaseError::Storage)?;
        let mut client = self.get_client().await.map_err(LeaseError::Storage)?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| LeaseError::Storage(internal_error(format!("begin publication: {e}"))))?;
        let Some(outcome) =
            publish_manifest_artifacts_in_tx(&tx, lease, &canonical, &terminal).await?
        else {
            return Err(lease_lost(lease));
        };
        if let Some(resource_types) = index_pending
            && outcome == ManifestPublicationResult::Published
        {
            mark_index_pending_in_tx(&tx, lease, resource_types).await?;
        }
        tx.commit()
            .await
            .map_err(|e| LeaseError::Storage(internal_error(format!("commit publication: {e}"))))?;
        Ok(outcome)
    }

    /// Publishes the generation already staged for `lease`. Terminal finish and
    /// failure read the staged set inside the publication transaction, so a
    /// concurrent staging write cannot be omitted from the atomic commit.
    async fn publish_current_manifest_generation(
        &self,
        lease: &ManifestLease,
        terminal: ManifestPublicationStatus,
    ) -> Result<(), LeaseError> {
        let mut client = self.get_client().await.map_err(LeaseError::Storage)?;
        let tx = client.transaction().await.map_err(|e| {
            LeaseError::Storage(internal_error(format!("begin finish publication: {e}")))
        })?;
        let lease_token = i64::try_from(lease.fencing_token).map_err(|_| {
            LeaseError::Storage(internal_error(
                "lease fencing_token does not fit i64".to_string(),
            ))
        })?;
        let Some(state) = manifest_publication_state(&tx, lease).await? else {
            return Err(lease_lost(lease));
        };
        if state.status == "replaced" || state.fencing_token != lease_token {
            return Err(lease_lost(lease));
        }

        let staged = if state.status == "processing" {
            if state.worker_id.as_deref() != Some(lease.worker_id.as_str()) {
                return Err(lease_lost(lease));
            }
            read_manifest_generation_records(&tx, lease, lease_token).await?
        } else {
            let published_token_matches = state.published_token == Some(lease_token);
            let publisher_matches =
                state.publication_worker_id.as_deref() == Some(lease.worker_id.as_str());
            if !published_token_matches || !publisher_matches {
                return Err(lease_lost(lease));
            }
            let (terminal_status, terminal_error) = publication_status_parts(&terminal);
            if state.status != terminal_status
                || state.publication_status.as_deref() != Some(terminal_status)
                || state.publication_error_message != terminal_error.map(str::to_string)
            {
                return Err(LeaseError::Storage(publication_conflict(
                    "terminal state changed for the same publication",
                )));
            }
            read_manifest_generation_records(&tx, lease, lease_token).await?
        };
        let staged = canonical_publication_files(&staged).map_err(LeaseError::Storage)?;
        let Some(outcome) =
            publish_manifest_artifacts_in_tx(&tx, lease, &staged, &terminal).await?
        else {
            return Err(lease_lost(lease));
        };
        let _ = outcome;
        tx.commit().await.map_err(|e| {
            LeaseError::Storage(internal_error(format!("commit finish publication: {e}")))
        })?;
        Ok(())
    }
}

/// Reads the publication state with its manifest row locked. A missing identity
/// means lease loss; every query error is a storage error.
async fn manifest_publication_state(
    tx: &tokio_postgres::Transaction<'_>,
    lease: &ManifestLease,
) -> StorageResult<Option<ManifestPublicationState>> {
    let row = tx
        .query_opt(
            "SELECT manifest_url, status, fencing_token, worker_id,
                    published_token, publication_status, publication_error_message,
                    publication_worker_id
             FROM bulk_manifests
             WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3
               AND manifest_id = $4
             FOR UPDATE",
            &[
                &lease.tenant.tenant_id().as_str(),
                &lease.submission_id.submitter,
                &lease.submission_id.submission_id,
                &lease.manifest_id,
            ],
        )
        .await
        .map_err(|e| internal_error(format!("read publication state: {e}")))?;
    let Some(row) = row else {
        return Ok(None);
    };
    let manifest_url: Option<String> = row.get(0);
    let status: String = row.get(1);
    let fencing_token: i64 = row.get(2);
    let worker_id: Option<String> = row.get(3);
    let published_token: Option<i64> = row.get(4);
    let publication_status: Option<String> = row.get(5);
    let publication_error_message: Option<String> = row.get(6);
    let publication_worker_id: Option<String> = row.get(7);
    Ok(Some(ManifestPublicationState {
        manifest_url,
        status,
        fencing_token,
        worker_id,
        published_token,
        publication_status,
        publication_error_message,
        publication_worker_id,
    }))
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

async fn read_manifest_generation_records(
    tx: &tokio_postgres::Transaction<'_>,
    lease: &ManifestLease,
    fencing_token: i64,
) -> StorageResult<Vec<SubmitFileRecord>> {
    let rows = tx
        .query(
            "SELECT manifest_url, file_type, resource_type, part_index, file_path,
                    line_count, byte_count, count_severity
             FROM bulk_submit_files
             WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3
               AND manifest_id = $4 AND fencing_token = $5
               AND publication_excluded_reason IS NULL
             ORDER BY id",
            &[
                &lease.tenant.tenant_id().as_str(),
                &lease.submission_id.submitter,
                &lease.submission_id.submission_id,
                &lease.manifest_id,
                &fencing_token,
            ],
        )
        .await
        .map_err(|e| internal_error(format!("read publication rows: {e}")))?;
    let mut records = Vec::new();
    for row in rows {
        let manifest_url: Option<String> = row.get(0);
        let file_type: String = row.get(1);
        let resource_type: Option<String> = row.get(2);
        let part_index: i32 = row.get(3);
        let file_path: String = row.get(4);
        let line_count: i64 = row.get(5);
        let byte_count: i64 = row.get(6);
        let count_severity: Option<String> = row.get(7);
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
    manifest_url: Option<&str>,
    records: &[SubmitFileRecord],
) -> StorageResult<()> {
    for file in records {
        if !matches!(file.file_type.as_str(), "output" | "error" | "deleted") {
            return Err(publication_conflict(format!(
                "invalid file_type: {}",
                file.file_type
            )));
        }
        match (&file.manifest_url, manifest_url) {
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

#[allow(clippy::too_many_arguments)]
fn publication_record_from_parts(
    manifest_url: Option<String>,
    file_type: String,
    resource_type: Option<String>,
    part_index: i32,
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
        .map_err(|_| internal_error("published part_index is negative".to_string()))?;
    if fencing_token < 0 {
        return Err(internal_error(
            "published fencing_token is negative".to_string(),
        ));
    }
    let line_count = u64::try_from(line_count)
        .map_err(|_| internal_error("published line_count is negative".to_string()))?;
    let byte_count = u64::try_from(byte_count)
        .map_err(|_| internal_error("published byte_count is negative".to_string()))?;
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

#[allow(clippy::too_many_arguments)]
fn publication_row_from_parts(
    manifest_url: Option<String>,
    file_type: String,
    resource_type: Option<String>,
    part_index: i32,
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
/// names it.
async fn mark_index_pending_in_tx(
    tx: &tokio_postgres::Transaction<'_>,
    lease: &ManifestLease,
    resource_types: &[String],
) -> StorageResult<()> {
    tx.execute(
        "UPDATE bulk_manifests SET index_pending = TRUE, index_pending_types = $5
             WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3
               AND manifest_id = $4",
        &[
            &lease.tenant.tenant_id().as_str(),
            &lease.submission_id.submitter,
            &lease.submission_id.submission_id,
            &lease.manifest_id,
            &resource_types,
        ],
    )
    .await
    .map_err(|e| internal_error(format!("mark index pending: {e}")))?;
    // A scope without a manifest list is one this build cannot judge, so it
    // goes too.
    tx.execute(
        "DELETE FROM search_reindex_checkpoints
         WHERE tenant_id = $1 AND COALESCE(scope -> 'manifest_ids' ? $2, TRUE)",
        &[&lease.tenant.tenant_id().as_str(), &lease.manifest_id],
    )
    .await
    .map_err(|e| internal_error(format!("invalidate reindex checkpoint: {e}")))?;
    Ok(())
}

/// Returns `None` for lease loss and `Some` for a committed publication. All
/// writes remain protected by the transaction's rollback-on-drop behavior.
async fn publish_manifest_artifacts_in_tx(
    tx: &tokio_postgres::Transaction<'_>,
    lease: &ManifestLease,
    canonical: &[SubmitFileRecord],
    terminal: &ManifestPublicationStatus,
) -> StorageResult<Option<ManifestPublicationResult>> {
    let lease_token = i64::try_from(lease.fencing_token)
        .map_err(|_| internal_error("lease fencing_token does not fit i64".to_string()))?;
    let Some(state) = manifest_publication_state(tx, lease).await? else {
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

        let persisted = read_manifest_generation_records(tx, lease, lease_token).await?;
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

    validate_publication_records(state.manifest_url.as_deref(), canonical)?;
    delete_staged_publication_files(tx, lease, lease_token).await?;
    insert_publication_files(tx, lease, lease_token, canonical).await?;

    let (terminal_status, terminal_error) = publication_status_parts(terminal);
    let affected = tx
        .execute(
            "UPDATE bulk_manifests
             SET status = $5, published_token = $6, publication_status = $7,
                 publication_error_message = $8, publication_worker_id = $9,
                 worker_id = NULL, lease_expiry = NULL,
                 file_request_headers = NULL, file_encryption_key = NULL
             WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3
               AND manifest_id = $4 AND status = 'processing'
               AND worker_id = $10 AND fencing_token = $11",
            &[
                &lease.tenant.tenant_id().as_str(),
                &lease.submission_id.submitter,
                &lease.submission_id.submission_id,
                &lease.manifest_id,
                &terminal_status,
                &lease_token,
                &terminal_status,
                &terminal_error,
                &lease.worker_id.as_str(),
                &lease.worker_id.as_str(),
                &lease_token,
            ],
        )
        .await
        .map_err(|e| internal_error(format!("publish manifest: {e}")))?;
    if affected != 1 {
        return Ok(None);
    }
    Ok(Some(ManifestPublicationResult::Published))
}

async fn delete_staged_publication_files(
    tx: &tokio_postgres::Transaction<'_>,
    lease: &ManifestLease,
    fencing_token: i64,
) -> StorageResult<()> {
    tx.execute(
        "DELETE FROM bulk_submit_files
         WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3
           AND manifest_id = $4 AND fencing_token = $5",
        &[
            &lease.tenant.tenant_id().as_str(),
            &lease.submission_id.submitter,
            &lease.submission_id.submission_id,
            &lease.manifest_id,
            &fencing_token,
        ],
    )
    .await
    .map_err(|e| internal_error(format!("delete staged files: {e}")))?;
    Ok(())
}

async fn insert_publication_files(
    tx: &tokio_postgres::Transaction<'_>,
    lease: &ManifestLease,
    fencing_token: i64,
    files: &[SubmitFileRecord],
) -> StorageResult<()> {
    for file in files {
        let count_severity = match &file.count_severity {
            Some(value) => Some(
                serde_json::to_string(value)
                    .map_err(|error| internal_error(format!("encode count_severity: {error}")))?,
            ),
            None => None,
        };
        tx.execute(
            "INSERT INTO bulk_submit_files
             (tenant_id, submitter, submission_id, manifest_id, manifest_url, file_type,
              resource_type, part_index, fencing_token, file_path, line_count, byte_count,
              count_severity, created_at, publication_excluded_reason)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, NULL)",
            &[
                &lease.tenant.tenant_id().as_str(),
                &lease.submission_id.submitter,
                &lease.submission_id.submission_id,
                &lease.manifest_id,
                &file.manifest_url,
                &file.file_type,
                &file.resource_type,
                &(file.part_index as i32),
                &fencing_token,
                &file.file_path,
                &(file.line_count as i64),
                &(file.byte_count as i64),
                &count_severity,
                &Utc::now(),
            ],
        )
        .await
        .map_err(|e| internal_error(format!("insert publication file: {e}")))?;
    }
    Ok(())
}

/// What one committed batch adds to its manifest's counters.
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
            last_line: floor as i64,
            ..Self::default()
        };
        for result in results
            .iter()
            .filter(|r| counted.is_none_or(|c| r.line_number > c))
        {
            tally.entries += 1;
            match result.outcome {
                BulkEntryOutcome::Success => tally.succeeded += 1,
                BulkEntryOutcome::Skipped => tally.skipped += 1,
                _ if result.is_error() => tally.failed += 1,
                _ => {}
            }
            tally.last_line = tally.last_line.max(result.line_number as i64);
        }
        tally
    }
}

/// Resource fields that change on every write without changing the resource.
const VOLATILE_META: [&str; 2] = ["versionId", "lastUpdated"];

/// True when writing `next` over `stored` would change nothing but the
/// server-assigned `meta.versionId` / `meta.lastUpdated`.
///
/// Compared as parsed JSON, so key order does not matter. A false "changed"
/// (for instance a number the store re-renders) only costs the write that
/// would have happened anyway; it never drops a real change.
fn content_unchanged(stored: &Value, next: &Value) -> bool {
    let (Some(stored), Some(next)) = (stored.as_object(), next.as_object()) else {
        return stored == next;
    };
    let body = |fields: &serde_json::Map<String, Value>| {
        fields
            .iter()
            .filter(|(key, _)| key.as_str() != "meta")
            .count()
    };
    body(stored) == body(next)
        && stored
            .iter()
            .filter(|(key, _)| key.as_str() != "meta")
            .all(|(key, value)| next.get(key) == Some(value))
        && stable_meta(stored.get("meta")) == stable_meta(next.get("meta"))
}

/// `meta` without its volatile fields; `None` when nothing else is left.
fn stable_meta(meta: Option<&Value>) -> Option<Value> {
    match meta? {
        Value::Object(fields) => {
            let kept: serde_json::Map<String, Value> = fields
                .iter()
                .filter(|(key, _)| !VOLATILE_META.contains(&key.as_str()))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            (!kept.is_empty()).then_some(Value::Object(kept))
        }
        other => Some(other.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_rewalked_file_charges_only_lines_beyond_what_was_counted() {
        let results = vec![
            BulkEntryResult::success(3, "Patient", "p3", false),
            BulkEntryResult::success(4, "Patient", "p4", true),
            BulkEntryResult::skipped(5, "Patient", "updates not allowed"),
            BulkEntryResult::validation_error(6, "Patient", json!({})),
        ];

        let first_pass = BatchTally::beyond(&results, Some(2));
        assert_eq!(
            first_pass,
            BatchTally {
                entries: 4,
                succeeded: 2,
                failed: 1,
                skipped: 1,
                last_line: 6,
            }
        );

        let rewalk = BatchTally::beyond(&results, Some(6));
        assert_eq!(rewalk.entries, 0, "every line was already charged");
        assert_eq!(rewalk.last_line, 6, "the high-water mark never moves back");

        let partial = BatchTally::beyond(&results, Some(4));
        assert_eq!(
            (partial.entries, partial.skipped, partial.failed),
            (2, 1, 1)
        );
    }

    #[test]
    fn a_batch_without_a_file_charges_every_entry() {
        let results = vec![
            BulkEntryResult::success(1, "Patient", "a", true),
            BulkEntryResult::success(1, "Patient", "b", true),
        ];
        let tally = BatchTally::beyond(&results, None);
        assert_eq!((tally.entries, tally.succeeded), (2, 2));
    }

    #[test]
    fn identical_content_ignores_only_server_assigned_meta() {
        let stored = json!({
            "resourceType": "Patient",
            "id": "p1",
            "meta": {"versionId": "3", "lastUpdated": "2026-01-01T00:00:00Z"},
            "name": [{"family": "Doe"}],
        });
        let replay = json!({
            "name": [{"family": "Doe"}],
            "id": "p1",
            "resourceType": "Patient",
        });
        assert!(content_unchanged(&stored, &replay));

        let renamed = json!({"resourceType": "Patient", "id": "p1", "name": [{"family": "Roe"}]});
        assert!(!content_unchanged(&stored, &renamed));

        let extra = json!({"resourceType": "Patient", "id": "p1", "name": [{"family": "Doe"}], "gender": "male"});
        assert!(!content_unchanged(&stored, &extra));

        let tagged = json!({
            "resourceType": "Patient",
            "id": "p1",
            "meta": {"versionId": "9", "tag": [{"code": "x"}]},
            "name": [{"family": "Doe"}],
        });
        assert!(
            !content_unchanged(&stored, &tagged),
            "a tag is part of the resource, not server bookkeeping"
        );
    }

    fn eligible_options() -> BulkProcessingOptions {
        BulkProcessingOptions {
            defer_indexing: true,
            ..BulkProcessingOptions::default()
        }
    }

    fn entry(line_number: u64, resource_type: &str, id: &str) -> NdjsonEntry {
        NdjsonEntry::new(
            line_number,
            resource_type,
            json!({"resourceType": resource_type, "id": id}),
        )
    }

    #[test]
    fn grouped_fresh_create_eligibility_accepts_supported_batch_sizes() {
        let options = eligible_options();
        assert!(!is_grouped_fresh_create_eligible(&[], &options, false));
        assert!(is_grouped_fresh_create_eligible(
            &[entry(1, "Patient", "p-1")],
            &options,
            false
        ));

        let hundred: Vec<_> = (1..=100)
            .map(|line| entry(line, "Patient", &format!("p-{line}")))
            .collect();
        assert!(is_grouped_fresh_create_eligible(&hundred, &options, false));

        let hundred_and_one: Vec<_> = (1..=101)
            .map(|line| entry(line, "Patient", &format!("p-{line}")))
            .collect();
        assert!(is_grouped_fresh_create_eligible(
            &hundred_and_one,
            &options,
            false
        ));

        let thousand: Vec<_> = (1..=1000)
            .map(|line| entry(line, "Patient", &format!("p-{line}")))
            .collect();
        assert!(is_grouped_fresh_create_eligible(&thousand, &options, false));
    }

    #[test]
    fn grouped_fresh_create_eligibility_requires_matching_explicit_ids() {
        let options = eligible_options();

        let mut missing_cached = entry(1, "Patient", "p-1");
        missing_cached.resource_id = None;
        assert!(!is_grouped_fresh_create_eligible(
            &[missing_cached],
            &options,
            false
        ));

        let mut missing_payload = entry(1, "Patient", "p-1");
        missing_payload
            .resource
            .as_object_mut()
            .expect("test resource is an object")
            .remove("id");
        assert!(!is_grouped_fresh_create_eligible(
            &[missing_payload],
            &options,
            false
        ));

        let mut non_string_payload = entry(1, "Patient", "p-1");
        non_string_payload.resource["id"] = json!(1);
        assert!(!is_grouped_fresh_create_eligible(
            &[non_string_payload],
            &options,
            false
        ));

        let mut mismatched = entry(1, "Patient", "p-1");
        mismatched.resource_id = Some("cached-id".to_string());
        assert!(!is_grouped_fresh_create_eligible(
            &[mismatched],
            &options,
            false
        ));
    }

    #[test]
    fn grouped_fresh_create_eligibility_requires_matching_resource_types() {
        let options = eligible_options();

        let mut missing = entry(1, "Patient", "p-1");
        missing
            .resource
            .as_object_mut()
            .expect("test resource is an object")
            .remove("resourceType");
        assert!(!is_grouped_fresh_create_eligible(
            &[missing],
            &options,
            false
        ));

        let mut non_string = entry(1, "Patient", "p-1");
        non_string.resource["resourceType"] = json!(1);
        assert!(!is_grouped_fresh_create_eligible(
            &[non_string],
            &options,
            false
        ));

        let mut mismatched = entry(1, "Patient", "p-1");
        mismatched.resource["resourceType"] = json!("Observation");
        assert!(!is_grouped_fresh_create_eligible(
            &[mismatched],
            &options,
            false
        ));
    }

    #[test]
    fn grouped_fresh_create_eligibility_requires_unique_type_and_id_pairs() {
        let options = eligible_options();
        assert!(!is_grouped_fresh_create_eligible(
            &[entry(1, "Patient", "shared"), entry(2, "Patient", "shared")],
            &options,
            false
        ));
        assert!(is_grouped_fresh_create_eligible(
            &[
                entry(1, "Patient", "shared"),
                entry(2, "Observation", "shared")
            ],
            &options,
            false
        ));
    }

    #[test]
    fn grouped_fresh_create_eligibility_detects_duplicates_across_lookup_chunks() {
        let options = eligible_options();
        let mut across_chunks: Vec<_> = (1..=101)
            .map(|line| entry(line, "Patient", &format!("p-{line}")))
            .collect();
        across_chunks[100] = entry(101, "Patient", "p-1");
        assert!(!is_grouped_fresh_create_eligible(
            &across_chunks,
            &options,
            false
        ));
    }

    fn entry_with_compact_size(line_number: u64, target_bytes: usize) -> NdjsonEntry {
        let id = format!("sized-{line_number}");
        let mut resource = json!({
            "resourceType": "Patient",
            "id": id,
            "payload": ""
        });
        let base_bytes = compact_json_bytes(&resource).unwrap();
        assert!(
            target_bytes >= base_bytes,
            "target {target_bytes} is smaller than fixture overhead {base_bytes}"
        );
        resource["payload"] = json!("x".repeat(target_bytes - base_bytes));
        assert_eq!(compact_json_bytes(&resource).unwrap(), target_bytes);
        NdjsonEntry::new(line_number, "Patient", resource)
    }

    fn range_bytes(entries: &[NdjsonEntry], range: std::ops::Range<usize>) -> usize {
        entries[range]
            .iter()
            .map(|entry| compact_json_bytes(&entry.resource).unwrap())
            .sum()
    }

    #[test]
    fn grouped_fresh_create_ranges_split_on_the_row_limit() {
        let entries: Vec<_> = (1..=250)
            .map(|line| entry(line, "Patient", &format!("p-{line}")))
            .collect();
        let ranges = grouped_fresh_create_ranges(&entries).unwrap();
        assert_eq!(ranges, vec![0..100, 100..200, 200..250]);
    }

    #[test]
    fn grouped_fresh_create_content_budget_admits_exactly_eight_mibibytes() {
        let entries = vec![
            entry_with_compact_size(1, MAX_GROUPED_FRESH_CREATE_CONTENT_BYTES),
            entry_with_compact_size(2, 256),
        ];
        let ranges = grouped_fresh_create_ranges(&entries).unwrap();
        assert_eq!(ranges, vec![0..1, 1..2]);
        assert_eq!(
            range_bytes(&entries, ranges[0].clone()),
            MAX_GROUPED_FRESH_CREATE_CONTENT_BYTES
        );
    }

    #[test]
    fn grouped_fresh_create_content_budget_flushes_before_crossing_entry() {
        let entries = vec![
            entry_with_compact_size(1, MAX_GROUPED_FRESH_CREATE_CONTENT_BYTES / 2),
            entry_with_compact_size(2, MAX_GROUPED_FRESH_CREATE_CONTENT_BYTES / 2 + 1),
        ];
        let ranges = grouped_fresh_create_ranges(&entries).unwrap();
        assert_eq!(ranges, vec![0..1, 1..2]);
        assert!(
            ranges
                .iter()
                .all(|range| range_bytes(&entries, range.clone())
                    <= MAX_GROUPED_FRESH_CREATE_CONTENT_BYTES)
        );
    }

    #[test]
    fn grouped_fresh_create_content_budget_flushes_oversized_entry_alone() {
        let entries = vec![
            entry_with_compact_size(1, 256),
            entry_with_compact_size(2, MAX_GROUPED_FRESH_CREATE_CONTENT_BYTES + 1),
            entry_with_compact_size(3, 256),
        ];
        let ranges = grouped_fresh_create_ranges(&entries).unwrap();
        assert_eq!(ranges, vec![0..1, 1..2, 2..3]);
        assert_eq!(
            range_bytes(&entries, ranges[1].clone()),
            MAX_GROUPED_FRESH_CREATE_CONTENT_BYTES + 1
        );
    }

    #[test]
    fn grouped_fresh_create_content_budget_count_and_bytes_meet_on_same_entry() {
        let mut entries: Vec<_> = (1..=99)
            .map(|line| entry_with_compact_size(line, 256))
            .collect();
        let prefix_bytes: usize = entries
            .iter()
            .map(|entry| compact_json_bytes(&entry.resource).unwrap())
            .sum();
        entries.push(entry_with_compact_size(
            100,
            MAX_GROUPED_FRESH_CREATE_CONTENT_BYTES - prefix_bytes,
        ));
        entries.push(entry_with_compact_size(101, 256));

        let ranges = grouped_fresh_create_ranges(&entries).unwrap();
        assert_eq!(ranges, vec![0..100, 100..101]);
        assert_eq!(
            range_bytes(&entries, ranges[0].clone()),
            MAX_GROUPED_FRESH_CREATE_CONTENT_BYTES
        );
    }

    #[test]
    fn grouped_fresh_create_eligibility_requires_fast_path_options() {
        let entries = [entry(1, "Patient", "p-1")];

        for allow_updates in [false, true] {
            let options = BulkProcessingOptions {
                allow_updates,
                ..eligible_options()
            };
            assert!(is_grouped_fresh_create_eligible(&entries, &options, false));
        }

        let merge = BulkProcessingOptions {
            import_mode: ImportMode::Merge,
            ..eligible_options()
        };
        assert!(!is_grouped_fresh_create_eligible(&entries, &merge, false));

        let stop_on_error = BulkProcessingOptions {
            continue_on_error: false,
            ..eligible_options()
        };
        assert!(!is_grouped_fresh_create_eligible(
            &entries,
            &stop_on_error,
            false
        ));

        let bounded_errors = BulkProcessingOptions {
            max_errors: 1,
            ..eligible_options()
        };
        assert!(!is_grouped_fresh_create_eligible(
            &entries,
            &bounded_errors,
            false
        ));

        // Inline indexing keeps the individual path only while Postgres is
        // the one indexing: offloaded to Elasticsearch, the same options
        // write the same rows on either path (#939).
        let inline_indexing = BulkProcessingOptions {
            defer_indexing: false,
            ..eligible_options()
        };
        assert!(!is_grouped_fresh_create_eligible(
            &entries,
            &inline_indexing,
            false
        ));
        assert!(is_grouped_fresh_create_eligible(
            &entries,
            &inline_indexing,
            true
        ));

        // The composite's inline index sink (#1127) wants the committed
        // resources; since #939 the grouped run hands them over, so the
        // observer no longer keeps a batch individual — deferred or offloaded.
        struct WantsResources;
        #[async_trait::async_trait]
        impl crate::core::BatchCommitObserver for WantsResources {
            async fn batch_committed(&self, _batch: &crate::core::BatchCommitted<'_>) {}

            fn wants_resources(&self) -> bool {
                true
            }
        }
        let observed = eligible_options().with_batch_observer(std::sync::Arc::new(WantsResources));
        assert!(observed.wants_committed_resources());
        assert!(is_grouped_fresh_create_eligible(&entries, &observed, false));
        let observed_offloaded = BulkProcessingOptions {
            defer_indexing: false,
            ..eligible_options()
        }
        .with_batch_observer(std::sync::Arc::new(WantsResources));
        assert!(is_grouped_fresh_create_eligible(
            &entries,
            &observed_offloaded,
            true
        ));
        assert!(!is_grouped_fresh_create_eligible(
            &entries,
            &observed_offloaded,
            false
        ));
    }
}
