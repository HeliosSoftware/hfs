//! `$bulk-submit` job store for the S3 backend.
//!
//! [`super::bulk_submit`] implements the synchronous ingestion engine; this
//! module adds the other half a Data Consumer needs — [`SubmitClaimStrategy`]
//! and [`SubmitWorkerStorage`] — so a standalone S3 primary can run the
//! `$bulk-submit` REST worker instead of reporting `501`.
//!
//! # Why the job store lives on S3 rather than a sidecar
//!
//! Bulk *export* pairs S3 with an embedded SQLite sidecar for job state, and the
//! obvious move would be to do the same here. It is the wrong one: a submit job
//! store is not a separate queue alongside the data, it is the *same*
//! submission and manifest records the ingestion engine already mutates — which
//! S3 has stored under `bulk/submit/…` since the engine was written. Splitting
//! them would put one submission's truth in two stores with no transaction
//! across them.
//!
//! # Leasing without a row lock
//!
//! A lease is compare-and-swapped against the manifest object's S3 ETag:
//! `GetObject` returns body and ETag from one snapshot, and `PutObject` with
//! `If-Match` fails with `PreconditionFailed` if anything changed in between.
//! That is a genuine CAS, so two workers cannot both claim a manifest and a
//! zombie worker's write is refused once its `fencing_token` no longer matches.
//! A `409 ConditionalRequestConflict` (a conflicting write in flight on the same
//! key) is retried like a lost race (#2047).
//!
//! What S3 does *not* give is a query. Four lookups the worker and REST layer
//! need are cross-tenant and cannot scan tenant prefixes:
//!
//! | Lookup | Index namespace |
//! |---|---|
//! | next claimable manifest | `_system.bulk-submit/queue/` |
//! | tenants with a manifest in flight | `_system.bulk-submit/leases/` |
//! | poll token → submission | `_system.bulk-submit/tokens/` |
//! | submissions past their TTL | `_system.bulk-submit/submissions/` |
//!
//! Each entry is a small [`SubmitIndexEntry`] pointing back at the tenant-scoped
//! objects; the manifest/submission objects remain the source of truth, so a
//! stale or orphaned index entry costs a wasted read, never a wrong answer.
//!
//! The index lives outside every tenant prefix, so a bucket-per-tenant
//! configuration with no `default_system_bucket` has nowhere to put it. Such a
//! deployment does not declare `BulkSubmitRestWorker` (see
//! [`S3Backend::supports_bulk_submit_worker`]) and these methods report the
//! misconfiguration rather than writing into an arbitrary tenant's bucket —
//! exactly how the per-user settings store behaves.

use std::collections::{HashMap, HashSet};
use std::time::Duration as StdDuration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use helios_fhir::FhirVersion;
use uuid::Uuid;

use crate::core::bulk_export::ExportJobId;
use crate::core::bulk_export_worker::{LeaseError, WorkerId};
use crate::core::bulk_submit::{
    BulkSubmitProvider, ManifestPhase, ManifestStatus, SubmissionId, SubmissionManifest,
    SubmissionStatus,
};
use crate::core::bulk_submit_publication::{
    ManifestPublicationResult, ManifestPublicationStatus, canonical_publication_files,
};
use crate::core::bulk_submit_secrets::{self, FetchSecretScope};
use crate::core::bulk_submit_worker::{
    ManifestFetchParams, ManifestLease, ManifestWorkerView, PollTokenTarget, SubmitClaimStrategy,
    SubmitFileRecord, SubmitFileRow, SubmitWorkerStorage,
};
use crate::error::{BackendError, StorageError, StorageResult};
use crate::tenant::{TenantContext, TenantId, TenantPermissions};

use super::backend::{S3Backend, TenantLocation};
use super::client::S3ClientError;
use super::keyspace::submit_index_object_id;
use super::models::{SubmissionManifestState, SubmitIndexEntry};
use super::user_settings::retry_backoff;

/// Index namespace holding one entry per manifest awaiting or under a lease.
const QUEUE_NAMESPACE: &str = "queue";
/// Index namespace holding one marker per lease taken and not yet given up.
const LEASE_NAMESPACE: &str = "leases";
/// Index namespace mapping a poll token to its submission.
const TOKEN_NAMESPACE: &str = "tokens";
/// Index namespace holding one entry per submission, for the TTL sweep.
const REGISTRY_NAMESPACE: &str = "submissions";

/// How many queued manifests of one tenant a claim attempt considers, and how
/// many queue entries it reads at a time. A CAS can lose; walking a few
/// candidates keeps a worker that keeps losing the head of the queue from
/// starving.
const CLAIM_CANDIDATES: usize = 16;

/// Attempts at a compare-and-swap that lost its race (`412`) or met a
/// conflicting in-flight write (`409`, #2047), with a jittered backoff between
/// attempts. Counts total attempts.
pub(super) const CAS_ATTEMPTS: usize = 5;

pub(super) fn internal_error(message: impl Into<String>) -> StorageError {
    StorageError::Backend(BackendError::Internal {
        backend_name: "s3".to_string(),
        message: message.into(),
        source: None,
    })
}

/// Builds a `LeaseError::LeaseLost` for a submit manifest (the shared variant
/// carries an `ExportJobId`, so we encode `submission/manifest` into it).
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

/// Rebuilds a full-access `TenantContext` from an index entry's `tenant_id`.
///
/// The worker and cleanup paths resolve submissions before any request context
/// exists, exactly as the SQL job stores do.
fn tenant_from_id(tenant_id: &str) -> TenantContext {
    TenantContext::new(TenantId::new(tenant_id), TenantPermissions::full_access())
}

impl S3Backend {
    /// Whether this configuration can host the `$bulk-submit` job store.
    ///
    /// False only in bucket-per-tenant mode with no `default_system_bucket`,
    /// where the cross-tenant worker index has nowhere to live. Mirrors
    /// [`supports_user_settings`](S3Backend::supports_user_settings), and gates
    /// the `BulkSubmitRestWorker` capability so such a deployment gets the
    /// explained `501` from `$bulk-submit` rather than a failure per request.
    /// Synchronous ingestion (`BulkSubmitIngest`) is unaffected — it is entirely
    /// tenant-scoped.
    pub fn supports_bulk_submit_worker(&self) -> bool {
        self.shared_location().is_some()
    }

    /// Resolves the bucket and keyspace holding the cross-tenant worker index.
    fn submit_index_location(&self) -> StorageResult<TenantLocation> {
        self.shared_location().ok_or_else(|| {
            internal_error(
                "the $bulk-submit worker index requires a tenant-independent bucket: set \
                 `default_system_bucket` in bucket-per-tenant mode, or disable bulk submit",
            )
        })
    }

    /// Writes (or overwrites) one worker-index entry.
    async fn put_index_entry(
        &self,
        namespace: &str,
        object_id: &str,
        entry: &SubmitIndexEntry,
    ) -> StorageResult<()> {
        let location = self.submit_index_location()?;
        let key = location.keyspace.submit_index_key(namespace, object_id);
        let payload = self.serialize_json(entry)?;
        self.put_json_object(&location.bucket, &key, &payload, None, None)
            .await?;
        Ok(())
    }

    /// Removes one worker-index entry. Idempotent.
    async fn delete_index_entry(&self, namespace: &str, object_id: &str) -> StorageResult<()> {
        let location = self.submit_index_location()?;
        let key = location.keyspace.submit_index_key(namespace, object_id);
        self.client
            .delete_object(&location.bucket, &key)
            .await
            .map_err(|e| self.map_client_error(e))
    }

