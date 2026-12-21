//! Bulk submission implementation for the S3 backend.
//!
//! Implements `BulkSubmitProvider`, `StreamingBulkSubmitProvider`, and
//! `BulkSubmitRollbackProvider`. All submission state — including manifests,
//! raw NDJSON lines, entry results, and change records — is persisted as
//! individual S3 objects keyed under the submission's prefix.

use async_trait::async_trait;
use chrono::Utc;
use helios_fhir::FhirVersion;
use tokio::io::AsyncBufRead;
use uuid::Uuid;

use crate::core::ResourceStorage;
use crate::core::VersionedStorage;
use crate::core::bulk_submit::{
    BulkEntryOutcome, BulkEntryResult, BulkProcessingOptions, BulkSubmitProvider,
    BulkSubmitRollbackProvider, ChangeType, EntryCountSummary, EntryResultContinuation,
    EntryResultCursor, EntryResultPage, ManifestStatus, NdjsonEntry, PagedEntryResult,
    ReceiptListingCursor, StreamProcessingResult, StreamingBulkSubmitProvider, SubmissionChange,
    SubmissionId, SubmissionManifest, SubmissionStatus, SubmissionSummary, UnindexedEntry,
    invalid_entry_result_page,
};
use crate::core::bulk_submit_stream::BatchTicket;
use crate::error::{BackendError, BulkSubmitError, ResourceError, StorageError, StorageResult};
use crate::tenant::TenantContext;
use crate::types::StoredResource;

/// Keys per `ListObjectsV2` page when walking a manifest's result objects:
/// S3's own maximum, so one receipt page rarely needs more than one LIST.
const RECEIPT_LIST_PAGE_KEYS: i32 = 1000;

/// Diagnostics of a per-entry failure record for a backend fault: the fault's
/// own text stays in the server log.
pub(super) const ENTRY_BACKEND_FAULT_TEXT: &str =
    "an internal error occurred while storing the entry; the server log has the detail";

/// A receipt as a result object stores it: the entry result, plus the manifest
/// output file it came from (#2184). The object key only holds a digest of
/// that file, so without the field the receipt writer could not name the input
/// an error came from. Optional both ways: objects written before #2184 lack
/// it and read back unattributed, and readers from before #2184 ignore it.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct StoredEntryResult {
    #[serde(flatten)]
    result: BulkEntryResult,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file_url: Option<String>,
}

/// The borrowed write-side form of [`StoredEntryResult`], so persisting a
/// batch does not clone its receipts.
#[derive(serde::Serialize)]
struct StoredEntryResultRef<'a> {
    #[serde(flatten)]
    result: &'a BulkEntryResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_url: Option<&'a str>,
}

impl StoredEntryResult {
    /// The receipt's original identity, when the object kept its file.
    fn stored_identity(&self) -> Option<EntryResultCursor> {
        self.file_url.as_ref().map(|file_url| EntryResultCursor {
            file_url: file_url.clone(),
            line_number: self.result.line_number,
        })
    }
}

use super::backend::{S3Backend, TenantLocation};
use super::models::{SubmissionManifestState, SubmissionState};

/// What one entry's write produced: its receipt, the rollback change it
/// logged, and the resource as its object now reads — a successful create or
/// update; `None` for a skip, a validation error or a failure.
type EntryOutcome = (
    BulkEntryResult,
    Option<SubmissionChange>,
    Option<StoredResource>,
);

#[async_trait]
impl BulkSubmitProvider for S3Backend {
    async fn create_submission(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
        metadata: Option<serde_json::Value>,
    ) -> StorageResult<SubmissionSummary> {
        let location = self.tenant_location(tenant)?;
        let state_key = location
            .keyspace
            .submit_state_key(&id.submitter, &id.submission_id);

        if self
            .client
            .head_object(&location.bucket, &state_key)
            .await
            .map_err(|e| self.map_client_error(e))?
            .is_some()
        {
            return Err(StorageError::BulkSubmit(
                BulkSubmitError::DuplicateSubmission {
                    submitter: id.submitter.clone(),
                    submission_id: id.submission_id.clone(),
                },
            ));
        }

        let mut summary = SubmissionSummary::new(id.clone());
        if let Some(metadata) = metadata {
            summary = summary.with_metadata(metadata);
        }

        let state = SubmissionState {
            summary: summary.clone(),
            abort_reason: None,
            owner_subject: None,
            request_url: None,
            requires_access_token: None,
            poll_token: None,
            transaction_time: None,
        };

        self.save_submission_state(&location, id, &state).await?;
        self.touch_submit_registry(tenant, id, summary.status)
            .await?;
        Ok(summary)
    }