    /// Reads every entry in one worker-index namespace.
    async fn list_index_entries(&self, namespace: &str) -> StorageResult<Vec<SubmitIndexEntry>> {
        let location = self.submit_index_location()?;
        let prefix = location.keyspace.submit_index_prefix(namespace);

        let mut out = Vec::new();
        for object in self.list_objects_all(&location.bucket, &prefix).await? {
            if !object.key.ends_with(".json") {
                continue;
            }
            if let Some((entry, _)) = self
                .get_json_object::<SubmitIndexEntry>(&location.bucket, &object.key)
                .await?
            {
                out.push(entry);
            }
        }
        Ok(out)
    }

    /// Digest naming one manifest of one submission.
    fn manifest_object_id(tenant: &TenantContext, id: &SubmissionId, manifest_id: &str) -> String {
        submit_index_object_id(&[
            tenant.tenant_id().as_str(),
            &id.submitter,
            &id.submission_id,
            manifest_id,
        ])
    }

    /// Queue-entry id for one manifest of one submission.
    ///
    /// Starts with the tenant's digest, so a listing of the queue tells which
    /// tenant each entry belongs to without reading it.
    fn queue_object_id(tenant: &TenantContext, id: &SubmissionId, manifest_id: &str) -> String {
        format!(
            "{}/{}",
            tenant_digest(tenant.tenant_id().as_str()),
            Self::manifest_object_id(tenant, id, manifest_id)
        )
    }

    /// Registry-entry id for one submission.
    fn registry_object_id(tenant: &TenantContext, id: &SubmissionId) -> String {
        submit_index_object_id(&[
            tenant.tenant_id().as_str(),
            &id.submitter,
            &id.submission_id,
        ])
    }

    /// Adds a manifest to the claim queue.
    ///
    /// Called from `add_manifest` for every manifest that names a
    /// `manifestUrl`. A deployment that cannot host the index (bucket-per-tenant
    /// with no system bucket) silently skips this: ingestion still works, and
    /// the `BulkSubmitRestWorker` capability it never declared is what tells a
    /// caller the worker is unavailable.
    pub(crate) async fn enqueue_manifest(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
        manifest: &SubmissionManifest,
    ) -> StorageResult<()> {
        if !self.supports_bulk_submit_worker() {
            return Ok(());
        }
        self.put_index_entry(
            QUEUE_NAMESPACE,
            &Self::queue_object_id(tenant, id, &manifest.manifest_id),
            &SubmitIndexEntry {
                tenant_id: tenant.tenant_id().as_str().to_string(),
                submitter: id.submitter.clone(),
                submission_id: id.submission_id.clone(),
                manifest_id: Some(manifest.manifest_id.clone()),
                added_at: Some(manifest.added_at),
                updated_at: None,
                status: None,
            },
        )
        .await
    }

    /// Removes a manifest from the claim queue once it reaches a terminal state.
    pub(crate) async fn dequeue_manifest(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
        manifest_id: &str,
    ) -> StorageResult<()> {
        if !self.supports_bulk_submit_worker() {
            return Ok(());
        }
        self.delete_index_entry(
            QUEUE_NAMESPACE,
            &Self::queue_object_id(tenant, id, manifest_id),
        )
        .await?;
        // The key of an entry written before the queue was keyed by tenant.
        self.delete_index_entry(
            QUEUE_NAMESPACE,
            &Self::manifest_object_id(tenant, id, manifest_id),
        )
        .await
    }

    /// Records the submission's latest activity and status.
    ///
    /// This entry backs two lookups that have no tenant in hand or would
    /// otherwise mean walking the whole `bulk/submit/` tree: the TTL sweep
    /// ([`SubmitWorkerStorage::list_expired_submissions`]) and the per-tenant
    /// concurrency cap ([`SubmitWorkerStorage::count_active_submissions`]).
    pub(crate) async fn touch_submit_registry(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
        status: SubmissionStatus,
    ) -> StorageResult<()> {
        if !self.supports_bulk_submit_worker() {
            return Ok(());
        }
        self.put_index_entry(
            REGISTRY_NAMESPACE,
            &Self::registry_object_id(tenant, id),
            &SubmitIndexEntry {
                tenant_id: tenant.tenant_id().as_str().to_string(),
                submitter: id.submitter.clone(),
                submission_id: id.submission_id.clone(),
                manifest_id: None,
                added_at: None,
                updated_at: Some(Utc::now()),
                status: Some(status),
            },
        )
        .await
    }

    /// Loads a manifest state together with the ETag a conditional write must
    /// be made against.
    ///
    /// One `GetObject` returns body and ETag from the same snapshot; a
    /// `HeadObject` + `GetObject` pair could straddle a concurrent write and
    /// pair one generation's state with another's ETag.
    pub(super) async fn load_manifest_for_cas(
        &self,
        location: &TenantLocation,
        id: &SubmissionId,
        manifest_id: &str,
    ) -> StorageResult<Option<(SubmissionManifestState, Option<String>)>> {
        let key =
            location
                .keyspace
                .submit_manifest_key(&id.submitter, &id.submission_id, manifest_id);
        Ok(self
            .get_json_object::<SubmissionManifestState>(&location.bucket, &key)
            .await?
            .map(|(state, metadata)| (state, metadata.etag)))
    }

    /// Writes a manifest state back only if it has not changed since it was
    /// read. `Ok(false)` means the compare-and-swap lost (`412`) or S3 reported a
    /// conflicting conditional write in flight (`409`, #2047); nothing was
    /// written either way, so the caller re-reads and retries.
    pub(super) async fn save_manifest_if_unchanged(
        &self,
        location: &TenantLocation,
        id: &SubmissionId,
        state: &SubmissionManifestState,
        etag: Option<&str>,
    ) -> StorageResult<bool> {
        let key = location.keyspace.submit_manifest_key(
            &id.submitter,
            &id.submission_id,
            &state.manifest.manifest_id,
        );
        let payload = self.serialize_json(state.for_storage().as_ref())?;
        // No ETag means the object was absent when read, so the write must fail
        // if anyone created it since.
        let (if_match, if_none_match) = match etag {
            Some(etag) => (Some(etag), None),
            None => (None, Some("*")),
        };
        match self
            .client
            .put_object(
                &location.bucket,
                &key,
                payload,
                Some("application/json"),
                if_match,
                if_none_match,
            )
            .await
        {
            Ok(_) => Ok(true),
            Err(S3ClientError::PreconditionFailed) => Ok(false),
            Err(S3ClientError::ConditionalConflict(message)) => {
                tracing::debug!(
                    key = %key,
                    %message,
                    "manifest-state write met a conflicting concurrent write (HTTP 409); \
                     retrying as a lost race"
                );
                Ok(false)
            }
            Err(e) => Err(self.map_client_error(e)),
        }
    }

    /// Applies `mutate` to the leased manifest under compare-and-swap, after
    /// verifying the lease still belongs to this worker.
    ///
    /// This is the fence: a worker whose manifest was reclaimed sees a different
    /// `worker_id`/`fencing_token` and gets `LeaseLost` instead of corrupting
    /// the new holder's progress.
    async fn fenced_mutate<F>(&self, lease: &ManifestLease, mutate: F) -> Result<(), LeaseError>
    where
        F: Fn(&mut SubmissionManifestState),
    {
        self.fenced_mutate_if(lease, |_| true, mutate).await
    }

    /// [`Self::fenced_mutate`] with an extra `precondition` on the stored state,
    /// failing with `LeaseLost` when it does not hold.
    ///
    /// The two writes that settle a manifest's outcome require it to still be
    /// `processing`: `abort_submission` moves in-flight manifests to `failed`,
    /// and a worker that finishes just afterwards must not rewrite that verdict
    /// (#968).
    async fn fenced_mutate_if<P, F>(
        &self,
        lease: &ManifestLease,
        precondition: P,
        mutate: F,
    ) -> Result<(), LeaseError>
    where
        P: Fn(&SubmissionManifestState) -> bool,
        F: Fn(&mut SubmissionManifestState),
    {
        let location = self
            .tenant_location(&lease.tenant)
            .map_err(LeaseError::Storage)?;

        for attempt in 0..CAS_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(retry_backoff(attempt - 1)).await;
            }
            let loaded = self
                .load_manifest_for_cas(&location, &lease.submission_id, &lease.manifest_id)
                .await
                .map_err(LeaseError::Storage)?;
            let Some((mut state, etag)) = loaded else {
                return Err(lease_lost(lease));
            };
            if !holds_lease(&state, lease) || !precondition(&state) {
                return Err(lease_lost(lease));
            }

            mutate(&mut state);
            let written = self
                .save_manifest_if_unchanged(
                    &location,
                    &lease.submission_id,
                    &state,
                    etag.as_deref(),
                )
                .await
                .map_err(LeaseError::Storage)?;
            if written {
                return Ok(());
            }
        }

        Err(LeaseError::Storage(internal_error(format!(
            "manifest {} of submission {} could not be updated after {CAS_ATTEMPTS} \
             compare-and-swap attempts",
            lease.manifest_id, lease.submission_id
        ))))
    }

    /// Applies `mutate` to a submission state under compare-and-swap, returning
    /// what `mutate` produced.
    async fn submission_cas<T, F>(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
        mutate: F,
    ) -> StorageResult<T>
    where
        F: Fn(&mut super::models::SubmissionState) -> T,
    {
        let location = self.tenant_location(tenant)?;
        let key = location
            .keyspace
            .submit_state_key(&id.submitter, &id.submission_id);

        for attempt in 0..CAS_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(retry_backoff(attempt - 1)).await;
            }
            let Some((mut state, metadata)) = self
                .get_json_object::<super::models::SubmissionState>(&location.bucket, &key)
                .await?
            else {
                return Err(StorageError::BulkSubmit(
                    crate::error::BulkSubmitError::SubmissionNotFound {
                        submitter: id.submitter.clone(),
                        submission_id: id.submission_id.clone(),
                    },
                ));
            };

            let outcome = mutate(&mut state);
            let payload = self.serialize_json(&state)?;
            match self
                .client
                .put_object(
                    &location.bucket,
                    &key,
                    payload,
                    Some("application/json"),
                    metadata.etag.as_deref(),
                    None,
                )
                .await
            {
                Ok(_) => return Ok(outcome),
                Err(S3ClientError::PreconditionFailed | S3ClientError::ConditionalConflict(_)) => {
                    continue;
                }
                Err(e) => return Err(self.map_client_error(e)),
            }
        }

        Err(internal_error(format!(
            "submission {id} could not be updated after {CAS_ATTEMPTS} compare-and-swap attempts"
        )))
    }
}

/// Whether `state`'s lease fields still name the holder `lease` describes.
fn holds_lease(state: &SubmissionManifestState, lease: &ManifestLease) -> bool {
    state.worker_id.as_deref() == Some(lease.worker_id.as_str())
        && state.fencing_token == lease.fencing_token
}

/// Whether the manifest is still in flight — the precondition on the writes that
/// settle its outcome, so an abort's verdict is not overwritten (#968).
fn is_processing(state: &SubmissionManifestState) -> bool {
    state.manifest.status == ManifestStatus::Processing
}

/// One object of the claim queue, as its listing names it.
struct QueueSlot {
    /// Full key of the queue entry.
    key: String,
    /// [`tenant_digest`] of the owning tenant, or `None` for an entry written
    /// before the queue was keyed by tenant.
    tenant: Option<String>,
    /// Digest naming the manifest ([`S3Backend::manifest_object_id`]).
    manifest: String,
    /// When the entry was written.
    last_modified: Option<DateTime<Utc>>,
}

/// What the lease markers say is in flight.
#[derive(Default)]
struct LiveLeases {
    /// [`tenant_digest`] of every tenant holding a live lease.
    tenants: HashSet<String>,
    /// [`S3Backend::manifest_object_id`] of every manifest under a live lease.
    manifests: HashSet<String>,
}

/// What one attempt to lease a queued manifest came to.
enum ClaimAttempt {
    Claimed(ManifestLease),
    /// Another worker holds the manifest, or changed it between the read and
    /// the swap: its tenant has work in flight.
    TenantBusy,
    /// Not claimable at all: settled, ingested by a synchronous caller, or part
    /// of a submission that stopped being ingestable.
    Skipped,
}

/// Key segment grouping one tenant's entries in the claim queue.
fn tenant_digest(tenant_id: &str) -> String {
    submit_index_object_id(&[tenant_id])
}

/// Orders queue slots oldest first.
///
/// Key order breaks ties: the keys are digests, so it is arbitrary but stable,
/// which keeps a same-millisecond batch from reshuffling between polls and
/// starving one entry.
fn sort_by_arrival(slots: &mut [QueueSlot]) {
    slots.sort_by(|a, b| (a.last_modified, &a.key).cmp(&(b.last_modified, &b.key)));
}

impl S3Backend {
    /// Lists the claim queue, oldest entry first.
    ///
    /// Age comes from the listing's `last_modified` and the tenant from the
    /// key, so this is `ListObjects` calls only. `last_modified` *is* the
    /// enqueue order, since an entry is written once when its manifest is added
    /// and deleted when it reaches a terminal state.
    async fn list_claim_queue(&self) -> StorageResult<Vec<QueueSlot>> {
        let location = self.submit_index_location()?;
        let prefix = location.keyspace.submit_index_prefix(QUEUE_NAMESPACE);
        let mut slots: Vec<QueueSlot> = self
            .list_objects_all(&location.bucket, &prefix)
            .await?
            .into_iter()
            .filter_map(|object| {
                let name = object.key.strip_prefix(&prefix)?.strip_suffix(".json")?;
                let (tenant, manifest) = match name.split_once('/') {
                    Some((tenant, manifest)) => (Some(tenant.to_string()), manifest.to_string()),
                    None => (None, name.to_string()),
                };
                Some(QueueSlot {
                    tenant,
                    manifest,
                    last_modified: object.last_modified,
                    key: object.key,
                })
            })
            .collect();
        sort_by_arrival(&mut slots);
        Ok(slots)
    }

    /// Reads the entries behind `slots`, ordered on the recorded `added_at`:
    /// that is the manifest's own arrival time, finer than the listing's
    /// `last_modified`, which S3 reports in whole seconds.
    async fn load_queue_batch(
        &self,
        slots: Vec<QueueSlot>,
        now: DateTime<Utc>,
    ) -> StorageResult<Vec<(QueueSlot, SubmitIndexEntry)>> {
        let location = self.submit_index_location()?;
        let mut batch = Vec::with_capacity(slots.len());
        for slot in slots {
            if let Some((entry, _)) = self
                .get_json_object::<SubmitIndexEntry>(&location.bucket, &slot.key)
                .await?
            {
                batch.push((slot, entry));
            }
        }
        batch.sort_by_key(|(_, entry)| entry.added_at.unwrap_or(now));
        Ok(batch)
    }

    /// Lease-marker id for one claim of one manifest.
    ///
    /// The fencing token is part of it, so a worker that gives its lease up
    /// cannot remove the marker of the worker that claimed the manifest next.
    fn lease_marker_id(
        tenant: &TenantContext,
        id: &SubmissionId,
        manifest_id: &str,
        fencing_token: u64,
    ) -> String {
        submit_index_object_id(&[
            tenant.tenant_id().as_str(),
            &id.submitter,
            &id.submission_id,
            manifest_id,
            &fencing_token.to_string(),
        ])
    }