    async fn get_submission(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<Option<SubmissionSummary>> {
        let location = self.tenant_location(tenant)?;
        Ok(self
            .load_submission_state_optional(&location, id)
            .await?
            .map(|s| s.summary))
    }

    async fn list_submissions(
        &self,
        tenant: &TenantContext,
        submitter: Option<&str>,
        status: Option<SubmissionStatus>,
        limit: u32,
        offset: u32,
    ) -> StorageResult<Vec<SubmissionSummary>> {
        let location = self.tenant_location(tenant)?;
        let prefix = location.keyspace.submit_root_prefix();

        let mut submissions = Vec::new();
        for object in self.list_objects_all(&location.bucket, &prefix).await? {
            if !object.key.ends_with("/state.json") {
                continue;
            }

            let Some((state, _)) = self
                .get_json_object::<SubmissionState>(&location.bucket, &object.key)
                .await?
            else {
                continue;
            };

            if let Some(submitter_filter) = submitter {
                if state.summary.id.submitter != submitter_filter {
                    continue;
                }
            }

            if let Some(status_filter) = status {
                if state.summary.status != status_filter {
                    continue;
                }
            }

            submissions.push(state.summary);
        }

        submissions.sort_by_key(|s| std::cmp::Reverse(s.created_at));

        let start = (offset as usize).min(submissions.len());
        let end = start.saturating_add(limit as usize).min(submissions.len());
        Ok(submissions[start..end].to_vec())
    }

    async fn complete_submission(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<()> {
        let location = self.tenant_location(tenant)?;
        let mut state = self.load_submission_state(&location, id).await?;

        if state.summary.status != SubmissionStatus::InProgress {
            return Err(StorageError::BulkSubmit(BulkSubmitError::AlreadyComplete {
                submission_id: id.submission_id.clone(),
            }));
        }

        let now = Utc::now();
        state.summary.status = SubmissionStatus::Complete;
        state.summary.updated_at = now;
        state.summary.completed_at = Some(now);

        self.save_submission_state(&location, id, &state).await?;
        self.touch_submit_registry(tenant, id, state.summary.status)
            .await?;
        Ok(())
    }

    async fn abort_submission(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
        reason: &str,
    ) -> StorageResult<u64> {
        let location = self.tenant_location(tenant)?;
        let mut state = self.load_submission_state(&location, id).await?;

        if state.summary.status != SubmissionStatus::InProgress {
            return Err(StorageError::BulkSubmit(BulkSubmitError::AlreadyComplete {
                submission_id: id.submission_id.clone(),
            }));
        }

        let mut pending_count = 0u64;
        let manifests = self.list_manifest_states(&location, id).await?;
        for mut manifest in manifests {
            if matches!(
                manifest.manifest.status,
                ManifestStatus::Pending | ManifestStatus::Processing
            ) {
                pending_count += 1;
                let manifest_id = manifest.manifest.manifest_id.clone();
                manifest.manifest.status = ManifestStatus::Failed;
                manifest.worker_id = None;
                manifest.lease_expiry = None;
                self.save_manifest_state(&location, id, &manifest).await?;
                // An aborted submission's manifests must leave the claim queue,
                // or a worker keeps picking up work the submitter cancelled.
                self.dequeue_manifest(tenant, id, &manifest_id).await?;
            }
        }

        let now = Utc::now();
        state.summary.status = SubmissionStatus::Aborted;
        state.summary.updated_at = now;
        state.summary.completed_at = Some(now);
        state.abort_reason = Some(reason.to_string());

        self.save_submission_state(&location, id, &state).await?;
        self.touch_submit_registry(tenant, id, state.summary.status)
            .await?;
        Ok(pending_count)
    }

    async fn add_manifest(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_url: Option<&str>,
        replaces_manifest_url: Option<&str>,
    ) -> StorageResult<SubmissionManifest> {
        let location = self.tenant_location(tenant)?;
        let mut submission = self.load_submission_state(&location, submission_id).await?;

        match submission.summary.status {
            SubmissionStatus::InProgress => {}
            SubmissionStatus::Complete => {
                return Err(StorageError::BulkSubmit(BulkSubmitError::InvalidState {
                    submission_id: submission_id.submission_id.clone(),
                    expected: "in-progress".to_string(),
                    actual: "complete".to_string(),
                }));
            }
            SubmissionStatus::Aborted => {
                return Err(StorageError::BulkSubmit(BulkSubmitError::Aborted {
                    submission_id: submission_id.submission_id.clone(),
                    reason: submission
                        .abort_reason
                        .clone()
                        .unwrap_or_else(|| "aborted".to_string()),
                }));
            }
        }

        let manifest_id = Uuid::new_v4().to_string();
        let mut manifest = SubmissionManifest::new(manifest_id);
        if let Some(manifest_url) = manifest_url {
            manifest = manifest.with_url(manifest_url);
        }
        if let Some(replaces_manifest_url) = replaces_manifest_url {
            manifest = manifest.with_replaces(replaces_manifest_url);
        }

        self.save_manifest_state(
            &location,
            submission_id,
            &SubmissionManifestState::new(manifest.clone()),
        )
        .await?;

        // A manifest with somewhere to fetch from is work for the REST worker;
        // one without (a status-only kickoff) is not. This is the same predicate
        // the SQL job stores put in their claim query's `WHERE`.
        if manifest.manifest_url.is_some() {
            self.enqueue_manifest(tenant, submission_id, &manifest)
                .await?;
        }

        submission.summary.manifest_count += 1;
        submission.summary.updated_at = Utc::now();
        self.save_submission_state(&location, submission_id, &submission)
            .await?;
        self.touch_submit_registry(tenant, submission_id, submission.summary.status)
            .await?;

        Ok(manifest)
    }

    async fn get_manifest(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_id: &str,
    ) -> StorageResult<Option<SubmissionManifest>> {
        let location = self.tenant_location(tenant)?;
        Ok(self
            .load_manifest_state_optional(&location, submission_id, manifest_id)
            .await?
            .map(|state| state.manifest))
    }

    async fn list_manifests(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
    ) -> StorageResult<Vec<SubmissionManifest>> {
        let location = self.tenant_location(tenant)?;
        let mut manifests = self
            .list_manifest_states(&location, submission_id)
            .await?
            .into_iter()
            .map(|state| state.manifest)
            .collect::<Vec<_>>();

        manifests.sort_by_key(|m| m.added_at);
        Ok(manifests)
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

    /// S3 locks nothing: batches of one file may run as wide as the stream
    /// driver is configured; each already runs its entries
    /// `HFS_BULK_SUBMIT_S3_INGEST_CONCURRENCY` wide.
    fn max_batch_writers(&self) -> u32 {
        64
    }

    /// One batch of a file stream (see [`crate::core::bulk_submit_stream`]).
    ///
    /// The object writes — raw archive, resources, change log, receipts —
    /// are keyed by batch or by line and run concurrently with the file's
    /// other batches in flight (the driver keeps batches sharing a resource
    /// id apart). The manifest counters, the submission summary and the
    /// registry touch are read-modify-write of shared objects and run in
    /// batch order inside the [`crate::core::bulk_submit_stream::ChargeTurn`].
    /// S3 never resumes a file mid-way (`file_resume_lines` is empty), so a
    /// refused turn only leaves this batch's monotone counters uncharged;
    /// the next run re-walks the file and its upserts converge.
    async fn process_entries_ticketed(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_id: &str,
        entries: Vec<NdjsonEntry>,
        options: &BulkProcessingOptions,
        ticket: BatchTicket,
    ) -> StorageResult<Vec<BulkEntryResult>> {
        // Nothing is locked: the next batch of the file may start at once.
        ticket.began();
        let location = self.tenant_location(tenant)?;
        let submission = self.load_submission_state(&location, submission_id).await?;

        // A submission completed at kick-off (submissionStatus=completed) still
        // drains the manifests it registered, as the worker and the other
        // backends read it; only an abort stops the ingest.
        match submission.summary.status {
            SubmissionStatus::InProgress | SubmissionStatus::Complete => {}
            SubmissionStatus::Aborted => {
                return Err(StorageError::BulkSubmit(BulkSubmitError::Aborted {
                    submission_id: submission_id.submission_id.clone(),
                    reason: submission
                        .abort_reason
                        .clone()
                        .unwrap_or_else(|| "aborted".to_string()),
                }));
            }
        }

        // Both manifest writes in this function go through compare-and-swap
        // and touch only what a batch owns — never the lease fields (#1229).
        let mut results = Vec::new();
        // Every rollback change the batch produces, gathered here and written as
        // one coalesced object after the walk instead of one PUT per resource
        // (#1429). Order does not matter — `list_changes` sorts by timestamp.
        let mut changes: Vec<SubmissionChange> = Vec::new();
        // The resources the batch wrote, kept only when an observer asked for
        // them (the composite index sink, #1127), so it indexes what the walk
        // just PUT instead of GETting every one back (#1749).
        let want_resources = options.wants_committed_resources();
        let mut committed_resources: Vec<StoredResource> = Vec::new();
        let mut error_count = 0u32;
        let file_url = options.file_url.as_deref();

        // Archive the batch's raw NDJSON in one object upfront — the input is
        // preserved in full before any processing, and the per-entry raw PUT is
        // gone (#1429). A failure here aborts before any entry is written, so
        // the #1078 "report what was written" contract is trivially satisfied
        // (nothing was). The Processing mark is a different object and
        // neither write reads the other, so the two share one round trip.
        futures::try_join!(
            self.mutate_manifest_state(&location, submission_id, manifest_id, |state| {
                state.manifest.status = ManifestStatus::Processing;
            }),
            self.persist_raw_batch(&location, submission_id, manifest_id, file_url, &entries),
        )?;

        // The batch's first line keys its coalesced raw archive and its
        // coalesced change log alike; captured here because the walk below
        // consumes `entries`.
        let batch_first_line = entries.first().map(|entry| entry.line_number);

        // S3 writes each entry on its own, so an entry is durable as soon as
        // its write returns. The loop runs in a block so that however it ends —
        // exhausted, max errors reached, or a storage error part-way — the
        // entries it already wrote are reported before that outcome
        // propagates (#1078).
        //
        // With no per-entry error cap (the default, and the bulk fast-load
        // path) there is no early-stop, so the entries are independent and run
        // with bounded concurrency to overlap their PUT latencies (#945).
        // `buffered` keeps receipts in input order. A hard store failure on any
        // entry is captured and propagated after the successful receipts are
        // reported, matching the serial block's #1078 contract. A cap keeps the
        // serial early-stop semantics.
        //
        // Two entries in one batch that target the same resource id are
        // order-dependent — last write wins — so processing them concurrently
        // would race to a non-deterministic result. A batch with any such id
        // collision therefore stays serial (a bulk file usually carries
        // distinct resources, so the common case still parallelizes). Entries
        // with no client id are server-assigned a unique one and never collide.
        let has_id_collision = {
            let mut seen = std::collections::HashSet::new();
            !entries
                .iter()
                .all(|entry| match entry.resource_id.as_deref() {
                    Some(id) => seen.insert((entry.resource_type.as_str(), id)),
                    None => true,
                })
        };
        let concurrency = Self::s3_ingest_concurrency();
        let walked: StorageResult<()> = if options.max_errors == 0
            && concurrency > 1
            && !has_id_collision
        {
            use futures::stream::{self, StreamExt};
            let outcomes: Vec<StorageResult<EntryOutcome>> = stream::iter(entries)
                .map(|entry| {
                    self.process_one_entry(tenant, submission_id, manifest_id, entry, options)
                })
                .buffered(concurrency)
                .collect()
                .await;
            // `error_count` is only the serial path's early-stop counter; with
            // no cap the final tallies come from `results` below, so it is not
            // touched here.
            let mut first_err = None;
            for outcome in outcomes {
                match outcome {
                    Ok((result, change, resource)) => {
                        results.push(result);
                        if let Some(change) = change {
                            changes.push(change);
                        }
                        if want_resources && let Some(resource) = resource {
                            committed_resources.push(resource);
                        }
                    }
                    Err(err) => {
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                    }
                }
            }
            match first_err {
                Some(err) => Err(err),
                None => Ok(()),
            }
        } else {
            async {
                for entry in entries {
                    if options.max_errors > 0 && error_count >= options.max_errors {
                        if !options.continue_on_error {
                            return Err(StorageError::BulkSubmit(
                                BulkSubmitError::MaxErrorsExceeded {
                                    submission_id: submission_id.submission_id.clone(),
                                    max_errors: options.max_errors,
                                },
                            ));
                        }

                        results.push(BulkEntryResult::skipped(
                            entry.line_number,
                            &entry.resource_type,
                            "max errors exceeded",
                        ));
                        continue;
                    }

                    // The raw line was archived for the whole batch upfront
                    // (persist_raw_batch), so the loop no longer PUTs it per entry.
                    let (result, change, resource) = match self
                        .process_single_entry(tenant, submission_id, manifest_id, &entry, options)
                        .await
                    {
                        Ok(outcome) => outcome,
                        Err(err) => (
                            BulkEntryResult::processing_error(
                                entry.line_number,
                                &entry.resource_type,
                                Self::bulk_submit_operation_outcome(&err),
                            ),
                            None,
                            None,
                        ),
                    };

                    if result.is_error() {
                        error_count += 1;
                    }

                    if want_resources && let Some(resource) = resource {
                        committed_resources.push(resource);
                    }

                    if let Some(change) = change {
                        changes.push(change);
                    }
                    results.push(result);
                }
                Ok(())
            }
            .await
        };
        // Write every rollback change the batch produced in one coalesced
        // object (#1429). This is deferred to here — after the resources and
        // their receipts — so it costs one PUT per batch instead of one per
        // resource; whatever changes were gathered before a hard failure are
        // still written, so a partially-processed batch stays rollback-covered.
        // A failure here is reported after the receipts (below), like the walk's
        // own #1078 contract, and yields to the walk error when both occur.
        // The batch's receipts are one object too (#1429): every entry the
        // walk produced a result for — successes, processing errors and
        // max-errors skips alike — so the status counters and the output/error
        // files derive from the same set the observer is told about. The
        // rollback log and the receipts are independent objects, so they are
        // written concurrently; both are still attempted if one fails, and the
        // reporting order is unchanged: after the observer, the walk's error
        // first, then the change batch's, then the receipts'.
        let (change_write, receipt_write) = match batch_first_line {
            Some(first_line) => {
                tokio::join!(
                    self.persist_change_batch(
                        &location,
                        submission_id,
                        manifest_id,
                        file_url,
                        first_line,
                        &changes,
                    ),
                    self.persist_result_batch(
                        &location,
                        submission_id,
                        manifest_id,
                        file_url,
                        first_line,
                        &results,
                    ),
                )
            }
            None => (Ok(()), Ok(())),
        };

        // Each entry's `create`/`update` returned the resource exactly as its
        // object now reads, so observers that asked for the resources get them
        // here instead of reading each one back (#1127, #1749).
        options
            .notify_batch_committed(
                tenant,
                submission_id,
                manifest_id,
                &results,
                &committed_resources,
            )
            .await;
        walked?;
        change_write?;
        receipt_write?;

        let success_count = results.iter().filter(|r| r.is_success()).count() as u64;
        let failed_count = results.iter().filter(|r| r.is_error()).count() as u64;
        let skipped_count = results
            .iter()
            .filter(|r| r.outcome == BulkEntryOutcome::Skipped)
            .count() as u64;

        // Cumulative across every run of this manifest — the counters the
        // status endpoint reports, and the worker's own deltas use the same
        // semantics (#969). `processed_entries` means resources written to the
        // store, so skips are excluded and surface through their receipts
        // (#954); `last_processed_line` is a line cursor and counts them.
        //
        // Applied as deltas onto the state as it is stored *now*, not onto a
        // copy read before the batch. The lease keeper renews `lease_expiry`
        // on this same object while batches run, and writing the pre-batch
        // copy back undid it: the batch in flight when a renewal landed wrote
        // the pre-renewal expiry back a moment later, the next batch read
        // that, and so the stored expiry never moved past the one the claim
        // had set. During a long file — batches back to back, no gap for a
        // renewal to survive in — the other worker therefore reclaimed the
        // manifest exactly one lease duration after every claim, from a holder
        // that was alive and heartbeating (#1229: 96 reclaims in 90 minutes,
        // each one abandoning the download in progress). The same write also
        // put a fenced-out holder's `worker_id` and `fencing_token` back over
        // the new holder's.
        let walked_entries = results.len() as u64;
        // In file order (the turn): the counters below and the submission
        // summary are read-modify-write of objects every batch of the file
        // shares.
        let turn = ticket.wait_charge().await?;
        self.mutate_manifest_state(&location, submission_id, manifest_id, |state| {
            state.manifest.total_entries += walked_entries;
            state.manifest.processed_entries += success_count;
            state.manifest.failed_entries += failed_count;
            state.last_processed_line += walked_entries;
            // A leased manifest's terminal status belongs to the worker, which
            // calls this once per manifest output file and only then decides.
            // Settling it here would take the manifest out of `processing`
            // mid-run, so a worker that died on the next file would never be
            // reclaimed.
            if state.worker_id.is_none() {
                state.manifest.status = if failed_count > 0 {
                    ManifestStatus::Failed
                } else {
                    ManifestStatus::Completed
                };
            }
        })
        .await?;

        // Re-read inside the turn: the copy loaded at the top predates the
        // batches charged since, and writing it back would lose their counts.
        let mut submission = self.load_submission_state(&location, submission_id).await?;
        submission.summary.total_entries += results.len() as u64;
        submission.summary.success_count += success_count;
        submission.summary.error_count += failed_count;
        submission.summary.skipped_count += skipped_count;
        submission.summary.updated_at = Utc::now();
        self.save_submission_state(&location, submission_id, &submission)
            .await?;
        self.touch_submit_registry(tenant, submission_id, submission.summary.status)
            .await?;
        turn.complete();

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
        let mut cursor = match continuation {
            None => ReceiptListingCursor {
                page_token: None,
                object_index: 0,
                entry_index: 0,
            },
            Some(EntryResultContinuation::Listing(cursor)) => cursor.clone(),
            Some(EntryResultContinuation::Offset(_) | EntryResultContinuation::Keyset(_)) => {
                return Err(invalid_entry_result_page(
                    "s3 receipt pages require a listing continuation",
                ));
            }
        };
        let location = self.tenant_location(tenant)?;
        let prefix = self.entry_results_prefix(&location, submission_id, manifest_id);
        let limit = limit as usize;
        let mut entries = Vec::with_capacity(limit.min(RECEIPT_LIST_PAGE_KEYS as usize));

        // One walk over the result objects in key order (#1715): a page lists
        // the listing page it stopped in, reads only the objects that hold its
        // entries, and hands back where it stopped. Keys are padded
        // (`batch-{first_line:020}`), so within a file the order is line order.
        loop {
            let listing = self
                .client
                .list_objects(
                    &location.bucket,
                    &prefix,
                    cursor.page_token.as_deref(),
                    Some(RECEIPT_LIST_PAGE_KEYS),
                )
                .await
                .map_err(|e| self.map_client_error(e))?;
            let keys: Vec<&str> = listing
                .items
                .iter()
                .map(|item| item.key.as_str())
                .filter(|key| key.ends_with(".json"))
                .collect();
            while (cursor.object_index as usize) < keys.len() {
                let key = keys[cursor.object_index as usize];
                let batch = self
                    .read_entry_result_object(&location, key)
                    .await?
                    .unwrap_or_default();
                while (cursor.entry_index as usize) < batch.len() {
                    let stored = &batch[cursor.entry_index as usize];
                    cursor.entry_index += 1;
                    if outcome_filter.is_some_and(|filter| stored.result.outcome != filter) {
                        continue;
                    }
                    entries.push(PagedEntryResult {
                        result: stored.result.clone(),
                        stored_identity: stored.stored_identity(),
                    });
                    if entries.len() == limit {
                        if cursor.entry_index as usize == batch.len() {
                            cursor.object_index += 1;
                            cursor.entry_index = 0;
                        }
                        return Ok(EntryResultPage {
                            entries,
                            next: Some(EntryResultContinuation::Listing(cursor)),
                        });
                    }
                }
                cursor.object_index += 1;
                cursor.entry_index = 0;
            }
            match listing.next_continuation_token {
                Some(token) => {
                    cursor = ReceiptListingCursor {
                        page_token: Some(token),
                        object_index: 0,
                        entry_index: 0,
                    };
                }
                None => {
                    return Ok(EntryResultPage {
                        entries,
                        next: None,
                    });
                }
            }
        }
    }

    async fn get_entry_counts(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_id: &str,
    ) -> StorageResult<EntryCountSummary> {
        let location = self.tenant_location(tenant)?;
        let prefix = self.entry_results_prefix(&location, submission_id, manifest_id);
        let mut summary = EntryCountSummary::new();

        // One object at a time: counting never holds the manifest's receipts.
        for object in self.list_objects_all(&location.bucket, &prefix).await? {
            if !object.key.ends_with(".json") {
                continue;
            }
            if let Some(batch) = self
                .read_entry_result_object(&location, &object.key)
                .await?
            {
                for stored in batch {
                    summary.increment(stored.result.outcome);
                }
            }
        }

        Ok(summary)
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
        let location = self.tenant_location(tenant)?;
        self.mark_entry_result_objects_unindexed(&location, submission_id, manifest_id, entries)
            .await
    }
}

#[async_trait]
impl StreamingBulkSubmitProvider for S3Backend {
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
impl BulkSubmitRollbackProvider for S3Backend {
    async fn record_change(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        change: &SubmissionChange,
    ) -> StorageResult<()> {
        let location = self.tenant_location(tenant)?;
        let key = location.keyspace.submit_change_key(
            &submission_id.submitter,
            &submission_id.submission_id,
            &change.change_id,
        );

        let payload = self.serialize_json(change)?;
        self.put_json_object(&location.bucket, &key, &payload, None, None)
            .await?;
        Ok(())
    }

    async fn list_changes(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        limit: u32,
        offset: u32,
    ) -> StorageResult<Vec<SubmissionChange>> {
        let location = self.tenant_location(tenant)?;
        let mut changes = self.load_changes(&location, submission_id).await?;
        changes.sort_by_key(|c| std::cmp::Reverse(c.changed_at));

        let start = (offset as usize).min(changes.len());
        let end = start.saturating_add(limit as usize).min(changes.len());
        Ok(changes[start..end].to_vec())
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
                Err(err) => Err(err),
            },
            ChangeType::Update => {
                if let Some(previous_version) = change.previous_version.as_deref() {
                    if let Some(snapshot) = self
                        .vread(
                            tenant,
                            &change.resource_type,
                            &change.resource_id,
                            previous_version,
                        )
                        .await?
                    {
                        self.restore_resource_from_snapshot(tenant, &snapshot)
                            .await?;
                        return Ok(true);
                    }
                }

                if let Some(previous_content) = &change.previous_content {
                    if let Some(current) = self
                        .read(tenant, &change.resource_type, &change.resource_id)
                        .await?
                    {
                        self.update(tenant, &current, previous_content.clone())
                            .await?;
                        return Ok(true);
                    }
                }

                Ok(false)
            }
        }
    }
}

impl S3Backend {
    /// Processes one ingest entry end to end, returning its receipt together
    /// with the rollback change it produced (if any) for the caller to
    /// coalesce — the receipt is written with the batch's, not here (#1429).
    /// This is the unit the batch runs, serially or concurrently. A per-entry
    /// *processing* failure becomes a `processing-error` receipt (not an
    /// error) and no change. The raw line was archived for the whole batch
    /// upfront (persist_raw_batch).
    async fn process_one_entry(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_id: &str,
        entry: NdjsonEntry,
        options: &BulkProcessingOptions,
    ) -> StorageResult<EntryOutcome> {
        let outcome = match self
            .process_single_entry(tenant, submission_id, manifest_id, &entry, options)
            .await
        {
            Ok(outcome) => outcome,
            Err(err) => (
                BulkEntryResult::processing_error(
                    entry.line_number,
                    &entry.resource_type,
                    Self::bulk_submit_operation_outcome(&err),
                ),
                None,
                None,
            ),
        };
        Ok(outcome)
    }

    /// Default for `HFS_BULK_SUBMIT_S3_INGEST_CONCURRENCY`. 64 is the knee
    /// measured against MinIO (8 left the store mostly idle, ~2x slower); a
    /// latency-bound AWS bucket gains more from it still.
    const DEFAULT_S3_INGEST_CONCURRENCY: usize = 64;

    /// How many ingest entries run at once on S3 when no per-entry error cap is
    /// set. Each entry is several sequential PUTs and the bottleneck is PUT
    /// round-trip latency, not CPU, so overlapping entries multiplies write
    /// throughput (#945). Tunable with `HFS_BULK_SUBMIT_S3_INGEST_CONCURRENCY`
    /// (default 64, min 1) — raise it further against higher-latency (real AWS)
    /// S3, where each entry is latency-bound.
    fn s3_ingest_concurrency() -> usize {
        std::env::var("HFS_BULK_SUBMIT_S3_INGEST_CONCURRENCY")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&n| n >= 1)
            .unwrap_or(Self::DEFAULT_S3_INGEST_CONCURRENCY)
    }

    /// Processes a single NDJSON entry: validates it and upserts the resource.
    ///
    /// Returns the `BulkEntryResult` describing the outcome together with the
    /// rollback change it produced, if any. The change is *returned*, not
    /// written, so the caller can coalesce a whole batch's changes into one
    /// object instead of one PUT per resource (#1429); the receipt path already
    /// batches the raw archive the same way. A validation error, a mismatch, or
    /// a skipped update produces no change. Storage errors are promoted to
    /// entry-level processing errors by the caller rather than aborting the
    /// whole batch.
    async fn process_single_entry(
        &self,
        tenant: &TenantContext,
        _submission_id: &SubmissionId,
        manifest_id: &str,
        entry: &NdjsonEntry,
        options: &BulkProcessingOptions,
    ) -> StorageResult<EntryOutcome> {
        if let Some(resource_type) = entry.resource.get("resourceType").and_then(|v| v.as_str()) {
            if resource_type != entry.resource_type {
                return Ok((
                    BulkEntryResult::validation_error(
                        entry.line_number,
                        &entry.resource_type,
                        serde_json::json!({
                            "resourceType": "OperationOutcome",
                            "issue": [{
                                "severity": "error",
                                "code": "invalid",
                                "diagnostics": format!(
                                    "resourceType mismatch: entry={}, payload={}",
                                    entry.resource_type, resource_type
                                )
                            }]
                        }),
                    ),
                    None,
                    None,
                ));
            }
        }

        if let Some(id) = entry.resource_id.as_deref() {
            // PUT-first: a fresh id (every line of an initial load) is created
            // by the conditional PUT alone. Only when the key is taken does the
            // entry read the current object and take the update path, so an
            // existing, deleted or racing resource ends exactly as before.
            if let Some(created) = self
                .try_create_new(
                    tenant,
                    &entry.resource_type,
                    id,
                    options.content_to_write(None, &entry.resource),
                    FhirVersion::default_enabled(),
                )
                .await?
            {
                let change = SubmissionChange::create(
                    manifest_id,
                    &entry.resource_type,
                    created.id(),
                    created.version_id(),
                );
                let result = BulkEntryResult::success(
                    entry.line_number,
                    &entry.resource_type,
                    created.id(),
                    true,
                );
                // The committed resource goes to the batch observers (the
                // composite's search-index sink) instead of being read back.
                return Ok((result, Some(change), Some(created)));
            }
            match self.read(tenant, &entry.resource_type, id).await {
                Ok(Some(current)) => {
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
                    let updated = self.update(tenant, &current, content).await?;

                    let change = SubmissionChange::update(
                        manifest_id,
                        &entry.resource_type,
                        updated.id(),
                        current.version_id(),
                        updated.version_id(),
                        current.content().clone(),
                    );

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
                Ok(None) | Err(StorageError::Resource(ResourceError::Gone { .. })) => {
                    let created = self
                        .create(
                            tenant,
                            &entry.resource_type,
                            options.content_to_write(None, &entry.resource),
                            FhirVersion::default_enabled(),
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
                Err(err) => Err(err),
            }
        } else {
            let created = self
                .create(
                    tenant,
                    &entry.resource_type,
                    options.content_to_write(None, &entry.resource),
                    FhirVersion::default_enabled(),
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

    /// Archives the raw NDJSON of one ingest batch to S3 in a single object —
    /// every line of the batch, keyed by its first line number.
    ///
    /// Stored under `raw/<manifest>/<file>/batch-<first_line>.ndjson` so the
    /// original data is preserved for auditing after ingestion. This is written
    /// once per batch rather than once per entry: the archive has no reader, so
    /// coalescing it drops one PUT per resource with no read contract to
    /// preserve (#1429). `file_url` is the manifest output file the lines came
    /// from, and discriminates otherwise-colliding batches for the same reason
    /// it is on [`Self::persist_entry_result`]. An empty batch writes nothing.
    async fn persist_raw_batch(
        &self,
        location: &TenantLocation,
        submission_id: &SubmissionId,
        manifest_id: &str,
        file_url: Option<&str>,
        entries: &[NdjsonEntry],
    ) -> StorageResult<()> {
        let Some(first) = entries.first() else {
            return Ok(());
        };
        let key = location.keyspace.submit_raw_batch_key(
            &submission_id.submitter,
            &submission_id.submission_id,
            manifest_id,
            file_url,
            first.line_number,
        );

        let mut body = String::new();
        for entry in entries {
            let line = serde_json::to_string(&entry.resource).map_err(|e| {
                StorageError::BulkSubmit(BulkSubmitError::ParseError {
                    line: entry.line_number,
                    message: format!("failed to serialize raw NDJSON entry: {e}"),
                })
            })?;
            body.push_str(&line);
            body.push('\n');
        }

        self.put_bytes_object(
            &location.bucket,
            &key,
            body.as_bytes(),
            Some("application/fhir+ndjson"),
        )
        .await?;

        Ok(())
    }

    /// Writes an ingest batch's rollback changes to S3 as a single object — the
    /// whole batch's changes in one array rather than one PUT per resource
    /// (#1429).
    ///
    /// Stored under `changes/<manifest>/<file>/batch-<first_line>.json` (see
    /// [`crate::backends::s3::keyspace::S3Keyspace::submit_change_batch_key`]),
    /// which sits below the same `changes/` prefix that `load_changes` reads and
    /// the per-change [`Self::record_change`] writes — so `load_changes` picks
    /// up both this array form and any legacy single-change object. An empty
    /// change set writes nothing. The batch's first line keys the object and
    /// `file_url` discriminates it, exactly as the raw archive and the receipts
    /// are keyed, so batches never overwrite one another.
    async fn persist_change_batch(
        &self,
        location: &TenantLocation,
        submission_id: &SubmissionId,
        manifest_id: &str,
        file_url: Option<&str>,
        first_line: u64,
        changes: &[SubmissionChange],
    ) -> StorageResult<()> {
        if changes.is_empty() {
            return Ok(());
        }
        let key = location.keyspace.submit_change_batch_key(
            &submission_id.submitter,
            &submission_id.submission_id,
            manifest_id,
            file_url,
            first_line,
        );

        let payload = self.serialize_json(&changes)?;
        self.put_json_object(&location.bucket, &key, &payload, None, None)
            .await?;
        Ok(())
    }

    /// Writes an ingest batch's receipts to S3 as a single object — the whole
    /// batch's entry results in one array rather than one PUT per line
    /// (#1429).
    ///
    /// Stored under `results/<manifest>/<file>/batch-<first_line>.json` (see
    /// [`crate::backends::s3::keyspace::S3Keyspace::submit_result_batch_key`]),
    /// below the same `results/<manifest>/` prefix the readers sweep, so they
    /// pick up this array form and any legacy per-line object alike. `file_url`
    /// is part of the key because line numbers restart in every file; without
    /// it the batches of a multi-file manifest would overwrite each other — the
    /// S3 shape of #457, silent here because a `PutObject` has no primary key
    /// to violate. An empty batch writes nothing.
    async fn persist_result_batch(
        &self,
        location: &TenantLocation,
        submission_id: &SubmissionId,
        manifest_id: &str,
        file_url: Option<&str>,
        first_line: u64,
        results: &[BulkEntryResult],
    ) -> StorageResult<()> {
        if results.is_empty() {
            return Ok(());
        }
        let key = location.keyspace.submit_result_batch_key(
            &submission_id.submitter,
            &submission_id.submission_id,
            manifest_id,
            file_url,
            first_line,
        );
        let file_url = file_url.filter(|url| !url.is_empty());
        let stored: Vec<StoredEntryResultRef<'_>> = results
            .iter()
            .map(|result| StoredEntryResultRef { result, file_url })
            .collect();
        let payload = self.serialize_json(&stored)?;
        self.put_json_object(&location.bucket, &key, &payload, None, None)
            .await?;
        Ok(())
    }

    /// Reads one object under `results/<manifest>/`, which holds either a
    /// coalesced batch — a JSON array of receipts (#1429) — or a legacy
    /// per-line receipt. Discriminated on the parsed JSON so both shapes are
    /// read back. Each receipt keeps the file it came from when the object
    /// recorded one (#2184).
    async fn read_entry_result_object(
        &self,
        location: &TenantLocation,
        key: &str,
    ) -> StorageResult<Option<Vec<StoredEntryResult>>> {
        let Some((value, _)) = self
            .get_json_object::<serde_json::Value>(&location.bucket, key)
            .await?
        else {
            return Ok(None);
        };
        let results = match value {
            serde_json::Value::Array(_) => serde_json::from_value(value).map_err(|e| {
                StorageError::Backend(BackendError::SerializationError {
                    message: format!("failed to deserialize entry result batch: {e}"),
                })
            })?,
            _ => vec![serde_json::from_value(value).map_err(|e| {
                StorageError::Backend(BackendError::SerializationError {
                    message: format!("failed to deserialize entry result: {e}"),
                })
            })?],
        };
        Ok(Some(results))
    }

    /// The `results/<manifest>/` prefix every receipt object of a manifest
    /// lives under.
    fn entry_results_prefix(
        &self,
        location: &TenantLocation,
        submission_id: &SubmissionId,
        manifest_id: &str,
    ) -> String {
        format!(
            "{}results/{}/",
            location
                .keyspace
                .submit_prefix(&submission_id.submitter, &submission_id.submission_id),
            manifest_id
        )
    }

    /// Flips the outcome of every entry result matching one of `entries`
    /// (`resource_type` + `resource_id`) to `processing-error`, storing the
    /// given OperationOutcome, and returns how many objects changed.
    ///
    /// Rewrites each object that held a match at its own key: an entry result's
    /// key encodes the manifest output file it came from (#457), which is not
    /// part of [`BulkEntryResult`] itself, so re-deriving a key from
    /// `file_url: None` would land on a different object than the one this
    /// scan just read — creating a duplicate instead of overwriting it on a
    /// multi-file manifest. Listing keeps the exact key each result already
    /// lives at. A coalesced batch object (#1429) is read, its matching
    /// receipts flipped in place, and the whole array written back once; the
    /// count is of receipts, not objects. This runs after the ingest, with no
    /// writer on these objects, so the read-modify-write is not raced.
    async fn mark_entry_result_objects_unindexed(
        &self,
        location: &TenantLocation,
        submission_id: &SubmissionId,
        manifest_id: &str,
        entries: &[UnindexedEntry],
    ) -> StorageResult<u64> {
        let prefix = format!(
            "{}results/{}/",
            location
                .keyspace
                .submit_prefix(&submission_id.submitter, &submission_id.submission_id),
            manifest_id
        );

        let mut affected = 0u64;
        for object in self.list_objects_all(&location.bucket, &prefix).await? {
            if !object.key.ends_with(".json") {
                continue;
            }
            let Some((value, _)) = self
                .get_json_object::<serde_json::Value>(&location.bucket, &object.key)
                .await?
            else {
                continue;
            };
            let is_batch = value.is_array();
            // Read and written back as stored, so a flip keeps each receipt's
            // file (#2184).
            let mut results: Vec<StoredEntryResult> = if is_batch {
                serde_json::from_value(value).map_err(|e| {
                    StorageError::Backend(BackendError::SerializationError {
                        message: format!("failed to deserialize entry result batch: {e}"),
                    })
                })?
            } else {
                vec![serde_json::from_value(value).map_err(|e| {
                    StorageError::Backend(BackendError::SerializationError {
                        message: format!("failed to deserialize entry result: {e}"),
                    })
                })?]
            };
            let mut flipped = 0u64;
            for StoredEntryResult { result, .. } in &mut results {
                let Some(resource_id) = result.resource_id.as_deref() else {
                    continue;
                };
                let Some(matched) = entries.iter().find(|e| {
                    e.resource_type == result.resource_type && e.resource_id == resource_id
                }) else {
                    continue;
                };
                result.outcome = BulkEntryOutcome::ProcessingError;
                result.operation_outcome = Some(matched.operation_outcome.clone());
                flipped += 1;
            }
            if flipped == 0 {
                continue;
            }
            let payload = if is_batch {
                self.serialize_json(&results)?
            } else {
                self.serialize_json(&results[0])?
            };
            self.put_json_object(&location.bucket, &object.key, &payload, None, None)
                .await?;
            affected += flipped;
        }
        Ok(affected)
    }

    /// Loads all change log records for a submission from S3.
    async fn load_changes(
        &self,
        location: &TenantLocation,
        submission_id: &SubmissionId,
    ) -> StorageResult<Vec<SubmissionChange>> {
        let prefix = format!(
            "{}changes/",
            location
                .keyspace
                .submit_prefix(&submission_id.submitter, &submission_id.submission_id)
        );

        let mut changes = Vec::new();
        for object in self.list_objects_all(&location.bucket, &prefix).await? {
            if !object.key.ends_with(".json") {
                continue;
            }

            // The `changes/` prefix now holds two shapes: a coalesced batch is a
            // JSON array of changes (#1429), and a legacy per-change object — or
            // one written by the trait's `record_change` — is a single change.
            // Discriminate on the parsed JSON so both are read back.
            let Some((value, _)) = self
                .get_json_object::<serde_json::Value>(&location.bucket, &object.key)
                .await?
            else {
                continue;
            };
            match value {
                serde_json::Value::Array(_) => {
                    let batch: Vec<SubmissionChange> =
                        serde_json::from_value(value).map_err(|e| {
                            StorageError::Backend(BackendError::SerializationError {
                                message: format!("failed to deserialize change batch: {e}"),
                            })
                        })?;
                    changes.extend(batch);
                }
                _ => {
                    let change: SubmissionChange = serde_json::from_value(value).map_err(|e| {
                        StorageError::Backend(BackendError::SerializationError {
                            message: format!("failed to deserialize change: {e}"),
                        })
                    })?;
                    changes.push(change);
                }
            }
        }

        Ok(changes)
    }

    /// Loads the submission state, returning `SubmissionNotFound` if absent.
    async fn load_submission_state(
        &self,
        location: &TenantLocation,
        id: &SubmissionId,
    ) -> StorageResult<SubmissionState> {
        self.load_submission_state_optional(location, id)
            .await?
            .ok_or_else(|| {
                StorageError::BulkSubmit(BulkSubmitError::SubmissionNotFound {
                    submitter: id.submitter.clone(),
                    submission_id: id.submission_id.clone(),
                })
            })
    }

    /// Loads the submission state, returning `None` if it does not exist.
    async fn load_submission_state_optional(
        &self,
        location: &TenantLocation,
        id: &SubmissionId,
    ) -> StorageResult<Option<SubmissionState>> {
        let key = location
            .keyspace
            .submit_state_key(&id.submitter, &id.submission_id);
        Ok(self
            .get_json_object::<SubmissionState>(&location.bucket, &key)
            .await?
            .map(|(state, _)| state))
    }

    /// Serialises and writes the submission state to S3.
    async fn save_submission_state(
        &self,
        location: &TenantLocation,
        id: &SubmissionId,
        state: &SubmissionState,
    ) -> StorageResult<()> {
        let key = location
            .keyspace
            .submit_state_key(&id.submitter, &id.submission_id);
        let payload = self.serialize_json(state)?;
        self.put_json_object(&location.bucket, &key, &payload, None, None)
            .await?;
        Ok(())
    }

    /// Loads a manifest state from S3, returning `None` if it does not exist.
    async fn load_manifest_state_optional(
        &self,
        location: &TenantLocation,
        submission_id: &SubmissionId,
        manifest_id: &str,
    ) -> StorageResult<Option<SubmissionManifestState>> {
        let key = location.keyspace.submit_manifest_key(
            &submission_id.submitter,
            &submission_id.submission_id,
            manifest_id,
        );

        Ok(self
            .get_json_object::<SubmissionManifestState>(&location.bucket, &key)
            .await?
            .map(|(state, _)| state))
    }

    /// Applies `mutate` to a manifest state under compare-and-swap, re-reading
    /// and re-applying it when another writer got in between.
    ///
    /// A manifest state carries its lease (`worker_id`, `lease_expiry`,
    /// `fencing_token`) alongside its counters, and the lease keeper and the
    /// claim path compare-and-swap that same object. A writer that is not
    /// holding the lease handle — `process_entries` — must therefore never
    /// write back a copy it read earlier: it goes through here, and `mutate`
    /// states its change relative to whatever is stored (#1229).
    ///
    /// A `409 ConditionalRequestConflict` from AWS is retried like a lost race,
    /// with a jittered backoff between attempts (#2047).
    pub(super) async fn mutate_manifest_state<F>(
        &self,
        location: &TenantLocation,
        submission_id: &SubmissionId,
        manifest_id: &str,
        mutate: F,
    ) -> StorageResult<()>
    where
        F: Fn(&mut SubmissionManifestState),
    {
        for attempt in 0..super::submit_worker::CAS_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(super::user_settings::retry_backoff(attempt - 1)).await;
            }
            let Some((mut state, etag)) = self
                .load_manifest_for_cas(location, submission_id, manifest_id)
                .await?
            else {
                return Err(StorageError::BulkSubmit(
                    BulkSubmitError::ManifestNotFound {
                        submission_id: submission_id.submission_id.clone(),
                        manifest_id: manifest_id.to_string(),
                    },
                ));
            };
            mutate(&mut state);
            if self
                .save_manifest_if_unchanged(location, submission_id, &state, etag.as_deref())
                .await?
            {
                return Ok(());
            }
        }
        Err(super::submit_worker::internal_error(format!(
            "manifest {manifest_id} of submission {submission_id} could not be updated after \
             {} compare-and-swap attempts",
            super::submit_worker::CAS_ATTEMPTS
        )))
    }

    /// Serialises and writes a manifest state to S3.
    async fn save_manifest_state(
        &self,
        location: &TenantLocation,
        submission_id: &SubmissionId,
        state: &SubmissionManifestState,
    ) -> StorageResult<()> {
        let key = location.keyspace.submit_manifest_key(
            &submission_id.submitter,
            &submission_id.submission_id,
            &state.manifest.manifest_id,
        );

        let payload = self.serialize_json(state.for_storage().as_ref())?;
        self.put_json_object(&location.bucket, &key, &payload, None, None)
            .await?;
        Ok(())
    }

    /// Lists all manifest state objects for a submission.
    pub(super) async fn list_manifest_states(
        &self,
        location: &TenantLocation,
        submission_id: &SubmissionId,
    ) -> StorageResult<Vec<SubmissionManifestState>> {
        let prefix = format!(
            "{}manifests/",
            location
                .keyspace
                .submit_prefix(&submission_id.submitter, &submission_id.submission_id)
        );

        let mut manifests = Vec::new();
        for object in self.list_objects_all(&location.bucket, &prefix).await? {
            if !object.key.ends_with(".json") {
                continue;
            }

            if let Some((state, _)) = self
                .get_json_object::<SubmissionManifestState>(&location.bucket, &object.key)
                .await?
            {
                manifests.push(state);
            }
        }

        Ok(manifests)
    }

    /// Builds a minimal OperationOutcome from a storage error for use in
    /// per-entry failure records.
    ///
    /// The record is served to the submitter, so a backend fault is worded as
    /// the REST layer words a 500: its text (the S3 error code and the
    /// provider's sentence, a serialization detail) goes to the log. A
    /// transient fault keeps its message, which `map_client_error` has already
    /// reduced to a fixed sentence.
    pub(super) fn bulk_submit_operation_outcome(err: &StorageError) -> serde_json::Value {
        let (code, diagnostics) = match err {
            StorageError::Validation(_) => ("invalid", err.to_string()),
            StorageError::Tenant(_) => ("forbidden", err.to_string()),
            StorageError::Resource(ResourceError::NotFound { .. }) => {
                ("not-found", err.to_string())
            }
            StorageError::Resource(ResourceError::Gone { .. }) => ("deleted", err.to_string()),
            StorageError::Resource(ResourceError::AlreadyExists { .. }) => {
                ("conflict", err.to_string())
            }
            StorageError::Concurrency(_) => ("conflict", err.to_string()),
            StorageError::Backend(backend) if backend.is_unavailable() => {
                ("transient", err.to_string())
            }
            StorageError::Backend(_) => {
                tracing::warn!(error = %err, "bulk-submit entry failed on a backend fault");
                ("exception", ENTRY_BACKEND_FAULT_TEXT.to_string())
            }
            _ => ("exception", err.to_string()),
        };

        serde_json::json!({
            "resourceType": "OperationOutcome",
            "issue": [{
                "severity": "error",
                "code": code,
                "diagnostics": diagnostics
            }]
        })
    }
}