    /// Records that `lease` is in flight, for the next claim's
    /// [`Self::live_leases`].
    ///
    /// Best effort: the lease is already taken, and without its marker the
    /// tenant only looks idle until a claim reads the leased manifest itself.
    async fn put_lease_marker(&self, lease: &ManifestLease) {
        let marker_id = Self::lease_marker_id(
            &lease.tenant,
            &lease.submission_id,
            &lease.manifest_id,
            lease.fencing_token,
        );
        let entry = SubmitIndexEntry {
            tenant_id: lease.tenant.tenant_id().as_str().to_string(),
            submitter: lease.submission_id.submitter.clone(),
            submission_id: lease.submission_id.submission_id.clone(),
            manifest_id: Some(lease.manifest_id.clone()),
            added_at: None,
            updated_at: None,
            status: None,
        };
        if let Err(error) = self
            .put_index_entry(LEASE_NAMESPACE, &marker_id, &entry)
            .await
        {
            tracing::warn!(
                submission = %lease.submission_id,
                manifest = %lease.manifest_id,
                %error,
                "could not record a bulk-submit lease marker"
            );
        }
    }

    /// Removes the marker of a lease that ended.
    ///
    /// Best effort: a marker left behind no longer matches its manifest, and
    /// the next [`Self::live_leases`] removes it.
    async fn delete_lease_marker(&self, lease: &ManifestLease) {
        let marker_id = Self::lease_marker_id(
            &lease.tenant,
            &lease.submission_id,
            &lease.manifest_id,
            lease.fencing_token,
        );
        if let Err(error) = self.delete_index_entry(LEASE_NAMESPACE, &marker_id).await {
            tracing::warn!(
                submission = %lease.submission_id,
                manifest = %lease.manifest_id,
                %error,
                "could not remove a bulk-submit lease marker"
            );
        }
    }

    /// Reads which tenants and manifests are under a live lease.
    ///
    /// A marker only says where to look: the manifest object decides. A marker
    /// whose manifest is gone, settled, released or claimed again since is
    /// removed. One whose lease merely lapsed stays, because a late heartbeat
    /// can still renew that lease.
    async fn live_leases(&self, now: DateTime<Utc>) -> StorageResult<LiveLeases> {
        let location = self.submit_index_location()?;
        let prefix = location.keyspace.submit_index_prefix(LEASE_NAMESPACE);
        let mut live = LiveLeases::default();
        for object in self.list_objects_all(&location.bucket, &prefix).await? {
            let Some((entry, _)) = self
                .get_json_object::<SubmitIndexEntry>(&location.bucket, &object.key)
                .await?
            else {
                continue;
            };
            let Some(manifest_id) = entry.manifest_id else {
                continue;
            };
            let tenant = tenant_from_id(&entry.tenant_id);
            let id = SubmissionId::new(entry.submitter, entry.submission_id);
            let Ok(tenant_location) = self.tenant_location(&tenant) else {
                continue;
            };
            let expiry = self
                .load_manifest_for_cas(&tenant_location, &id, &manifest_id)
                .await?
                .filter(|(state, _)| {
                    let marker_id =
                        Self::lease_marker_id(&tenant, &id, &manifest_id, state.fencing_token);
                    is_processing(state)
                        && object.key
                            == location
                                .keyspace
                                .submit_index_key(LEASE_NAMESPACE, &marker_id)
                })
                .and_then(|(state, _)| state.lease_expiry);
            match expiry {
                Some(expiry) if expiry >= now => {
                    live.tenants.insert(tenant_digest(&entry.tenant_id));
                    live.manifests
                        .insert(Self::manifest_object_id(&tenant, &id, &manifest_id));
                }
                Some(_) => {}
                None => {
                    if let Err(error) = self
                        .client
                        .delete_object(&location.bucket, &object.key)
                        .await
                    {
                        tracing::warn!(
                            key = %object.key,
                            ?error,
                            "could not remove a stale bulk-submit lease marker"
                        );
                    }
                }
            }
        }
        Ok(live)
    }

    /// Tries to take the lease on one queued manifest.
    async fn try_claim(
        &self,
        entry: &SubmitIndexEntry,
        worker_id: &WorkerId,
        now: DateTime<Utc>,
        lease_duration: StdDuration,
    ) -> StorageResult<ClaimAttempt> {
        let Some(manifest_id) = entry.manifest_id.clone() else {
            return Ok(ClaimAttempt::Skipped);
        };
        let lease_expiry = now
            + chrono::Duration::from_std(lease_duration)
                .unwrap_or_else(|_| chrono::Duration::seconds(60));
        let tenant = tenant_from_id(&entry.tenant_id);
        let id = SubmissionId::new(entry.submitter.clone(), entry.submission_id.clone());
        let Ok(location) = self.tenant_location(&tenant) else {
            return Ok(ClaimAttempt::Skipped);
        };

        let Some((mut state, etag)) = self
            .load_manifest_for_cas(&location, &id, &manifest_id)
            .await?
        else {
            // The manifest is gone; the queue entry is stale.
            self.dequeue_manifest(&tenant, &id, &manifest_id).await?;
            return Ok(ClaimAttempt::Skipped);
        };

        // Eligible: never started, or held by a worker that stopped
        // heartbeating. A `processing` manifest with no lease stays put: a
        // synchronous `process_entries` caller is ingesting it right now,
        // having promoted it without taking a lease (#1530). Anything terminal
        // leaves the queue instead.
        match state.manifest.status {
            ManifestStatus::Pending => {}
            ManifestStatus::Processing => match state.lease_expiry {
                Some(expiry) if expiry < now => {}
                Some(_) => return Ok(ClaimAttempt::TenantBusy),
                None => return Ok(ClaimAttempt::Skipped),
            },
            ManifestStatus::Completed | ManifestStatus::Failed | ManifestStatus::Replaced => {
                self.dequeue_manifest(&tenant, &id, &manifest_id).await?;
                return Ok(ClaimAttempt::Skipped);
            }
        }
        if state.manifest.manifest_url.is_none() {
            return Ok(ClaimAttempt::Skipped);
        }

        // `complete` is admitted alongside `in-progress`: it means the
        // submitter will send no further manifests, not that already registered
        // ones should be dropped. `aborted` stays excluded.
        let submission_status = self
            .get_json_object::<super::models::SubmissionState>(
                &location.bucket,
                &location
                    .keyspace
                    .submit_state_key(&id.submitter, &id.submission_id),
            )
            .await?
            .map(|(state, _)| state.summary.status);
        let admissible = matches!(
            submission_status,
            Some(SubmissionStatus::InProgress) | Some(SubmissionStatus::Complete)
        );
        if !admissible {
            return Ok(ClaimAttempt::Skipped);
        }

        let new_token = state.fencing_token + 1;
        let previous_holder = state.worker_id.take();
        let previous_expiry = state.lease_expiry;
        state.manifest.status = ManifestStatus::Processing;
        state.worker_id = Some(worker_id.as_str().to_string());
        state.lease_expiry = Some(lease_expiry);
        state.fencing_token = new_token;
        state.attempts = state.attempts.saturating_add(1);

        // Losing here means another worker claimed it between our read and our
        // write, or a conflicting write was in flight (409, #2047): either way
        // move on to the next candidate rather than retrying. In the first case
        // it is no longer available anyway; in the second it stays queued and is
        // claimable on the next poll.
        if !self
            .save_manifest_if_unchanged(&location, &id, &state, etag.as_deref())
            .await?
        {
            return Ok(ClaimAttempt::TenantBusy);
        }

        // A reclaim — a previous holder whose stored expiry had passed — is the
        // event worth seeing in a log: it re-walks the manifest from its first
        // file (#1127), and a holder that was alive and renewing means the
        // stored expiry was wrong (#1229).
        tracing::debug!(
            submission = %id,
            manifest = %manifest_id,
            worker = %worker_id,
            fencing_token = new_token,
            previous_holder = ?previous_holder,
            previous_expiry = ?previous_expiry,
            held_until = %lease_expiry,
            now = %now,
            "bulk-submit lease acquired"
        );

        let lease = ManifestLease {
            tenant,
            submission_id: id,
            manifest_id,
            worker_id: worker_id.clone(),
            lease_expiry,
            lease_duration,
            fencing_token: new_token,
            attempt: state.attempts,
        };
        self.put_lease_marker(&lease).await;
        Ok(ClaimAttempt::Claimed(lease))
    }
}

#[async_trait]
impl SubmitClaimStrategy for S3Backend {
    async fn claim_next_manifest(
        &self,
        worker_id: &WorkerId,
        lease_duration: StdDuration,
    ) -> StorageResult<Option<ManifestLease>> {
        if !self.supports_bulk_submit_worker() {
            return Ok(None);
        }

        let now = Utc::now();
        let mut queue = self.list_claim_queue().await?;
        if queue.is_empty() {
            return Ok(None);
        }

        // A tenant that already holds a live lease waits behind the tenants
        // that hold none: one tenant's slow origins cannot take every worker
        // while another tenant's manifests queue. Arrival order within each
        // group. The window is per tenant, so a long backlog hides nobody.
        let LiveLeases {
            tenants: mut busy_tenants,
            manifests: leased,
        } = self.live_leases(now).await?;
        let mut kept: HashMap<Option<String>, usize> = HashMap::new();
        queue.retain(|slot| {
            if leased.contains(&slot.manifest) {
                return false;
            }
            let count = kept.entry(slot.tenant.clone()).or_default();
            *count += 1;
            *count <= CLAIM_CANDIDATES
        });

        // First the tenants with nothing in flight. Idle workers poll on the
        // same cadence, so several of them read the same "nobody is busy" at
        // the same instant. The compare-and-swap settles it: losing one, or
        // finding the manifest already leased, means the tenant is busy now,
        // and the rest of its manifests are passed over.
        let mut waiting = Vec::new();
        while !queue.is_empty() {
            let (busy, mut idle): (Vec<QueueSlot>, Vec<QueueSlot>) =
                queue.into_iter().partition(|slot| {
                    slot.tenant
                        .as_ref()
                        .is_some_and(|tenant| busy_tenants.contains(tenant))
                });
            waiting.extend(busy);
            queue = idle.split_off(idle.len().min(CLAIM_CANDIDATES));

            for (slot, entry) in self.load_queue_batch(idle, now).await? {
                let tenant = tenant_digest(&entry.tenant_id);
                if busy_tenants.contains(&tenant) {
                    waiting.push(slot);
                    continue;
                }
                match self
                    .try_claim(&entry, worker_id, now, lease_duration)
                    .await?
                {
                    ClaimAttempt::Claimed(lease) => return Ok(Some(lease)),
                    ClaimAttempt::TenantBusy => {
                        busy_tenants.insert(tenant);
                    }
                    ClaimAttempt::Skipped => {}
                }
            }
        }

        // Only tenants with work in flight are left waiting: arrival order.
        sort_by_arrival(&mut waiting);
        while !waiting.is_empty() {
            let rest = waiting.split_off(waiting.len().min(CLAIM_CANDIDATES));
            let batch = std::mem::replace(&mut waiting, rest);
            for (_, entry) in self.load_queue_batch(batch, now).await? {
                if let ClaimAttempt::Claimed(lease) = self
                    .try_claim(&entry, worker_id, now, lease_duration)
                    .await?
                {
                    return Ok(Some(lease));
                }
            }
        }

        Ok(None)
    }

    async fn heartbeat(&self, lease: &ManifestLease) -> Result<DateTime<Utc>, LeaseError> {
        let new_expiry = lease.renewed_expiry();
        self.fenced_mutate(lease, |state| {
            state.lease_expiry = Some(new_expiry);
        })
        .await?;
        Ok(new_expiry)
    }

    async fn release(&self, lease: ManifestLease) -> StorageResult<bool> {
        // A lease we no longer hold was reclaimed or aborted under us; there is
        // nothing to give back.
        match self
            .fenced_mutate_if(
                &lease,
                |state| state.manifest.status == ManifestStatus::Processing,
                |state| {
                    state.manifest.status = ManifestStatus::Pending;
                    state.worker_id = None;
                    state.lease_expiry = None;
                    state.attempts = state.attempts.saturating_sub(1);
                },
            )
            .await
        {
            Ok(()) => {
                self.delete_lease_marker(&lease).await;
                Ok(true)
            }
            Err(LeaseError::LeaseLost { .. }) => Ok(false),
            Err(LeaseError::Storage(e)) => Err(e),
        }
    }
}

impl S3Backend {
    /// Counts submissions with work in flight, for one tenant or, with
    /// `None`, across all tenants.
    async fn active_submission_count(&self, tenant_id: Option<&str>) -> StorageResult<u64> {
        if !self.supports_bulk_submit_worker() {
            return Ok(0);
        }
        // Counted from the worker index rather than by listing `bulk/submit/`,
        // whose prefix also contains every archived NDJSON line and entry
        // result. Submissions written before the index existed carry no entry
        // and so do not count toward the cap; that under-counts an old backlog
        // rather than wrongly rejecting new work.
        let open: Vec<SubmitIndexEntry> = self
            .list_index_entries(REGISTRY_NAMESPACE)
            .await?
            .into_iter()
            .filter(|entry| {
                tenant_id.is_none_or(|tenant_id| entry.tenant_id == tenant_id)
                    && matches!(
                        entry.status,
                        Some(SubmissionStatus::InProgress | SubmissionStatus::Complete)
                    )
            })
            .collect();
        if open.is_empty() {
            return Ok(0);
        }
        // The claim queue holds one entry per pending/processing manifest, so
        // queue presence is "work in flight", for a `complete` submission as
        // much as an open one: the kick-off that closed it may have queued a
        // manifest in the same request. An open submission with no queue
        // entry counts only while it has no manifests at all (awaiting its
        // first kick-off); with every manifest terminal it is drained and
        // holds no slot. A closed one with no queue entry never counts.
        let queued: std::collections::HashSet<(String, String, String)> = self
            .list_index_entries(QUEUE_NAMESPACE)
            .await?
            .into_iter()
            .filter(|entry| tenant_id.is_none_or(|tenant_id| entry.tenant_id == tenant_id))
            .map(|entry| (entry.tenant_id, entry.submitter, entry.submission_id))
            .collect();
        let mut active = 0u64;
        for entry in open {
            if queued.contains(&(
                entry.tenant_id.clone(),
                entry.submitter.clone(),
                entry.submission_id.clone(),
            )) {
                active += 1;
                continue;
            }
            if entry.status != Some(SubmissionStatus::InProgress) {
                continue;
            }
            let tenant = tenant_from_id(&entry.tenant_id);
            let id = SubmissionId::new(entry.submitter, entry.submission_id);
            if self.list_manifests(&tenant, &id).await?.is_empty() {
                active += 1;
            }
        }
        Ok(active)
    }
}

#[async_trait]
impl SubmitWorkerStorage for S3Backend {
    async fn get_manifest_for_worker(
        &self,
        lease: &ManifestLease,
    ) -> Result<ManifestWorkerView, LeaseError> {
        let location = self
            .tenant_location(&lease.tenant)
            .map_err(LeaseError::Storage)?;
        let (state, _) = self
            .load_manifest_for_cas(&location, &lease.submission_id, &lease.manifest_id)
            .await
            .map_err(LeaseError::Storage)?
            .ok_or_else(|| lease_lost(lease))?;
        if !holds_lease(&state, lease) {
            return Err(lease_lost(lease));
        }
        let submission_key = location.keyspace.submit_state_key(
            &lease.submission_id.submitter,
            &lease.submission_id.submission_id,
        );
        let owner_subject = self
            .get_json_object::<super::models::SubmissionState>(&location.bucket, &submission_key)
            .await
            .map_err(LeaseError::Storage)?
            .and_then(|(submission, _)| submission.owner_subject);

        // Sealed at rest (GHSA-g93p-8hm6-4f25); a value that does not open
        // fails the manifest rather than fetching without it. A state object
        // written before sealing carries the values in the clear instead.
        let sealed = state.sealed_file_request_headers.is_some()
            || state.sealed_file_encryption_key.is_some();
        let mut secrets = bulk_submit_secrets::open_fetch_secrets(
            &fetch_secret_scope(&lease.tenant, &lease.submission_id, &lease.manifest_id),
            state.sealed_file_request_headers.as_deref(),
            state.sealed_file_encryption_key.as_deref(),
        );
        if !sealed {
            secrets.file_request_headers = state.file_request_headers;
            secrets.file_encryption_key = state.file_encryption_key;
        }

        Ok(ManifestWorkerView {
            manifest_id: lease.manifest_id.clone(),
            manifest_url: state.manifest.manifest_url.clone(),
            fhir_base_url: state.fhir_base_url.clone(),
            fhir_version: fhir_version_from_output_format(state.output_format.as_deref()),
            output_format: state.output_format,
            file_request_headers: secrets.file_request_headers,
            oauth_metadata_urls: state.oauth_metadata_urls,
            file_encryption_key: secrets.file_encryption_key,
            import_directives: state.import_directives,
            metadata: state.submission_metadata,
            last_processed_line: state.last_processed_line,
            file_resume_lines: Vec::new(),
            completed_output_files: state.completed_output_files,
            owner_subject,
            fetch_secrets_error: secrets.error,
        })
    }

    async fn mark_manifest_processing(&self, lease: &ManifestLease) -> Result<(), LeaseError> {
        self.fenced_mutate(lease, |state| {
            state.manifest.status = ManifestStatus::Processing;
        })
        .await
    }

    async fn add_manifest_progress(
        &self,
        lease: &ManifestLease,
        processed_delta: u64,
        failed_delta: u64,
        lines_delta: u64,
    ) -> Result<(), LeaseError> {
        self.fenced_mutate(lease, |state| {
            state.manifest.processed_entries += processed_delta;
            state.manifest.failed_entries += failed_delta;
            state.last_processed_line += lines_delta;
        })
        .await
    }

    async fn update_manifest_bytes(
        &self,
        lease: &ManifestLease,
        bytes_processed: u64,
        bytes_total: u64,
    ) -> Result<(), LeaseError> {
        self.fenced_mutate(lease, |state| {
            state.manifest.bytes_processed = state.manifest.bytes_processed.max(bytes_processed);
            state.manifest.bytes_total = state.manifest.bytes_total.max(bytes_total);
        })
        .await
    }

    async fn update_manifest_phase(
        &self,
        lease: &ManifestLease,
        phase: ManifestPhase,
        files_done: u64,
        files_total: u64,
    ) -> Result<(), LeaseError> {
        // Overwritten, not maxed like the byte counters: `files_done` restarts
        // at zero when the worker moves from `sizing` to `downloading`, so a
        // monotonic update would pin it at the previous phase's total.
        self.fenced_mutate(lease, |state| {
            state.manifest.phase = Some(phase);
            state.manifest.files_done = files_done;
            state.manifest.files_total = files_total;
        })
        .await
    }

    async fn record_output_file_done(
        &self,
        lease: &ManifestLease,
        file_url: &str,
    ) -> Result<(), LeaseError> {
        self.fenced_mutate(lease, |state| {
            if !state
                .completed_output_files
                .iter()
                .any(|url| url == file_url)
            {
                state.completed_output_files.push(file_url.to_string());
                state.attempts = 0;
            }
        })
        .await
    }

    async fn record_submit_file(
        &self,
        lease: &ManifestLease,
        file: &SubmitFileRecord,
    ) -> Result<(), LeaseError> {
        let location = self
            .tenant_location(&lease.tenant)
            .map_err(LeaseError::Storage)?;
        let (state, _) = self
            .load_manifest_for_cas(&location, &lease.submission_id, &lease.manifest_id)
            .await
            .map_err(LeaseError::Storage)?
            .ok_or_else(|| lease_lost(lease))?;
        if !holds_lease(&state, lease) {
            return Err(lease_lost(lease));
        }

        let row = SubmitFileRow {
            manifest_url: file.manifest_url.clone(),
            file_type: file.file_type.clone(),
            resource_type: file.resource_type.clone(),
            part_index: file.part_index,
            fencing_token: lease.fencing_token,
            manifest_id: Some(lease.manifest_id.clone()),
            legacy_locator: false,
            file_path: file.file_path.clone(),
            line_count: file.line_count,
            byte_count: file.byte_count,
            count_severity: file.count_severity.clone(),
        };
        let key = location.keyspace.submit_file_key(
            &lease.submission_id.submitter,
            &lease.submission_id.submission_id,
            &lease.manifest_id,
            &file.file_type,
            file.resource_type.as_deref(),
            file.part_index,
            lease.fencing_token,
        );
        // The key carries the artifact's full identity, so an overwrite is the
        // idempotent retry this method promises.
        let payload = self
            .serialize_json(&SubmitFileRowRecord::from(&row))
            .map_err(LeaseError::Storage)?;
        self.put_json_object(&location.bucket, &key, &payload, None, None)
            .await
            .map_err(LeaseError::Storage)?;
        Ok(())
    }

    /// Publishes by canonical validation, then fenced per-row writes and the
    /// fenced terminal update. S3 provides no cross-object transaction; this
    /// intentionally preserves the existing non-atomic backend behavior. The
    /// rebuild marker is not kept here (see `records_index_pending`).
    async fn publish_manifest_artifacts(
        &self,
        lease: &ManifestLease,
        files: &[SubmitFileRecord],
        terminal: ManifestPublicationStatus,
        _index_pending: Option<&[String]>,
    ) -> Result<ManifestPublicationResult, LeaseError> {
        let canonical = canonical_publication_files(files).map_err(LeaseError::Storage)?;
        for file in &canonical {
            self.record_submit_file(lease, file).await?;
        }
        match terminal {
            ManifestPublicationStatus::Completed => self.finish_manifest(lease).await?,
            ManifestPublicationStatus::Failed { error_message } => {
                self.fail_manifest(lease, &error_message).await?
            }
        }
        Ok(ManifestPublicationResult::Published)
    }

    async fn finish_manifest(&self, lease: &ManifestLease) -> Result<(), LeaseError> {
        // Guarded on `processing` so a worker finishing just after an abort
        // cannot rewrite the abort's `failed` verdict back to `completed` (#968).
        self.fenced_mutate_if(lease, is_processing, |state| {
            state.manifest.status = ManifestStatus::Completed;
            state.worker_id = None;
            state.lease_expiry = None;
        })
        .await?;
        self.delete_lease_marker(lease).await;
        self.dequeue_manifest(&lease.tenant, &lease.submission_id, &lease.manifest_id)
            .await
            .map_err(LeaseError::Storage)
    }

    async fn fail_manifest(
        &self,
        lease: &ManifestLease,
        error_message: &str,
    ) -> Result<(), LeaseError> {
        let message = error_message.to_string();
        // Same `processing` guard as `finish_manifest` (#968).
        self.fenced_mutate_if(lease, is_processing, move |state| {
            state.manifest.status = ManifestStatus::Failed;
            state.error_message = Some(message.clone());
            state.worker_id = None;
            state.lease_expiry = None;
        })
        .await?;
        self.delete_lease_marker(lease).await;
        self.dequeue_manifest(&lease.tenant, &lease.submission_id, &lease.manifest_id)
            .await
            .map_err(LeaseError::Storage)
    }

    async fn set_manifest_fetch_params(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
        manifest_id: &str,
        params: ManifestFetchParams<'_>,
    ) -> StorageResult<()> {
        let location = self.tenant_location(tenant)?;
        // Never stored in the clear (GHSA-g93p-8hm6-4f25).
        let sealed = bulk_submit_secrets::seal_fetch_secrets(
            &fetch_secret_scope(tenant, id, manifest_id),
            params.file_request_headers,
            params.file_encryption_key,
        )
        .map_err(|e| internal_error(format!("seal manifest fetch credentials: {e}")))?;

        for attempt in 0..CAS_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(retry_backoff(attempt - 1)).await;
            }
            let Some((mut state, etag)) = self
                .load_manifest_for_cas(&location, id, manifest_id)
                .await?
            else {
                return Err(StorageError::BulkSubmit(
                    crate::error::BulkSubmitError::ManifestNotFound {
                        submission_id: id.submission_id.clone(),
                        manifest_id: manifest_id.to_string(),
                    },
                ));
            };

            state.fhir_base_url = params.fhir_base_url.map(str::to_string);
            state.output_format = params.output_format.map(str::to_string);
            state.file_request_headers = Vec::new();
            state.sealed_file_request_headers = sealed.file_request_headers.clone();
            state.oauth_metadata_urls = params.oauth_metadata_urls.to_vec();
            state.file_encryption_key = None;
            state.sealed_file_encryption_key = sealed.file_encryption_key.clone();
            state.import_directives = params.import_directives.to_vec();
            state.submission_metadata = params.metadata.to_vec();

            if self
                .save_manifest_if_unchanged(&location, id, &state, etag.as_deref())
                .await?
            {
                return Ok(());
            }
        }

        Err(internal_error(format!(
            "manifest {manifest_id} of submission {id} could not be updated after \
             {CAS_ATTEMPTS} compare-and-swap attempts"
        )))
    }

    async fn replace_manifest_by_url(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
        manifest_url: &str,
    ) -> StorageResult<Vec<String>> {
        let location = self.tenant_location(tenant)?;
        let mut superseded = Vec::new();

        for candidate in self.list_manifest_states(&location, id).await? {
            if candidate.manifest.manifest_url.as_deref() != Some(manifest_url) {
                continue;
            }
            let manifest_id = candidate.manifest.manifest_id.clone();
            if candidate.manifest.status != ManifestStatus::Replaced {
                superseded.push(manifest_id.clone());
            }

            // Re-read under compare-and-swap: a worker may be mid-manifest, and
            // writing the copy listed above would roll its progress back.
            for attempt in 0..CAS_ATTEMPTS {
                if attempt > 0 {
                    tokio::time::sleep(retry_backoff(attempt - 1)).await;
                }
                let Some((mut state, etag)) = self
                    .load_manifest_for_cas(&location, id, &manifest_id)
                    .await?
                else {
                    break;
                };
                state.manifest.status = ManifestStatus::Replaced;
                state.worker_id = None;
                state.lease_expiry = None;
                if self
                    .save_manifest_if_unchanged(&location, id, &state, etag.as_deref())
                    .await?
                {
                    break;
                }
            }

            // A replaced manifest is no longer work.
            self.dequeue_manifest(tenant, id, &manifest_id).await?;
        }

        Ok(superseded)
    }

    async fn set_submission_kickoff_meta(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
        owner_subject: Option<&str>,
        request_url: &str,
        requires_access_token: bool,
    ) -> StorageResult<()> {
        let owner_subject = owner_subject.map(str::to_string);
        let request_url = request_url.to_string();
        let status = self
            .submission_cas(tenant, id, move |state| {
                state.owner_subject = owner_subject.clone();
                state.request_url = Some(request_url.clone());
                state.requires_access_token = Some(requires_access_token);
                state.summary.status
            })
            .await?;
        self.touch_submit_registry(tenant, id, status).await
    }

    async fn ensure_poll_token(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<String> {
        let minted = Uuid::new_v4().to_string();
        // The CAS is what makes this idempotent: a concurrent caller that got
        // there first has already written its token, and we return that one.
        let token = self
            .submission_cas(tenant, id, |state| {
                state
                    .poll_token
                    .get_or_insert_with(|| minted.clone())
                    .clone()
            })
            .await?;

        self.put_index_entry(
            TOKEN_NAMESPACE,
            &submit_index_object_id(&[&token]),
            &SubmitIndexEntry {
                tenant_id: tenant.tenant_id().as_str().to_string(),
                submitter: id.submitter.clone(),
                submission_id: id.submission_id.clone(),
                manifest_id: None,
                added_at: None,
                updated_at: Some(Utc::now()),
                status: None,
            },
        )
        .await?;
        Ok(token)
    }

    async fn resolve_poll_token(&self, token: &str) -> StorageResult<Option<PollTokenTarget>> {
        if !self.supports_bulk_submit_worker() {
            return Ok(None);
        }
        let location = self.submit_index_location()?;
        let key = location
            .keyspace
            .submit_index_key(TOKEN_NAMESPACE, &submit_index_object_id(&[token]));
        let Some((entry, _)) = self
            .get_json_object::<SubmitIndexEntry>(&location.bucket, &key)
            .await?
        else {
            return Ok(None);
        };

        let tenant = tenant_from_id(&entry.tenant_id);
        let id = SubmissionId::new(entry.submitter.clone(), entry.submission_id.clone());

        // The submission object is the source of truth for both the token and
        // the owner: an index entry left behind by a cleared token must not keep
        // resolving, and the owner must not be read from the index, which the
        // ownership check would then be trusting to be in sync.
        let tenant_location = self.tenant_location(&tenant)?;
        let state_key = tenant_location
            .keyspace
            .submit_state_key(&id.submitter, &id.submission_id);
        let Some((state, _)) = self
            .get_json_object::<super::models::SubmissionState>(&tenant_location.bucket, &state_key)
            .await?
        else {
            return Ok(None);
        };
        if state.poll_token.as_deref() != Some(token) {
            return Ok(None);
        }

        Ok(Some(PollTokenTarget {
            tenant,
            submission_id: id,
            owner_subject: state.owner_subject,
        }))
    }

    async fn clear_poll_token(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<()> {
        let cleared = self
            .submission_cas(tenant, id, |state| state.poll_token.take())
            .await?;
        if let Some(token) = cleared {
            self.delete_index_entry(TOKEN_NAMESPACE, &submit_index_object_id(&[&token]))
                .await?;
        }
        Ok(())
    }

    async fn list_submit_files(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<Vec<SubmitFileRow>> {
        let location = self.tenant_location(tenant)?;
        let prefix = location
            .keyspace
            .submit_files_prefix(&id.submitter, &id.submission_id);

        let mut rows = Vec::new();
        for object in self.list_objects_all(&location.bucket, &prefix).await? {
            if !object.key.ends_with(".json") {
                continue;
            }
            if let Some((record, _)) = self
                .get_json_object::<SubmitFileRowRecord>(&location.bucket, &object.key)
                .await?
            {
                rows.push(SubmitFileRow::from(record));
            }
        }
        // S3 lists lexicographically, which is not the order the parts were
        // written; sort so the status manifest is stable across polls.
        rows.sort_by(|a, b| {
            (
                &a.file_type,
                &a.resource_type,
                a.part_index,
                a.fencing_token,
            )
                .cmp(&(
                    &b.file_type,
                    &b.resource_type,
                    b.part_index,
                    b.fencing_token,
                ))
        });
        Ok(rows)
    }

    async fn delete_submission_artifacts(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<()> {
        let location = self.tenant_location(tenant)?;
        let prefix = location
            .keyspace
            .submit_files_prefix(&id.submitter, &id.submission_id);
        for object in self.list_objects_all(&location.bucket, &prefix).await? {
            self.client
                .delete_object(&location.bucket, &object.key)
                .await
                .map_err(|e| self.map_client_error(e))?;
        }
        // The registry entry stays: it is what lets the TTL sweep find this
        // submission again and purge it (#2280).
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
        if !self.supports_bulk_submit_worker() {
            return Ok(Vec::new());
        }
        let cutoff = now
            - chrono::Duration::from_std(ttl).unwrap_or_else(|_| chrono::Duration::seconds(86_400));

        // A manifest still pending or processing holds a queue entry, so a
        // submission with one is live work and must not be swept even when its
        // registry `updated_at` is old (the worker heartbeat does not touch it).
        let queued: std::collections::HashSet<(String, String, String)> = self
            .list_index_entries(QUEUE_NAMESPACE)
            .await?
            .into_iter()
            .map(|entry| (entry.tenant_id, entry.submitter, entry.submission_id))
            .collect();

        let mut entries: Vec<SubmitIndexEntry> = self
            .list_index_entries(REGISTRY_NAMESPACE)
            .await?
            .into_iter()
            .filter(|entry| entry.updated_at.is_some_and(|updated| updated < cutoff))
            .filter(|entry| match entry.status {
                Some(SubmissionStatus::Aborted) => true,
                // `complete` only means no further manifests will come; the
                // ones already queued can ingest for longer than the TTL.
                Some(SubmissionStatus::Complete | SubmissionStatus::InProgress) => !queued
                    .contains(&(
                        entry.tenant_id.clone(),
                        entry.submitter.clone(),
                        entry.submission_id.clone(),
                    )),
                None => false,
            })
            .collect();
        entries.sort_by_key(|entry| entry.updated_at);
        entries.truncate(limit as usize);

        Ok(entries
            .into_iter()
            .filter_map(|entry| {
                let status = entry.status?;
                Some(crate::core::bulk_submit_worker::ExpiredSubmission {
                    tenant: tenant_from_id(&entry.tenant_id),
                    id: SubmissionId::new(entry.submitter, entry.submission_id),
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
        if !self.supports_bulk_submit_worker() {
            return Ok(false);
        }
        // The registry entry is the last thing removed, so it is both the
        // re-check (still terminal and still old) and the resume marker: a
        // purge cut short leaves it in place and the next sweep retries.
        let location = self.submit_index_location()?;
        let registry_id = Self::registry_object_id(tenant, id);
        let registry_key = location
            .keyspace
            .submit_index_key(REGISTRY_NAMESPACE, &registry_id);
        let Some((entry, _)) = self
            .get_json_object::<SubmitIndexEntry>(&location.bucket, &registry_key)
            .await?
        else {
            return Ok(false);
        };
        let terminal = matches!(
            entry.status,
            Some(SubmissionStatus::Complete | SubmissionStatus::Aborted)
        );
        if !terminal || !entry.updated_at.is_some_and(|updated| updated < cutoff) {
            return Ok(false);
        }
        // A complete submission whose manifest is still being ingested is live
        // work. Aborted ones have no such manifest: the abort failed them.
        let tenant_location = self.tenant_location(tenant)?;
        let manifest_states = self.list_manifest_states(&tenant_location, id).await?;
        if entry.status == Some(SubmissionStatus::Complete)
            && manifest_states.iter().any(|state| {
                matches!(
                    state.manifest.status,
                    ManifestStatus::Pending | ManifestStatus::Processing
                )
            })
        {
            return Ok(false);
        }

        // Index entries are derived from the submission objects, so they go
        // first; once the prefix is gone they could no longer be located.
        let state_key = tenant_location
            .keyspace
            .submit_state_key(&id.submitter, &id.submission_id);
        if let Some((state, _)) = self
            .get_json_object::<super::models::SubmissionState>(&tenant_location.bucket, &state_key)
            .await?
            && let Some(token) = state.poll_token
        {
            self.delete_index_entry(TOKEN_NAMESPACE, &submit_index_object_id(&[&token]))
                .await?;
        }
        for state in manifest_states {
            let manifest_id = &state.manifest.manifest_id;
            self.dequeue_manifest(tenant, id, manifest_id).await?;
            self.delete_index_entry(
                LEASE_NAMESPACE,
                &Self::lease_marker_id(tenant, id, manifest_id, state.fencing_token),
            )
            .await?;
        }
        let prefix = tenant_location
            .keyspace
            .submit_prefix(&id.submitter, &id.submission_id);
        self.delete_prefix(&tenant_location.bucket, &prefix).await?;
        self.delete_index_entry(REGISTRY_NAMESPACE, &registry_id)
            .await?;
        Ok(true)
    }

    async fn ensure_transaction_time(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<DateTime<Utc>> {
        let now = Utc::now();
        self.submission_cas(tenant, id, |state| {
            *state.transaction_time.get_or_insert(now)
        })
        .await
    }
}

/// Serialisable form of a [`SubmitFileRow`], which is a worker-layer type with
/// no `serde` impls of its own.
#[derive(serde::Serialize, serde::Deserialize)]
struct SubmitFileRowRecord {
    manifest_url: Option<String>,
    file_type: String,
    resource_type: Option<String>,
    part_index: u32,
    fencing_token: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    manifest_id: Option<String>,
    file_path: String,
    line_count: u64,
    byte_count: u64,
    count_severity: Option<serde_json::Value>,
}

impl From<&SubmitFileRow> for SubmitFileRowRecord {
    fn from(row: &SubmitFileRow) -> Self {
        Self {
            manifest_url: row.manifest_url.clone(),
            file_type: row.file_type.clone(),
            resource_type: row.resource_type.clone(),
            part_index: row.part_index,
            fencing_token: row.fencing_token,
            manifest_id: row.manifest_id.clone(),
            file_path: row.file_path.clone(),
            line_count: row.line_count,
            byte_count: row.byte_count,
            count_severity: row.count_severity.clone(),
        }
    }
}

impl From<SubmitFileRowRecord> for SubmitFileRow {
    fn from(record: SubmitFileRowRecord) -> Self {
        let legacy_locator = record.manifest_id.is_none();
        Self {
            manifest_url: record.manifest_url,
            file_type: record.file_type,
            resource_type: record.resource_type,
            part_index: record.part_index,
            fencing_token: record.fencing_token,
            manifest_id: record.manifest_id,
            legacy_locator,
            file_path: record.file_path,
            line_count: record.line_count,
            byte_count: record.byte_count,
            count_severity: record.count_severity,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_record_without_manifest_id_is_legacy_locator() {
        let record: SubmitFileRowRecord = serde_json::from_str(
            r#"{
                "manifest_url": "http://provider/manifest.json",
                "file_type": "output",
                "resource_type": "Patient",
                "part_index": 0,
                "fencing_token": 1,
                "file_path": "output.ndjson",
                "line_count": 1,
                "byte_count": 16,
                "count_severity": null
            }"#,
        )
        .unwrap();
        let row = SubmitFileRow::from(record);

        assert_eq!(row.manifest_id, None);
        assert!(row.legacy_locator);
    }
}
