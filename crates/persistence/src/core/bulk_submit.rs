//! Bulk submit types and traits.
//!
//! This module provides types and traits for implementing Bulk Data Submit
//! as specified in the HL7 FHIR Bulk Data Access
//! [Submit operation](https://build.fhir.org/ig/HL7/bulk-data/en/submit.html).
//!
//! # Overview
//!
//! Bulk Submit allows clients to submit large amounts of FHIR resources in NDJSON format.
//! The submission process involves:
//!
//! 1. Creating a submission
//! 2. Adding manifests (files to process)
//! 3. Processing entries from each manifest
//! 4. Completing or aborting the submission
//!
//! # Rollback Support
//!
//! Submissions track changes for potential rollback. When a submission is aborted,
//! created resources are deleted and updated resources are reverted to their
//! previous state.
//!
//! # Example
//!
//! ```ignore
//! use helios_persistence::core::bulk_submit::{
//!     BulkSubmitProvider, SubmissionId, NdjsonEntry, BulkProcessingOptions,
//! };
//!
//! async fn submit_patients<S: BulkSubmitProvider>(storage: &S, tenant: &TenantContext) {
//!     // Create a submission
//!     let sub_id = SubmissionId::generate("my-system");
//!     let summary = storage.create_submission(tenant, &sub_id, None).await.unwrap();
//!
//!     // Add a manifest
//!     let manifest = storage.add_manifest(tenant, &sub_id, None, None).await.unwrap();
//!
//!     // Process entries
//!     let entries = vec![
//!         NdjsonEntry::new(1, "Patient", serde_json::json!({"resourceType": "Patient"})),
//!     ];
//!     let results = storage.process_entries(
//!         tenant, &sub_id, &manifest.manifest_id, entries, &BulkProcessingOptions::new()
//!     ).await.unwrap();
//!
//!     // Complete the submission
//!     storage.complete_submission(tenant, &sub_id).await.unwrap();
//! }
//! ```

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::AsyncBufRead;
use uuid::Uuid;

use crate::core::bulk_submit_stream::BatchTicket;
use crate::core::storage::ResourceStorage;
use crate::error::{StorageError, StorageResult};
use crate::tenant::TenantContext;

/// Audit event helpers for bulk submit operations.
pub mod audit {
    use helios_audit::{AuditAction, AuditEventBuilder, AuditSink};

    use super::SubmissionId;

    /// Record an audit event for a bulk submit lifecycle event.
    ///
    /// Call this at submission start, completion, abort, or rollback.
    #[allow(clippy::too_many_arguments)]
    pub async fn record_submit_event(
        sink: &dyn AuditSink,
        source_observer: &str,
        agent: Option<&str>,
        tenant: Option<&str>,
        submission_id: &SubmissionId,
        phase: &str,
        outcome: &str,
        outcome_desc: Option<&str>,
    ) {
        let mut builder = AuditEventBuilder::new(source_observer)
            .event_type(
                "http://terminology.hl7.org/CodeSystem/audit-event-type",
                "object",
            )
            .action(AuditAction::Execute)
            .outcome(outcome)
            .detail("audit-operation", "bulk-import")
            .detail("submission-id", &submission_id.submission_id)
            .detail("submitter", &submission_id.submitter)
            .detail("phase", phase);
        if let Some(a) = agent {
            builder = builder.agent(a, None, true);
        }
        if let Some(t) = tenant {
            builder = builder.tenant(t);
        }
        if let Some(d) = outcome_desc {
            builder = builder.outcome_desc(d);
        }
        sink.record(builder.build()).await;
    }

    #[cfg(test)]
    mod tests {
        use helios_audit::sinks::NullSink;

        use super::*;
        use crate::core::bulk_submit::SubmissionId;

        #[tokio::test]
        async fn test_submit_event_includes_phase() {
            let sink = NullSink;
            let id = SubmissionId::new("client-a", "sub-123");
            record_submit_event(&sink, "Device/hfs", None, None, &id, "start", "0", None).await;
        }

        #[test]
        fn test_submit_event_has_details() {
            let id = SubmissionId::new("client-a", "sub-123");
            let event = AuditEventBuilder::new("Device/hfs")
                .event_type(
                    "http://terminology.hl7.org/CodeSystem/audit-event-type",
                    "object",
                )
                .action(AuditAction::Execute)
                .outcome("0")
                .detail("audit-operation", "bulk-import")
                .detail("submission-id", &id.submission_id)
                .detail("submitter", &id.submitter)
                .detail("phase", "complete")
                .build();
            let entities = event.entity.as_ref().unwrap();
            let details = entities[0].detail.as_ref().unwrap();
            assert_eq!(details.len(), 4);
            assert_eq!(details[3].r#type.value.as_deref(), Some("phase"));
        }
    }
}

/// Unique identifier for a bulk submission.
///
/// A submission is identified by the combination of a submitter identifier
/// (typically the client system) and a submission ID.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SubmissionId {
    /// The submitter identifier (e.g., client system name).
    pub submitter: String,
    /// The submission identifier.
    pub submission_id: String,
}

impl SubmissionId {
    /// Creates a new submission ID.
    pub fn new(submitter: impl Into<String>, submission_id: impl Into<String>) -> Self {
        Self {
            submitter: submitter.into(),
            submission_id: submission_id.into(),
        }
    }

    /// Generates a new submission ID with a random UUID.
    pub fn generate(submitter: impl Into<String>) -> Self {
        Self {
            submitter: submitter.into(),
            submission_id: Uuid::new_v4().to_string(),
        }
    }
}

impl std::fmt::Display for SubmissionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.submitter, self.submission_id)
    }
}

/// Status of a bulk submission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SubmissionStatus {
    /// Submission is in progress.
    InProgress,
    /// Submission has completed successfully.
    Complete,
    /// Submission was aborted.
    Aborted,
}

impl SubmissionStatus {
    /// Returns true if the submission is in a terminal state.
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Complete | Self::Aborted)
    }
}

impl std::fmt::Display for SubmissionStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InProgress => write!(f, "in-progress"),
            Self::Complete => write!(f, "complete"),
            Self::Aborted => write!(f, "aborted"),
        }
    }
}

impl std::str::FromStr for SubmissionStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "in-progress" | "in_progress" => Ok(Self::InProgress),
            "complete" => Ok(Self::Complete),
            "aborted" => Ok(Self::Aborted),
            _ => Err(format!("unknown submission status: {}", s)),
        }
    }
}

/// Status of a manifest within a submission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ManifestStatus {
    /// Manifest has been added but not yet processed.
    Pending,
    /// Manifest is currently being processed.
    Processing,
    /// Manifest has been fully processed.
    Completed,
    /// Manifest processing failed.
    Failed,
    /// Manifest was superseded by a later submission via `replacesManifestUrl`.
    Replaced,
}

impl ManifestStatus {
    /// Returns true if the manifest is in a terminal state.
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Replaced)
    }
}

impl std::fmt::Display for ManifestStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pending => write!(f, "pending"),
            Self::Processing => write!(f, "processing"),
            Self::Completed => write!(f, "completed"),
            Self::Failed => write!(f, "failed"),
            Self::Replaced => write!(f, "replaced"),
        }
    }
}

impl std::str::FromStr for ManifestStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "pending" => Ok(Self::Pending),
            "processing" => Ok(Self::Processing),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "replaced" => Ok(Self::Replaced),
            _ => Err(format!("unknown manifest status: {}", s)),
        }
    }
}

/// What a worker is doing to a manifest *before* the first NDJSON byte lands.
///
/// [`ManifestStatus::Processing`] covers the whole run, so every pre-ingest
/// step — claiming, downloading the remote Bulk Export Manifest, HEAD-ing each
/// output file to pre-size the byte denominator — used to read as a flat
/// `0%` at the status endpoint, indistinguishable from a wedged job (#953).
/// This is the vocabulary for that window: a coarse, cosmetic hint the status
/// endpoint renders only while the byte/entry counters are still zero.
///
/// Deliberately *not* folded into [`ManifestStatus`]: that enum drives lease
/// claiming, `is_terminal()`, and is persisted as a string across four
/// backends, so new variants would break `FromStr` on mixed deployments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ManifestPhase {
    /// Downloading and parsing the remote Bulk Export Manifest.
    ReadingManifest,
    /// HEAD-ing the manifest's `output` files to learn the byte denominator.
    Sizing,
    /// Ingesting the `output` files (before the first counters flush).
    Downloading,
    /// Every `output` file has been pulled to its end; what remains is the
    /// manifest's own wind-down (deleted files, receipts, artifacts, and the
    /// per-manifest reindex under deferred indexing). Reported so a poller can
    /// tell "still pulling files" from "all files in" (#1218).
    Downloaded,
}

impl std::fmt::Display for ManifestPhase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ReadingManifest => write!(f, "reading-manifest"),
            Self::Sizing => write!(f, "sizing"),
            Self::Downloading => write!(f, "downloading"),
            Self::Downloaded => write!(f, "downloaded"),
        }
    }
}

impl std::str::FromStr for ManifestPhase {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "reading-manifest" | "reading_manifest" => Ok(Self::ReadingManifest),
            "sizing" => Ok(Self::Sizing),
            "downloading" => Ok(Self::Downloading),
            "downloaded" => Ok(Self::Downloaded),
            _ => Err(format!("unknown manifest phase: {}", s)),
        }
    }
}

/// A manifest within a submission.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmissionManifest {
    /// Unique manifest ID within the submission.
    pub manifest_id: String,
    /// Optional URL where the manifest data was fetched from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest_url: Option<String>,
    /// URL of the manifest this replaces, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replaces_manifest_url: Option<String>,
    /// Current processing status.
    pub status: ManifestStatus,
    /// When the manifest was added.
    pub added_at: DateTime<Utc>,
    /// Total number of entries in the manifest.
    pub total_entries: u64,
    /// Number of entries processed so far.
    pub processed_entries: u64,
    /// Number of entries that failed processing.
    pub failed_entries: u64,
    /// When the claiming worker's lease expires, for `processing` manifests.
    /// A lease long past expiry with the manifest still `processing` means the
    /// worker stopped heartbeating and no healthy worker reclaimed it — the
    /// stall signal the status poll surfaces (#646).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_expiry: Option<DateTime<Utc>>,
    /// Bytes consumed so far across the manifest's files — the status
    /// endpoint's real percentage while a file streams in.
    #[serde(default)]
    pub bytes_processed: u64,
    /// Summed advertised size of the files opened so far; `0` when no file
    /// carried a length, which degrades the status to count-only progress.
    #[serde(default)]
    pub bytes_total: u64,
    /// Coarse pre-ingest phase the claiming worker last reported (#953).
    /// `None` before a worker claims the manifest, and left as-is (stale but
    /// harmless) once the byte/entry counters take over the status text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<ManifestPhase>,
    /// Files finished in the current [`Self::phase`] (sized, or opened).
    #[serde(default)]
    pub files_done: u64,
    /// Files the current [`Self::phase`] has to get through — the manifest's
    /// `output` count; `0` while that is not yet known.
    #[serde(default)]
    pub files_total: u64,
}

impl SubmissionManifest {
    /// Creates a new manifest.
    pub fn new(manifest_id: impl Into<String>) -> Self {
        Self {
            manifest_id: manifest_id.into(),
            manifest_url: None,
            replaces_manifest_url: None,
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
        }
    }

    /// Sets the manifest URL.
    pub fn with_url(mut self, url: impl Into<String>) -> Self {
        self.manifest_url = Some(url.into());
        self
    }

    /// Sets the replaces URL.
    pub fn with_replaces(mut self, url: impl Into<String>) -> Self {
        self.replaces_manifest_url = Some(url.into());
        self
    }
}

/// Outcome of processing a single entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BulkEntryOutcome {
    /// Entry was processed successfully.
    Success,
    /// Entry failed validation.
    ValidationError,
    /// Entry encountered a processing error.
    ProcessingError,
    /// Entry was skipped (e.g., duplicate).
    Skipped,
}

impl std::fmt::Display for BulkEntryOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Success => write!(f, "success"),
            Self::ValidationError => write!(f, "validation-error"),
            Self::ProcessingError => write!(f, "processing-error"),
            Self::Skipped => write!(f, "skipped"),
        }
    }
}

impl std::str::FromStr for BulkEntryOutcome {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "success" => Ok(Self::Success),
            "validation-error" | "validation_error" => Ok(Self::ValidationError),
            "processing-error" | "processing_error" => Ok(Self::ProcessingError),
            "skipped" => Ok(Self::Skipped),
            _ => Err(format!("unknown entry outcome: {}", s)),
        }
    }
}

/// A resource the primary committed but a secondary search index rejected
/// after retries; its entry results become `processing-error`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnindexedEntry {
    /// The resource's FHIR type.
    pub resource_type: String,
    /// The resource's id.
    pub resource_id: String,
    /// The OperationOutcome stored on every entry result of the resource.
    pub operation_outcome: Value,
}

/// Result of processing a single NDJSON entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BulkEntryResult {
    /// Line number in the NDJSON file (1-indexed).
    pub line_number: u64,
    /// Resource type of the entry.
    pub resource_type: String,
    /// Resource ID if successfully processed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource_id: Option<String>,
    /// Whether a new resource was created (vs updated).
    pub created: bool,
    /// Whether a success left an existing resource untouched because the
    /// submitted content matched what was already stored (opt-in
    /// [`BulkProcessingOptions::skip_unchanged`], #1127): no new version, no
    /// history row, no rollback record. Always `false` when `created` is
    /// `true`. Reported to batch observers; not persisted with the receipt.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unchanged: bool,
    /// Processing outcome.
    pub outcome: BulkEntryOutcome,
    /// OperationOutcome if there was an error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation_outcome: Option<Value>,
}

impl BulkEntryResult {
    /// Creates a success result.
    pub fn success(
        line_number: u64,
        resource_type: impl Into<String>,
        resource_id: impl Into<String>,
        created: bool,
    ) -> Self {
        Self {
            line_number,
            resource_type: resource_type.into(),
            resource_id: Some(resource_id.into()),
            created,
            unchanged: false,
            outcome: BulkEntryOutcome::Success,
            operation_outcome: None,
        }
    }

    /// Creates a success result for an existing resource the submission left
    /// untouched because its content was identical (#1127): `created` and
    /// the write are both absent, `unchanged` is `true`.
    pub fn success_unchanged(
        line_number: u64,
        resource_type: impl Into<String>,
        resource_id: impl Into<String>,
    ) -> Self {
        Self {
            unchanged: true,
            ..Self::success(line_number, resource_type, resource_id, false)
        }
    }

    /// Creates a validation error result.
    pub fn validation_error(
        line_number: u64,
        resource_type: impl Into<String>,
        outcome: Value,
    ) -> Self {
        Self {
            line_number,
            resource_type: resource_type.into(),
            resource_id: None,
            created: false,
            unchanged: false,
            outcome: BulkEntryOutcome::ValidationError,
            operation_outcome: Some(outcome),
        }
    }

    /// Creates a processing error result.
    pub fn processing_error(
        line_number: u64,
        resource_type: impl Into<String>,
        outcome: Value,
    ) -> Self {
        Self {
            line_number,
            resource_type: resource_type.into(),
            resource_id: None,
            created: false,
            unchanged: false,
            outcome: BulkEntryOutcome::ProcessingError,
            operation_outcome: Some(outcome),
        }
    }

    /// Creates a skipped result.
    pub fn skipped(line_number: u64, resource_type: impl Into<String>, reason: &str) -> Self {
        Self {
            line_number,
            resource_type: resource_type.into(),
            resource_id: None,
            created: false,
            unchanged: false,
            outcome: BulkEntryOutcome::Skipped,
            operation_outcome: Some(serde_json::json!({
                "resourceType": "OperationOutcome",
                "issue": [{
                    "severity": "information",
                    "code": "informational",
                    "diagnostics": reason
                }]
            })),
        }
    }

    /// Returns true if this was a successful outcome.
    pub fn is_success(&self) -> bool {
        self.outcome == BulkEntryOutcome::Success
    }

    /// Returns true if this was an error outcome.
    pub fn is_error(&self) -> bool {
        matches!(
            self.outcome,
            BulkEntryOutcome::ValidationError | BulkEntryOutcome::ProcessingError
        )
    }
}

/// Stored receipt identity within one tenant, submission and manifest.
/// SQL backends compare this pair using the database's ordering, not Rust's
/// string ordering. Empty file URLs and line zero are valid stored values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryResultCursor {
    /// Original input file URL, as stored by the ingestion engine.
    pub file_url: String,
    /// Line number in that file.
    pub line_number: u64,
}

/// Backend continuation for receipt traversal. Callers pass this back unchanged
/// to the same provider with the same scope, outcome filter and page limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryResultContinuation {
    /// PostgreSQL, SQLite and MongoDB continue strictly after this stored
    /// identity.
    Keyset(EntryResultCursor),
    /// Offset into a provider's own ordering. No shipped provider continues
    /// from it any more; every provider rejects it, including offset zero.
    Offset(u32),
    /// S3 continues inside its own listing of the manifest's result objects
    /// (#1715): see [`ReceiptListingCursor`]. Keyset providers reject it.
    Listing(ReceiptListingCursor),
}

/// Where an S3 receipt traversal stopped: the result-object listing page to
/// list again, the object within that page, and the entry within that
/// object. One traversal walks every result object once, in key order, so a
/// page costs one LIST and the GETs of the objects that hold its entries —
/// never a reload of the whole manifest (#1715).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptListingCursor {
    /// `ListObjectsV2` continuation token of the listing page to resume in;
    /// `None` for the first page.
    pub page_token: Option<String>,
    /// Index of the result object to resume at, within that listing page.
    pub object_index: u32,
    /// Index of the entry to resume at, within that result object.
    pub entry_index: u32,
}

/// One receipt and, when available, its original persisted identity.
#[derive(Debug, Clone)]
pub struct PagedEntryResult {
    /// The unchanged ingestion result, also used by persisted S3 objects.
    pub result: BulkEntryResult,
    /// Always present for PostgreSQL, SQLite and MongoDB. S3 omits it for
    /// receipt objects written before #2184, which kept only a digest of the
    /// original file URL, and for receipts ingested without a file URL. On S3
    /// it names the receipt's input only; the traversal resumes from its own
    /// [`EntryResultContinuation::Listing`] cursor.
    pub stored_identity: Option<EntryResultCursor>,
}

/// A bounded receipt page. Only `next == None` means traversal is complete;
/// an empty page may still carry a continuation.
#[derive(Debug, Clone)]
pub struct EntryResultPage {
    /// At most the requested page limit of receipts, already outcome-filtered.
    pub entries: Vec<PagedEntryResult>,
    /// Continuation to pass unchanged to the next request.
    pub next: Option<EntryResultContinuation>,
}

pub(crate) fn invalid_entry_result_page(message: impl Into<String>) -> StorageError {
    crate::error::ValidationError::InvalidResource {
        message: message.into(),
        details: Vec::new(),
    }
    .into()
}

/// Traverse opaque backend continuations without treating an empty page as EOF.
/// Consumers retain page boundaries for batching and choose their error policy.
pub(crate) fn entry_result_pages<F, Fut>(
    fetch: F,
) -> impl futures::Stream<Item = StorageResult<EntryResultPage>>
where
    F: FnMut(Option<EntryResultContinuation>) -> Fut,
    Fut: std::future::Future<Output = StorageResult<EntryResultPage>>,
{
    futures::stream::try_unfold(
        (fetch, None, false),
        |(mut fetch, continuation, finished)| async move {
            if finished {
                return Ok(None);
            }
            let page = fetch(continuation).await?;
            let next = page.next.clone();
            let finished = next.is_none();
            Ok(Some((page, (fetch, next, finished))))
        },
    )
}

/// Summary of a submission's status.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmissionSummary {
    /// The submission ID.
    pub id: SubmissionId,
    /// Current status.
    pub status: SubmissionStatus,
    /// When the submission was created.
    pub created_at: DateTime<Utc>,
    /// When the submission was last updated.
    pub updated_at: DateTime<Utc>,
    /// When the submission completed (if terminal).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<DateTime<Utc>>,
    /// Number of manifests in the submission.
    pub manifest_count: u32,
    /// Total entries across all manifests.
    pub total_entries: u64,
    /// Successfully processed entries.
    pub success_count: u64,
    /// Failed entries.
    pub error_count: u64,
    /// Skipped entries.
    pub skipped_count: u64,
    /// Optional metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
}

impl SubmissionSummary {
    /// Creates a new submission summary.
    pub fn new(id: SubmissionId) -> Self {
        let now = Utc::now();
        Self {
            id,
            status: SubmissionStatus::InProgress,
            created_at: now,
            updated_at: now,
            completed_at: None,
            manifest_count: 0,
            total_entries: 0,
            success_count: 0,
            error_count: 0,
            skipped_count: 0,
            metadata: None,
        }
    }

    /// Sets the metadata.
    pub fn with_metadata(mut self, metadata: Value) -> Self {
        self.metadata = Some(metadata);
        self
    }
}

/// A parsed NDJSON entry ready for processing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NdjsonEntry {
    /// Line number in the source file (1-indexed).
    pub line_number: u64,
    /// The resource type.
    pub resource_type: String,
    /// The resource ID (if present in the resource).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource_id: Option<String>,
    /// The resource content.
    pub resource: Value,
}

impl NdjsonEntry {
    /// Creates a new NDJSON entry.
    pub fn new(line_number: u64, resource_type: impl Into<String>, resource: Value) -> Self {
        let resource_type = resource_type.into();
        let resource_id = resource
            .get("id")
            .and_then(|v| v.as_str())
            .map(String::from);
        Self {
            line_number,
            resource_type,
            resource_id,
            resource,
        }
    }

    /// Parses an NDJSON line into an entry.
    pub fn parse(line_number: u64, line: &str) -> Result<Self, String> {
        let resource: Value =
            serde_json::from_str(line).map_err(|e| format!("invalid JSON: {}", e))?;

        let resource_type = resource
            .get("resourceType")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "missing resourceType".to_string())?
            .to_string();

        Ok(Self::new(line_number, resource_type, resource))
    }
}

/// The `import` directive `parameterUrl` HFS recognizes, selecting how a submitted
/// resource is applied when a resource with the same id already exists.
///
/// The Bulk Data Submit IG defines the `import` parameter as a container for
/// *pre-coordinated* processing options and leaves the vocabulary to implementers
/// ("a Data Consumer might allow the Data Provider to specify whether or not
/// existing data should be replaced with the data in the submission"). This is the
/// URL HFS publishes for that choice; its `parameterValue` is an [`ImportMode`].
pub const IMPORT_MODE_PARAMETER_URL: &str = "https://helios.software/import-mode";

/// How a submitted resource is applied when one with the same id already exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ImportMode {
    /// Last-write-wins: the submitted resource replaces the stored one wholesale.
    ///
    /// This is the default, and matches how `$bulk-submit` behaved before the
    /// `import` directive was honored.
    #[default]
    Replace,
    /// The submitted resource is merged onto the stored one with
    /// [RFC 7396 JSON Merge Patch](https://www.rfc-editor.org/rfc/rfc7396)
    /// semantics: elements absent from the submission are retained, elements
    /// present overwrite, arrays are replaced wholesale, and a `null` member
    /// removes the stored element. See [`merge_resource`].
    Merge,
}

impl ImportMode {
    /// The `parameterValue` string for this mode.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Replace => "replace",
            Self::Merge => "merge",
        }
    }

    /// Parses a `parameterValue`, returning `None` for unrecognized values.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "replace" => Some(Self::Replace),
            "merge" => Some(Self::Merge),
            _ => None,
        }
    }

    /// Resolves the mode from persisted `(parameterUrl, parameterValue)` pairs.
    ///
    /// Directives HFS does not recognize are ignored here — the kickoff handler is
    /// what rejects them (under `Prefer: handling=strict`) or logs them. The last
    /// recognized directive wins.
    pub fn from_directives(directives: &[(String, String)]) -> Self {
        directives
            .iter()
            .filter(|(url, _)| url == IMPORT_MODE_PARAMETER_URL)
            .filter_map(|(_, value)| Self::parse(value))
            .next_back()
            .unwrap_or_default()
    }
}

impl std::fmt::Display for ImportMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Merges a submitted resource onto a stored one per [`ImportMode::Merge`].
///
/// This is RFC 7396 JSON Merge Patch with one FHIR-specific guard: the stored
/// resource's `id` is always preserved, so a submission cannot re-key a resource it
/// is merging into. Note that arrays are replaced wholesale — merge patch has no
/// element-wise array semantics, and FHIR repeating elements have no reliable
/// identity to match on.
pub fn merge_resource(stored: &Value, submitted: &Value) -> Value {
    let mut merged = merge_patch(stored, submitted);
    if let (Some(obj), Some(id)) = (merged.as_object_mut(), stored.get("id")) {
        obj.insert("id".to_string(), id.clone());
    }
    merged
}

/// RFC 7396 `MergePatch(target, patch)`.
fn merge_patch(target: &Value, patch: &Value) -> Value {
    let Some(patch_obj) = patch.as_object() else {
        return patch.clone();
    };
    let mut out = match target.as_object() {
        Some(obj) => obj.clone(),
        None => serde_json::Map::new(),
    };
    for (key, value) in patch_obj {
        if value.is_null() {
            out.remove(key);
        } else {
            let target_value = out.get(key).cloned().unwrap_or(Value::Null);
            out.insert(key.clone(), merge_patch(&target_value, value));
        }
    }
    Value::Object(out)
}

/// Live byte counters for a manifest ingest in flight, shared between the
/// reader that counts consumption and the writers that persist it.
///
/// `total` stays `0` until every opened file has advertised a size, so a
/// partial total never inflates a percentage.
#[derive(Debug, Clone, Default)]
pub struct ByteProgress {
    /// Bytes the ingestion engine has consumed across the manifest's files.
    pub consumed: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Summed advertised size of the files opened so far.
    pub total: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

/// The [`StreamProcessingResult::abort_reason`] a stream carries when it
/// stopped because its [`CancelToken`] was tripped rather than because the
/// data was bad.
pub const CANCELLED_ABORT_REASON: &str = "cancelled";

/// Cooperative cancellation for a manifest ingest in flight.
///
/// Aborting a submission only stopped *future* claims: a manifest already
/// claimed ran to completion whatever the submission status said, so Abort
/// could not interrupt a large manifest (#968). The lease keeper trips this
/// token when the submission leaves an ingestable status, and the ingest
/// loops check it between batches — cancellation is therefore "stop soon",
/// bounded by one heartbeat interval plus one batch, never mid-transaction.
#[derive(Debug, Clone, Default)]
pub struct CancelToken(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl CancelToken {
    /// Creates a token that has not been tripped.
    pub fn new() -> Self {
        Self::default()
    }

    /// Asks every holder to stop at its next check point.
    pub fn cancel(&self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Returns whether cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// One ingestion batch whose writes just became durable.
///
/// Handed to a [`BatchCommitObserver`] by
/// [`BulkSubmitProvider::process_entries`] right after the batch committed.
#[derive(Debug, Clone, Copy)]
pub struct BatchCommitted<'a> {
    /// Tenant the batch was written for.
    pub tenant: &'a TenantContext,
    /// Submission the batch belongs to.
    pub submission_id: &'a SubmissionId,
    /// Manifest the batch belongs to.
    pub manifest_id: &'a str,
    /// The committed batch's entry results, in input order. Only the
    /// [`BulkEntryOutcome::Success`] ones wrote a resource; each one's
    /// [`BulkEntryResult::created`] was decided by the committing write, so a
    /// re-ingested id (a reclaimed manifest re-walking its files) reads as an
    /// update, never as a second create.
    pub results: &'a [BulkEntryResult],
    /// The resources the batch wrote, exactly as committed (version, content,
    /// timestamps), in input order of their successful entries — populated
    /// only when some observer asked for them through
    /// [`BatchCommitObserver::wants_resources`], and only by engines that hold
    /// them at commit time (SQLite, PostgreSQL). Empty otherwise: an observer
    /// that needs the content and finds this empty re-reads the successful
    /// entries' ids from the primary. Entries left
    /// [`BulkEntryResult::unchanged`] wrote nothing and are not included.
    pub resources: &'a [crate::types::StoredResource],
}

/// Told about every ingestion batch as soon as its writes are durable (#1078).
///
/// Engines call it once per committed batch — before any post-commit early
/// return such as [`crate::error::BulkSubmitError::MaxErrorsExceeded`] and before separate
/// bookkeeping statements — so committed work is reported even when the file
/// later fails, the worker's lease is lost, or the ingest is cancelled.
/// Awaited on the ingest task, between batches: the next batch does not start
/// until every observer returned. Implementations must bound their own wait
/// (a queue send under a timeout, never an unbounded flush) — a slow observer
/// stalls the writer and, with it, everything behind the database's write
/// lock, the lease heartbeat included (#1127). They must never block the
/// runtime thread either: no synchronous I/O, no blocking locks.
#[async_trait]
pub trait BatchCommitObserver: Send + Sync {
    /// A batch committed.
    async fn batch_committed(&self, batch: &BatchCommitted<'_>);

    /// Whether this observer needs [`BatchCommitted::resources`]. Engines
    /// collect the committed resources only when some observer says yes, so
    /// observers that only count entries (the default) cost no extra memory.
    fn wants_resources(&self) -> bool {
        false
    }
}

/// Shared handle to a [`BatchCommitObserver`], so [`BulkProcessingOptions`]
/// stays `Clone` and `Debug`.
#[derive(Clone)]
pub struct BatchObserverHandle(pub std::sync::Arc<dyn BatchCommitObserver>);

impl std::fmt::Debug for BatchObserverHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BatchObserverHandle(..)")
    }
}

/// Options for bulk processing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BulkProcessingOptions {
    /// Number of entries to process in a single batch/transaction.
    #[serde(default = "default_submit_batch_size")]
    pub batch_size: u32,
    /// Whether to continue processing after encountering errors.
    #[serde(default = "default_continue_on_error")]
    pub continue_on_error: bool,
    /// Maximum number of errors before aborting (0 = unlimited).
    #[serde(default)]
    pub max_errors: u32,
    /// Whether to allow updates to existing resources.
    #[serde(default = "default_allow_updates")]
    pub allow_updates: bool,
    /// How a submitted resource is applied over an existing one with the same id.
    #[serde(default)]
    pub import_mode: ImportMode,
    /// The manifest output file the processed entries come from. Part of each
    /// entry result's identity: line numbers restart per file, so without the
    /// file every file after the first collides on the stored key (#457).
    #[serde(default)]
    pub file_url: Option<String>,
    /// Bulk fast-load (#903): defer search-index and FTS writes to a
    /// post-ingest reindex. The stored resources, history, receipts, and
    /// rollback records are identical either way — only the derived search
    /// structures are rebuilt later instead of inline.
    #[serde(default)]
    pub defer_indexing: bool,
    /// Live byte counters for the manifest ingest, when the caller tracks
    /// them. Batch bookkeeping persists these alongside the entry counters —
    /// that write already wins the database's write lock between batches,
    /// where a standalone flush starves against back-to-back batch
    /// transactions on SQLite.
    #[serde(skip)]
    pub byte_progress: Option<ByteProgress>,
    /// Cooperative cancellation for the ingest in flight, when the caller
    /// offers one. Checked between batches so an aborted submission stops the
    /// manifest it already claimed instead of running it to the end (#968).
    #[serde(skip)]
    pub cancel: Option<CancelToken>,
    /// Told about every batch as soon as its writes are durable, when the
    /// caller wants per-batch reporting (see [`BatchCommitObserver`]). The
    /// submit worker uses it to feed live resource counts (#1078): reporting
    /// per committed batch keeps the figures smooth, splits creates from
    /// updates, and keeps committed work reported when the file later fails
    /// or the lease is lost.
    ///
    /// Several can be attached — live counts and, when enabled, the
    /// index-during-ingest sink (#1127) — and each is told about every batch,
    /// in the order they were attached.
    #[serde(skip)]
    pub batch_observers: Vec<BatchObserverHandle>,
    /// Leave an existing resource untouched when the submitted content is
    /// identical to what is stored, ignoring `meta.versionId` and
    /// `meta.lastUpdated` (#1127). Replaying a manifest then writes no new
    /// versions. Off by default: a replay has always produced new versions.
    #[serde(default)]
    pub skip_unchanged: bool,
    /// Lines of `file_url` an earlier run of the same manifest already
    /// committed and charged, read from its per-file progress (#1610). The
    /// stream reads past them without parsing or ingesting them: every line
    /// at or below this number is skipped. Zero resumes nothing.
    #[serde(default)]
    pub resume_after_line: u64,
    /// How many batches of one file the stream driver writes concurrently
    /// (`HFS_BULK_SUBMIT_BATCH_WRITERS`). Bounded by the engine's
    /// [`BulkSubmitProvider::max_batch_writers`] — one on SQLite — and forced
    /// to one whenever `max_errors` or `continue_on_error` can stop the
    /// stream mid-file. The engine default is one: a library caller opts in;
    /// the server defaults to four on the concurrent-writer backends. See
    /// [`crate::core::bulk_submit_stream`] for how the file watermark stays
    /// correct with several batches in flight.
    #[serde(default = "default_batch_writers")]
    pub batch_writers: u32,
    /// Longest line of an NDJSON input file the stream buffers before parsing
    /// it (`HFS_BULK_SUBMIT_MAX_LINE_BYTES`). A longer line is rejected like a
    /// malformed one, its bytes are discarded up to the next newline, and the
    /// file continues or aborts under the `max_errors` rules. Bounds the
    /// memory one provider-served line can take in the server process.
    #[serde(default = "default_max_line_bytes")]
    pub max_line_bytes: u64,
    /// Which per-entry receipts are stored (`HFS_BULK_SUBMIT_RECEIPT_MODE`).
    /// Defaults to [`BulkSubmitReceiptMode::All`]. Only the PostgreSQL backend
    /// reads it; the others store every receipt.
    #[serde(default)]
    pub receipt_mode: BulkSubmitReceiptMode,
    /// Whether per-entry rollback change records are inserted into
    /// `bulk_submission_changes` (`HFS_BULK_SUBMIT_RECORD_CHANGES`). Defaults
    /// to `true`. Only the PostgreSQL backend reads it; when `false`, no change
    /// rows are stored and rollback APIs reject the submission with a conflict.
    #[serde(
        default = "default_record_changes",
        skip_serializing_if = "record_changes_enabled"
    )]
    pub record_changes: bool,
}

fn default_submit_batch_size() -> u32 {
    100
}

/// Which per-entry receipts a bulk submission stores
/// (`HFS_BULK_SUBMIT_RECEIPT_MODE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BulkSubmitReceiptMode {
    /// A receipt for every entry: success, error and skipped.
    #[default]
    All,
    /// A receipt only for an entry that did not succeed, or that carries an
    /// `OperationOutcome`. The manifest's and the files' counters still count
    /// every entry, so the totals stay exact; what is no longer stored is
    /// which resources succeeded.
    ErrorsOnly,
}

impl BulkSubmitReceiptMode {
    /// Parses `HFS_BULK_SUBMIT_RECEIPT_MODE`: `all` or `errors_only` (also
    /// spelled `errors-only`), in any case and with surrounding whitespace.
    /// `None` for anything else.
    pub fn from_env_value(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "all" => Some(Self::All),
            "errors_only" | "errors-only" => Some(Self::ErrorsOnly),
            _ => None,
        }
    }

    /// The value `HFS_BULK_SUBMIT_RECEIPT_MODE` takes for this mode.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::ErrorsOnly => "errors_only",
        }
    }
}

impl std::fmt::Display for BulkSubmitReceiptMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Longest NDJSON line the ingest buffers before parsing it
/// (`HFS_BULK_SUBMIT_MAX_LINE_BYTES`): the REST API's default body ceiling,
/// so a single submitted resource may be as large as one the API accepts.
pub const DEFAULT_MAX_LINE_BYTES: u64 = 128 * 1024 * 1024;

fn default_max_line_bytes() -> u64 {
    DEFAULT_MAX_LINE_BYTES
}

fn default_batch_writers() -> u32 {
    1
}

fn default_continue_on_error() -> bool {
    true
}

fn default_allow_updates() -> bool {
    true
}

fn record_changes_enabled(enabled: &bool) -> bool {
    *enabled
}

fn default_record_changes() -> bool {
    true
}

impl Default for BulkProcessingOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl BulkProcessingOptions {
    /// Creates default processing options.
    pub fn new() -> Self {
        Self {
            batch_size: default_submit_batch_size(),
            continue_on_error: default_continue_on_error(),
            max_errors: 0,
            allow_updates: default_allow_updates(),
            import_mode: ImportMode::default(),
            file_url: None,
            defer_indexing: false,
            byte_progress: None,
            cancel: None,
            batch_observers: Vec::new(),
            skip_unchanged: false,
            resume_after_line: 0,
            batch_writers: default_batch_writers(),
            max_line_bytes: default_max_line_bytes(),
            receipt_mode: BulkSubmitReceiptMode::default(),
            record_changes: default_record_changes(),
        }
    }

    /// Sets which per-entry receipts are stored (see [`Self::receipt_mode`]).
    pub fn with_receipt_mode(mut self, receipt_mode: BulkSubmitReceiptMode) -> Self {
        self.receipt_mode = receipt_mode;
        self
    }

    /// Sets whether per-entry rollback change records are recorded (see
    /// [`Self::record_changes`]).
    pub fn with_record_changes(mut self, record_changes: bool) -> Self {
        self.record_changes = record_changes;
        self
    }

    /// Sets the longest NDJSON line the stream buffers (see
    /// [`Self::max_line_bytes`]). Values below 1 are treated as 1.
    pub fn with_max_line_bytes(mut self, max_line_bytes: u64) -> Self {
        self.max_line_bytes = max_line_bytes.max(1);
        self
    }

    /// Sets how many batches of one file write concurrently (see
    /// [`Self::batch_writers`]). Values below 1 are treated as 1.
    pub fn with_batch_writers(mut self, batch_writers: u32) -> Self {
        self.batch_writers = batch_writers.max(1);
        self
    }

    /// Names the manifest output file the entries come from (#457).
    pub fn with_file_url(mut self, file_url: impl Into<String>) -> Self {
        self.file_url = Some(file_url.into());
        self
    }

    /// Skips the first `line` lines of the file, which an earlier run of the
    /// manifest already committed (#1610).
    pub fn with_resume_after_line(mut self, line: u64) -> Self {
        self.resume_after_line = line;
        self
    }

    /// Defers search indexing to a post-ingest reindex (#903).
    pub fn with_defer_indexing(mut self, defer: bool) -> Self {
        self.defer_indexing = defer;
        self
    }

    /// Attaches live byte counters for batch bookkeeping to persist.
    pub fn with_byte_progress(mut self, byte_progress: ByteProgress) -> Self {
        self.byte_progress = Some(byte_progress);
        self
    }

    /// Attaches the token that lets the caller stop this ingest (#968).
    pub fn with_cancel(mut self, cancel: CancelToken) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// Adds an observer told about every committed batch (#1078). Observers
    /// already attached stay attached.
    pub fn with_batch_observer(
        mut self,
        observer: std::sync::Arc<dyn BatchCommitObserver>,
    ) -> Self {
        self.batch_observers.push(BatchObserverHandle(observer));
        self
    }

    /// Leaves content-identical resources untouched (#1127).
    pub fn with_skip_unchanged(mut self, skip_unchanged: bool) -> Self {
        self.skip_unchanged = skip_unchanged;
        self
    }

    /// Whether any attached observer wants [`BatchCommitted::resources`].
    /// Engines check it once per batch before collecting them.
    pub fn wants_committed_resources(&self) -> bool {
        self.batch_observers
            .iter()
            .any(|BatchObserverHandle(observer)| observer.wants_resources())
    }

    /// Reports a committed batch to every [`Self::batch_observers`] entry.
    ///
    /// Engines await it right after the batch's writes are durable and before
    /// any post-commit early return, passing only results whose writes
    /// committed, plus the committed resources when
    /// [`Self::wants_committed_resources`] asked for them (empty otherwise).
    /// An empty batch reports nothing.
    pub async fn notify_batch_committed(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_id: &str,
        results: &[BulkEntryResult],
        resources: &[crate::types::StoredResource],
    ) {
        if results.is_empty() {
            return;
        }
        let batch = BatchCommitted {
            tenant,
            submission_id,
            manifest_id,
            results,
            resources,
        };
        for BatchObserverHandle(observer) in &self.batch_observers {
            observer.batch_committed(&batch).await;
        }
    }

    /// Returns whether the caller has asked this ingest to stop. Ingest loops
    /// call it at a batch boundary, never mid-transaction (#968).
    pub fn is_cancelled(&self) -> bool {
        self.cancel.as_ref().is_some_and(CancelToken::is_cancelled)
    }

    /// Sets the batch size.
    pub fn with_batch_size(mut self, batch_size: u32) -> Self {
        self.batch_size = batch_size;
        self
    }

    /// Sets whether to continue on error.
    pub fn with_continue_on_error(mut self, continue_on_error: bool) -> Self {
        self.continue_on_error = continue_on_error;
        self
    }

    /// Sets the maximum number of errors.
    pub fn with_max_errors(mut self, max_errors: u32) -> Self {
        self.max_errors = max_errors;
        self
    }

    /// Sets whether updates are allowed.
    pub fn with_allow_updates(mut self, allow_updates: bool) -> Self {
        self.allow_updates = allow_updates;
        self
    }

    /// Sets how submitted resources are applied over existing ones.
    pub fn with_import_mode(mut self, import_mode: ImportMode) -> Self {
        self.import_mode = import_mode;
        self
    }

    /// Resolves the content to write for a submitted resource: [`Self::import_mode`]
    /// applied onto `stored` when the resource already exists, then empty objects,
    /// empty arrays, empty strings and `null` members removed (#2554).
    ///
    /// The submission is not cleaned before the mode is applied: under
    /// [`ImportMode::Merge`] a `null` member removes the stored element and an empty
    /// array replaces the stored one, and cleaning first would drop both requests.
    /// An empty string is merged in the same way, so it also removes the stored
    /// value.
    pub fn content_to_write(&self, stored: Option<&Value>, submitted: &Value) -> Value {
        let mut content = match (stored, self.import_mode) {
            (Some(stored), ImportMode::Merge) => merge_resource(stored, submitted),
            _ => submitted.clone(),
        };
        super::drop_empty_elements(&mut content);
        content
    }

    /// [`Self::content_to_write`] for a resource the caller owns: a new
    /// resource is cleaned in place, without a clone.
    pub fn content_to_write_owned(&self, stored: Option<&Value>, mut submitted: Value) -> Value {
        match (stored, self.import_mode) {
            (Some(stored), ImportMode::Merge) => {
                let mut content = merge_resource(stored, &submitted);
                super::drop_empty_elements(&mut content);
                content
            }
            _ => {
                super::drop_empty_elements(&mut submitted);
                submitted
            }
        }
    }

    /// Creates options for strict processing (no errors allowed).
    pub fn strict() -> Self {
        Self {
            continue_on_error: false,
            max_errors: 1,
            allow_updates: true,
            ..Self::new()
        }
    }

    /// Creates options for create-only processing.
    pub fn create_only() -> Self {
        Self {
            allow_updates: false,
            ..Self::new()
        }
    }
}

/// Type of change recorded for rollback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeType {
    /// A new resource was created.
    Create,
    /// An existing resource was updated.
    Update,
}

impl std::fmt::Display for ChangeType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Create => write!(f, "create"),
            Self::Update => write!(f, "update"),
        }
    }
}

impl std::str::FromStr for ChangeType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "create" => Ok(Self::Create),
            "update" => Ok(Self::Update),
            _ => Err(format!("unknown change type: {}", s)),
        }
    }
}

/// A change record for potential rollback.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmissionChange {
    /// Unique change ID.
    pub change_id: String,
    /// Manifest this change is associated with.
    pub manifest_id: String,
    /// Type of change.
    pub change_type: ChangeType,
    /// Resource type.
    pub resource_type: String,
    /// Resource ID.
    pub resource_id: String,
    /// Version before the change (for updates).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_version: Option<String>,
    /// Version after the change.
    pub new_version: String,
    /// Previous resource content (for updates).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_content: Option<Value>,
    /// When the change was made.
    pub changed_at: DateTime<Utc>,
}

impl SubmissionChange {
    /// Creates a change record for a create operation.
    pub fn create(
        manifest_id: impl Into<String>,
        resource_type: impl Into<String>,
        resource_id: impl Into<String>,
        new_version: impl Into<String>,
    ) -> Self {
        Self {
            // v7, not v4: `change_id` is the primary key of
            // `bulk_submission_changes`, one row per ingested entry, and a
            // random key inserts into that index at a random leaf. Time-ordered
            // ids arrive at its right-hand edge, which is already resident —
            // the same reason resource ids are v7 (see `new_resource_id`).
            change_id: Uuid::now_v7().to_string(),
            manifest_id: manifest_id.into(),
            change_type: ChangeType::Create,
            resource_type: resource_type.into(),
            resource_id: resource_id.into(),
            previous_version: None,
            new_version: new_version.into(),
            previous_content: None,
            changed_at: Utc::now(),
        }
    }

    /// Creates a change record for an update operation.
    pub fn update(
        manifest_id: impl Into<String>,
        resource_type: impl Into<String>,
        resource_id: impl Into<String>,
        previous_version: impl Into<String>,
        new_version: impl Into<String>,
        previous_content: Value,
    ) -> Self {
        Self {
            // Time-ordered, for the reason given in [`Self::create`].
            change_id: Uuid::now_v7().to_string(),
            manifest_id: manifest_id.into(),
            change_type: ChangeType::Update,
            resource_type: resource_type.into(),
            resource_id: resource_id.into(),
            previous_version: Some(previous_version.into()),
            new_version: new_version.into(),
            previous_content: Some(previous_content),
            changed_at: Utc::now(),
        }
    }
}

/// Summary of entry counts by outcome.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EntryCountSummary {
    /// Total entries.
    pub total: u64,
    /// Successful entries.
    pub success: u64,
    /// Validation errors.
    pub validation_error: u64,
    /// Processing errors.
    pub processing_error: u64,
    /// Skipped entries.
    pub skipped: u64,
}

impl EntryCountSummary {
    /// Creates an empty summary.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the total number of errors.
    pub fn error_count(&self) -> u64 {
        self.validation_error + self.processing_error
    }

    /// Increments the count for an outcome.
    pub fn increment(&mut self, outcome: BulkEntryOutcome) {
        self.total += 1;
        match outcome {
            BulkEntryOutcome::Success => self.success += 1,
            BulkEntryOutcome::ValidationError => self.validation_error += 1,
            BulkEntryOutcome::ProcessingError => self.processing_error += 1,
            BulkEntryOutcome::Skipped => self.skipped += 1,
        }
    }
}

/// Result of streaming NDJSON processing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamProcessingResult {
    /// Number of lines processed.
    pub lines_processed: u64,
    /// Entry count summary.
    pub counts: EntryCountSummary,
    /// Whether processing was aborted early.
    pub aborted: bool,
    /// Abort reason if applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub abort_reason: Option<String>,
    /// Lines the stream rejected before they ever reached a batch — malformed
    /// JSON, and resources whose type contradicts the manifest's.
    ///
    /// They are included in `counts`, but no `process_entries` call saw them,
    /// so nothing wrote them to the entry table or charged them to the
    /// manifest's `failed_entries`. The worker adds them itself, which is why
    /// they are reported separately from the failures batches already own
    /// (#969).
    #[serde(default)]
    pub unbatched_errors: u64,
}

impl StreamProcessingResult {
    /// Creates a new stream processing result.
    pub fn new() -> Self {
        Self {
            lines_processed: 0,
            counts: EntryCountSummary::new(),
            aborted: false,
            abort_reason: None,
            unbatched_errors: 0,
        }
    }

    /// Marks the result as aborted.
    pub fn aborted(mut self, reason: impl Into<String>) -> Self {
        self.aborted = true;
        self.abort_reason = Some(reason.into());
        self
    }
}

impl Default for StreamProcessingResult {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================================
// Traits
// ============================================================================

/// Provider for bulk submit operations.
///
/// This trait handles the complete lifecycle of bulk submissions including
/// creating submissions, adding manifests, processing entries, and completing
/// or aborting submissions.
#[async_trait]
pub trait BulkSubmitProvider: ResourceStorage {
    /// Creates a new submission.
    ///
    /// # Arguments
    ///
    /// * `tenant` - The tenant context
    /// * `id` - The submission identifier
    /// * `metadata` - Optional metadata to attach to the submission
    ///
    /// # Returns
    ///
    /// The submission summary.
    ///
    /// # Errors
    ///
    /// * `BulkSubmitError::DuplicateSubmission` - If a submission with this ID exists
    async fn create_submission(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
        metadata: Option<Value>,
    ) -> StorageResult<SubmissionSummary>;

    /// Gets a submission by ID.
    ///
    /// # Arguments
    ///
    /// * `tenant` - The tenant context
    /// * `id` - The submission identifier
    ///
    /// # Returns
    ///
    /// The submission summary if found.
    async fn get_submission(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<Option<SubmissionSummary>>;

    /// Gets only the current status of a submission.
    ///
    /// Backends may override this when reading a complete submission summary is
    /// materially more expensive than reading its status. The default preserves
    /// the full getter's found, missing, and error semantics.
    async fn get_submission_status(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<Option<SubmissionStatus>> {
        Ok(self
            .get_submission(tenant, id)
            .await?
            .map(|submission| submission.status))
    }

    /// Lists submissions.
    ///
    /// # Arguments
    ///
    /// * `tenant` - The tenant context
    /// * `submitter` - Optional filter by submitter
    /// * `status` - Optional filter by status
    /// * `limit` - Maximum number of results
    /// * `offset` - Offset for pagination
    ///
    /// # Returns
    ///
    /// List of submission summaries.
    async fn list_submissions(
        &self,
        tenant: &TenantContext,
        submitter: Option<&str>,
        status: Option<SubmissionStatus>,
        limit: u32,
        offset: u32,
    ) -> StorageResult<Vec<SubmissionSummary>>;

    /// Marks a submission as complete.
    ///
    /// This is a status transition only. It deliberately returns nothing:
    /// building a [`SubmissionSummary`] means aggregating every receipt row of
    /// the submission, which at corpus scale (millions of entries) took tens
    /// of seconds on every `submissionStatus=completed` kick-off — the same
    /// kick-off the Import page's *Mark completed* button sends with a 15s
    /// budget, so the transition timed out and was lost (#998). A caller that
    /// wants the counts calls [`get_submission`](Self::get_submission)
    /// afterwards and pays for them knowingly.
    ///
    /// # Arguments
    ///
    /// * `tenant` - The tenant context
    /// * `id` - The submission identifier
    ///
    /// # Errors
    ///
    /// * `BulkSubmitError::SubmissionNotFound` - If the submission doesn't exist
    /// * `BulkSubmitError::AlreadyComplete` - If already completed
    async fn complete_submission(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
    ) -> StorageResult<()>;

    /// Aborts a submission.
    ///
    /// This does NOT automatically roll back changes - use `BulkSubmitRollbackProvider`
    /// for that functionality.
    ///
    /// # Arguments
    ///
    /// * `tenant` - The tenant context
    /// * `id` - The submission identifier
    /// * `reason` - Reason for aborting
    ///
    /// # Returns
    ///
    /// The number of pending manifests that were cancelled.
    ///
    /// # Errors
    ///
    /// * `BulkSubmitError::SubmissionNotFound` - If the submission doesn't exist
    /// * `BulkSubmitError::AlreadyComplete` - If already completed
    async fn abort_submission(
        &self,
        tenant: &TenantContext,
        id: &SubmissionId,
        reason: &str,
    ) -> StorageResult<u64>;

    /// Adds a manifest to a submission.
    ///
    /// # Arguments
    ///
    /// * `tenant` - The tenant context
    /// * `submission_id` - The submission identifier
    /// * `manifest_url` - Optional URL where the manifest data came from
    /// * `replaces_manifest_url` - Optional URL of manifest this replaces
    ///
    /// # Returns
    ///
    /// The created manifest.
    ///
    /// # Errors
    ///
    /// * `BulkSubmitError::SubmissionNotFound` - If the submission doesn't exist
    /// * `BulkSubmitError::InvalidState` - If the submission is not in progress
    async fn add_manifest(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_url: Option<&str>,
        replaces_manifest_url: Option<&str>,
    ) -> StorageResult<SubmissionManifest>;

    /// Gets a manifest by ID.
    ///
    /// # Arguments
    ///
    /// * `tenant` - The tenant context
    /// * `submission_id` - The submission identifier
    /// * `manifest_id` - The manifest identifier
    ///
    /// # Returns
    ///
    /// The manifest if found.
    async fn get_manifest(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_id: &str,
    ) -> StorageResult<Option<SubmissionManifest>>;

    /// Lists manifests in a submission.
    ///
    /// # Arguments
    ///
    /// * `tenant` - The tenant context
    /// * `submission_id` - The submission identifier
    ///
    /// # Returns
    ///
    /// List of manifests.
    async fn list_manifests(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
    ) -> StorageResult<Vec<SubmissionManifest>>;

    /// Processes entries from a manifest.
    ///
    /// # Arguments
    ///
    /// * `tenant` - The tenant context
    /// * `submission_id` - The submission identifier
    /// * `manifest_id` - The manifest identifier
    /// * `entries` - The entries to process
    /// * `options` - Processing options
    ///
    /// # Returns
    ///
    /// Results for each entry.
    ///
    /// # Errors
    ///
    /// * `BulkSubmitError::SubmissionNotFound` - If the submission doesn't exist
    /// * `BulkSubmitError::ManifestNotFound` - If the manifest doesn't exist
    /// * `BulkSubmitError::MaxErrorsExceeded` - If max errors was reached
    async fn process_entries(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_id: &str,
        entries: Vec<NdjsonEntry>,
        options: &BulkProcessingOptions,
    ) -> StorageResult<Vec<BulkEntryResult>>;

    /// The most batches of one file this engine lets the stream driver write
    /// concurrently. One — the default — keeps a file's batches serial; an
    /// engine returns more only when its [`Self::process_entries_ticketed`]
    /// charges the file watermark through the ticket's ordered turn.
    fn max_batch_writers(&self) -> u32 {
        1
    }

    /// [`Self::process_entries`] for a batch that is part of a file stream
    /// with other batches possibly in flight (see
    /// [`crate::core::bulk_submit_stream`]).
    ///
    /// An engine that supports concurrent batches of one file signals
    /// [`BatchTicket::began`] once it holds every lock the batch will hold,
    /// writes the batch, and runs its charge step — file watermark, manifest
    /// counters, and the commit carrying them where the two are tied — inside
    /// the [`crate::core::bulk_submit_stream::ChargeTurn`] that
    /// [`BatchTicket::wait_charge`] grants, completing it when the charge is
    /// durable. A refused turn means an earlier batch failed: the engine must
    /// leave the watermark alone (roll back where it can) and return the error.
    ///
    /// The default takes the turn around the whole batch, which is correct
    /// for every engine but only ever contended when batches run serially —
    /// which [`Self::max_batch_writers`]' default guarantees.
    async fn process_entries_ticketed(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_id: &str,
        entries: Vec<NdjsonEntry>,
        options: &BulkProcessingOptions,
        ticket: BatchTicket,
    ) -> StorageResult<Vec<BulkEntryResult>> {
        let turn = ticket.wait_charge().await?;
        let results = self
            .process_entries(tenant, submission_id, manifest_id, entries, options)
            .await?;
        turn.complete();
        Ok(results)
    }

    /// Reads one bounded page of persisted receipts for a fixed scope and filter.
    ///
    /// Start with `continuation = None`, then pass each page's `next` unchanged
    /// until it is `None`. Keep tenant, submission, manifest, outcome filter and
    /// nonzero limit unchanged throughout that traversal. Filtering happens
    /// before limiting; a full last page may require a final empty request.
    ///
    /// PostgreSQL, SQLite and MongoDB use native keyset pagination and return
    /// every stored identity. S3 encapsulates its existing offset mechanism. A
    /// continuation of the wrong kind is an error, never a fallback request.
    ///
    /// This replaces the former `get_entry_results` offset method and is a
    /// source-incompatible change to the Rust provider API. It does not change
    /// the bulk-submit HTTP protocol or serialized `BulkEntryResult` objects.
    async fn get_entry_results_page(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_id: &str,
        outcome_filter: Option<BulkEntryOutcome>,
        limit: u32,
        continuation: Option<&EntryResultContinuation>,
    ) -> StorageResult<EntryResultPage>;

    /// Gets entry counts for a manifest.
    ///
    /// # Arguments
    ///
    /// * `tenant` - The tenant context
    /// * `submission_id` - The submission identifier
    /// * `manifest_id` - The manifest identifier
    ///
    /// # Returns
    ///
    /// Entry count summary.
    async fn get_entry_counts(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_id: &str,
    ) -> StorageResult<EntryCountSummary>;

    /// Marks every entry result of `manifest_id` whose `(resource_type,
    /// resource_id)` matches one of `entries` as `processing-error`, storing
    /// that entry's OperationOutcome. Returns how many rows changed.
    ///
    /// Called before the manifest's receipt is written, for resources the
    /// primary committed but a secondary search index rejected after
    /// retries — the receipt must not claim `success` for a resource that is
    /// unsearchable. An empty `entries` list is a no-op that returns `Ok(0)`
    /// without touching storage.
    async fn mark_entries_unindexed(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_id: &str,
        entries: &[UnindexedEntry],
    ) -> StorageResult<u64>;
}

/// Provider for streaming NDJSON processing.
///
/// This trait extends `BulkSubmitProvider` with the ability to process
/// NDJSON data from an async reader stream.
#[async_trait]
pub trait StreamingBulkSubmitProvider: BulkSubmitProvider {
    /// Processes NDJSON data from a stream.
    ///
    /// # Arguments
    ///
    /// * `tenant` - The tenant context
    /// * `submission_id` - The submission identifier
    /// * `manifest_id` - The manifest identifier
    /// * `resource_type` - Expected resource type (for validation)
    /// * `reader` - Async reader providing NDJSON lines
    /// * `options` - Processing options
    ///
    /// # Returns
    ///
    /// Result of the streaming processing.
    async fn process_ndjson_stream(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_id: &str,
        resource_type: &str,
        reader: Box<dyn AsyncBufRead + Send + Unpin>,
        options: &BulkProcessingOptions,
    ) -> StorageResult<StreamProcessingResult>;
}

/// Provider for rollback of bulk submissions.
///
/// This trait extends `BulkSubmitProvider` with the ability to track and
/// rollback changes made during a submission.
#[async_trait]
pub trait BulkSubmitRollbackProvider: BulkSubmitProvider {
    /// Records a change for potential rollback.
    ///
    /// # Arguments
    ///
    /// * `tenant` - The tenant context
    /// * `submission_id` - The submission identifier
    /// * `change` - The change to record
    async fn record_change(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        change: &SubmissionChange,
    ) -> StorageResult<()>;

    /// Lists recorded changes for a submission.
    ///
    /// # Arguments
    ///
    /// * `tenant` - The tenant context
    /// * `submission_id` - The submission identifier
    /// * `limit` - Maximum number of results
    /// * `offset` - Offset for pagination
    ///
    /// # Returns
    ///
    /// List of recorded changes.
    async fn list_changes(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        limit: u32,
        offset: u32,
    ) -> StorageResult<Vec<SubmissionChange>>;

    /// Rolls back a single change.
    ///
    /// For creates: deletes the resource.
    /// For updates: restores the previous content.
    ///
    /// # Arguments
    ///
    /// * `tenant` - The tenant context
    /// * `submission_id` - The submission identifier
    /// * `change` - The change to rollback
    ///
    /// # Returns
    ///
    /// Whether the rollback was successful.
    async fn rollback_change(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        change: &SubmissionChange,
    ) -> StorageResult<bool>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn receipt_page_errors_end_traversal_without_retry() {
        use futures::StreamExt;
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = calls.clone();
        let pages = entry_result_pages(move |_| {
            observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::future::ready(Err(invalid_entry_result_page("scripted read failure")))
        });
        futures::pin_mut!(pages);
        assert!(pages.next().await.unwrap().is_err());
        assert!(pages.next().await.is_none());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn test_submission_id() {
        let id = SubmissionId::new("my-system", "sub-123");
        assert_eq!(id.submitter, "my-system");
        assert_eq!(id.submission_id, "sub-123");
        assert_eq!(id.to_string(), "my-system/sub-123");
    }

    #[test]
    fn test_submission_id_generate() {
        let id = SubmissionId::generate("my-system");
        assert_eq!(id.submitter, "my-system");
        assert!(!id.submission_id.is_empty());
    }

    #[test]
    fn test_submission_status() {
        assert!(!SubmissionStatus::InProgress.is_terminal());
        assert!(SubmissionStatus::Complete.is_terminal());
        assert!(SubmissionStatus::Aborted.is_terminal());

        let status: SubmissionStatus = "in-progress".parse().unwrap();
        assert_eq!(status, SubmissionStatus::InProgress);
    }

    #[test]
    fn test_manifest_status() {
        assert!(!ManifestStatus::Pending.is_terminal());
        assert!(!ManifestStatus::Processing.is_terminal());
        assert!(ManifestStatus::Completed.is_terminal());
        assert!(ManifestStatus::Failed.is_terminal());
    }

    #[test]
    fn test_bulk_entry_result() {
        let success = BulkEntryResult::success(1, "Patient", "pat-123", true);
        assert!(success.is_success());
        assert!(!success.is_error());
        assert!(success.created);

        let error = BulkEntryResult::validation_error(
            2,
            "Patient",
            serde_json::json!({"resourceType": "OperationOutcome"}),
        );
        assert!(!error.is_success());
        assert!(error.is_error());
    }

    #[test]
    fn test_ndjson_entry_parse() {
        let line = r#"{"resourceType":"Patient","id":"123","name":[{"family":"Smith"}]}"#;
        let entry = NdjsonEntry::parse(1, line).unwrap();

        assert_eq!(entry.line_number, 1);
        assert_eq!(entry.resource_type, "Patient");
        assert_eq!(entry.resource_id, Some("123".to_string()));
    }

    #[test]
    fn test_ndjson_entry_parse_error() {
        let result = NdjsonEntry::parse(1, "not json");
        assert!(result.is_err());

        let result = NdjsonEntry::parse(1, r#"{"id":"123"}"#);
        assert!(result.is_err()); // Missing resourceType
    }

    #[test]
    fn test_bulk_processing_options() {
        let options = BulkProcessingOptions::new()
            .with_batch_size(50)
            .with_max_errors(10)
            .with_continue_on_error(false);

        assert_eq!(options.batch_size, 50);
        assert_eq!(options.max_errors, 10);
        assert!(!options.continue_on_error);
    }

    /// #1078: the batch observer is reached through the options, survives a
    /// clone, stays out of serialization, and is not told about empty batches.
    #[tokio::test]
    async fn test_batch_observer_is_notified_through_options() {
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct Recording(Mutex<Vec<(String, String, usize)>>);
        #[async_trait]
        impl BatchCommitObserver for Recording {
            async fn batch_committed(&self, batch: &BatchCommitted<'_>) {
                self.0.lock().unwrap().push((
                    batch.tenant.tenant_id().as_str().to_string(),
                    batch.manifest_id.to_string(),
                    batch.results.len(),
                ));
            }
        }

        let recording = Arc::new(Recording::default());
        let options = BulkProcessingOptions::new()
            .with_batch_observer(recording.clone())
            .clone();
        assert!(format!("{options:?}").contains("BatchObserverHandle"));
        assert!(!options.wants_committed_resources());

        let tenant = crate::tenant::TenantContext::new(
            crate::tenant::TenantId::new("t1"),
            crate::tenant::TenantPermissions::full_access(),
        );
        let sub_id = SubmissionId::new("sys", "sub");
        let results = vec![BulkEntryResult::success(1, "Patient", "p1", true)];
        options
            .notify_batch_committed(&tenant, &sub_id, "m1", &results, &[])
            .await;
        options
            .notify_batch_committed(&tenant, &sub_id, "m1", &[], &[])
            .await;
        BulkProcessingOptions::new()
            .notify_batch_committed(&tenant, &sub_id, "m1", &results, &[])
            .await;

        assert_eq!(
            *recording.0.lock().unwrap(),
            vec![("t1".to_string(), "m1".to_string(), 1)]
        );

        let json = serde_json::to_value(&options).unwrap();
        assert!(json.get("batch_observers").is_none());
        let back: BulkProcessingOptions = serde_json::from_value(json).unwrap();
        assert!(back.batch_observers.is_empty());
    }

    /// #1127: several observers can be attached; every one hears each batch in
    /// attach order, and resources are wanted as soon as one observer asks.
    #[tokio::test]
    async fn test_every_attached_batch_observer_is_notified_in_order() {
        use std::sync::{Arc, Mutex};

        struct Named {
            name: &'static str,
            wants: bool,
            log: Arc<Mutex<Vec<(&'static str, usize)>>>,
        }
        #[async_trait]
        impl BatchCommitObserver for Named {
            async fn batch_committed(&self, batch: &BatchCommitted<'_>) {
                self.log
                    .lock()
                    .unwrap()
                    .push((self.name, batch.resources.len()));
            }
            fn wants_resources(&self) -> bool {
                self.wants
            }
        }

        let log = Arc::new(Mutex::new(Vec::new()));
        let counts = Arc::new(Named {
            name: "counts",
            wants: false,
            log: log.clone(),
        });
        let sink = Arc::new(Named {
            name: "sink",
            wants: true,
            log: log.clone(),
        });
        let options = BulkProcessingOptions::new().with_batch_observer(counts.clone());
        assert!(!options.wants_committed_resources());
        let options = options.with_batch_observer(sink);
        assert!(options.wants_committed_resources());

        let tenant = crate::tenant::TenantContext::new(
            crate::tenant::TenantId::new("t1"),
            crate::tenant::TenantPermissions::full_access(),
        );
        let sub_id = SubmissionId::new("sys", "sub");
        let results = vec![BulkEntryResult::success(1, "Patient", "p1", true)];
        let stored = vec![crate::types::StoredResource::new(
            "Patient",
            "p1",
            tenant.tenant_id().clone(),
            serde_json::json!({"resourceType": "Patient", "id": "p1"}),
            helios_fhir::FhirVersion::default(),
        )];
        options
            .notify_batch_committed(&tenant, &sub_id, "m1", &results, &stored)
            .await;
        assert_eq!(*log.lock().unwrap(), vec![("counts", 1), ("sink", 1)]);
    }

    /// #1127: `unchanged` is a success that wrote nothing, and stays out of
    /// the serialized receipt unless set.
    #[test]
    fn test_success_unchanged_result() {
        let unchanged = BulkEntryResult::success_unchanged(3, "Patient", "p1");
        assert!(unchanged.is_success());
        assert!(unchanged.unchanged);
        assert!(!unchanged.created);
        assert_eq!(serde_json::to_value(&unchanged).unwrap()["unchanged"], true);

        let written = BulkEntryResult::success(3, "Patient", "p1", false);
        assert!(!written.unchanged);
        assert!(
            serde_json::to_value(&written)
                .unwrap()
                .get("unchanged")
                .is_none()
        );
    }

    #[test]
    fn test_bulk_processing_options_strict() {
        let options = BulkProcessingOptions::strict();
        assert!(!options.continue_on_error);
        assert_eq!(options.max_errors, 1);
    }

    #[test]
    fn test_submission_change() {
        let create = SubmissionChange::create("manifest-1", "Patient", "pat-123", "1");
        assert_eq!(create.change_type, ChangeType::Create);
        assert!(create.previous_content.is_none());

        let update = SubmissionChange::update(
            "manifest-1",
            "Patient",
            "pat-123",
            "1",
            "2",
            serde_json::json!({"resourceType": "Patient"}),
        );
        assert_eq!(update.change_type, ChangeType::Update);
        assert!(update.previous_content.is_some());
    }

    #[test]
    fn test_entry_count_summary() {
        let mut counts = EntryCountSummary::new();
        counts.increment(BulkEntryOutcome::Success);
        counts.increment(BulkEntryOutcome::Success);
        counts.increment(BulkEntryOutcome::ValidationError);
        counts.increment(BulkEntryOutcome::ProcessingError);
        counts.increment(BulkEntryOutcome::Skipped);

        assert_eq!(counts.total, 5);
        assert_eq!(counts.success, 2);
        assert_eq!(counts.error_count(), 2);
        assert_eq!(counts.skipped, 1);
    }

    #[test]
    fn test_stream_processing_result() {
        let result = StreamProcessingResult::new().aborted("max errors exceeded");
        assert!(result.aborted);
        assert_eq!(result.abort_reason, Some("max errors exceeded".to_string()));
    }

    #[test]
    fn test_import_mode_parse_and_default() {
        assert_eq!(ImportMode::parse("replace"), Some(ImportMode::Replace));
        assert_eq!(ImportMode::parse("merge"), Some(ImportMode::Merge));
        assert_eq!(ImportMode::parse("Merge"), None);
        assert_eq!(ImportMode::parse("upsert"), None);
        // Absent directive → replace (the pre-existing behavior).
        assert_eq!(ImportMode::default(), ImportMode::Replace);
        assert_eq!(ImportMode::Merge.as_str(), "merge");
    }

    #[test]
    fn change_ids_share_the_process_uuid_sequence() {
        for _ in 0..1_000 {
            let before = Uuid::now_v7();
            let change = SubmissionChange::create("m", "Patient", "p", "1");
            let after = Uuid::now_v7();
            let id = Uuid::parse_str(&change.change_id).unwrap();
            assert!(before < id && id < after);
        }
    }

    #[test]
    fn default_processing_options_preserve_the_serialized_contract() {
        let value = serde_json::to_value(BulkProcessingOptions::new()).unwrap();
        assert!(value.get("record_changes").is_none());
    }

    #[test]
    fn test_submission_change_ids_are_strictly_monotonic() {
        let ids: Vec<String> = (0..5_000)
            .map(|i| {
                if i % 2 == 0 {
                    SubmissionChange::create("m1", "Patient", format!("p-{i}"), "1").change_id
                } else {
                    SubmissionChange::update(
                        "m1",
                        "Patient",
                        format!("p-{i}"),
                        "1",
                        "2",
                        serde_json::json!({"resourceType": "Patient"}),
                    )
                    .change_id
                }
            })
            .collect();
        for pair in ids.windows(2) {
            assert!(
                pair[0] < pair[1],
                "change_id must be strictly monotonic: {} >= {}",
                pair[0],
                pair[1]
            );
        }
        assert!(BulkProcessingOptions::new().record_changes);
        assert!(
            !BulkProcessingOptions::new()
                .with_record_changes(false)
                .record_changes
        );
    }

    #[test]
    fn test_receipt_mode_parse_and_default() {
        assert_eq!(BulkSubmitReceiptMode::default(), BulkSubmitReceiptMode::All);
        assert_eq!(
            BulkProcessingOptions::new().receipt_mode,
            BulkSubmitReceiptMode::All
        );
        for (raw, mode) in [
            ("all", BulkSubmitReceiptMode::All),
            ("errors_only", BulkSubmitReceiptMode::ErrorsOnly),
            ("errors-only", BulkSubmitReceiptMode::ErrorsOnly),
            (" Errors_Only ", BulkSubmitReceiptMode::ErrorsOnly),
        ] {
            assert_eq!(BulkSubmitReceiptMode::from_env_value(raw), Some(mode));
        }
        assert_eq!(BulkSubmitReceiptMode::from_env_value("errors"), None);
        assert_eq!(BulkSubmitReceiptMode::from_env_value(""), None);
        // The canonical spelling parses back to the mode it names.
        for mode in [
            BulkSubmitReceiptMode::All,
            BulkSubmitReceiptMode::ErrorsOnly,
        ] {
            assert_eq!(
                BulkSubmitReceiptMode::from_env_value(&mode.to_string()),
                Some(mode)
            );
        }
    }

    #[test]
    fn test_import_mode_from_directives() {
        let none: Vec<(String, String)> = vec![];
        assert_eq!(ImportMode::from_directives(&none), ImportMode::Replace);

        let merge = vec![(IMPORT_MODE_PARAMETER_URL.to_string(), "merge".to_string())];
        assert_eq!(ImportMode::from_directives(&merge), ImportMode::Merge);

        // Directives under other URLs never select a mode.
        let other = vec![("https://example.org/other".to_string(), "merge".to_string())];
        assert_eq!(ImportMode::from_directives(&other), ImportMode::Replace);

        // Last recognized directive wins.
        let both = vec![
            (IMPORT_MODE_PARAMETER_URL.to_string(), "merge".to_string()),
            (IMPORT_MODE_PARAMETER_URL.to_string(), "replace".to_string()),
        ];
        assert_eq!(ImportMode::from_directives(&both), ImportMode::Replace);
    }

    #[test]
    fn test_merge_resource_retains_absent_elements() {
        let stored = serde_json::json!({
            "resourceType": "Patient",
            "id": "p1",
            "name": [{"family": "Original"}],
            "gender": "female",
            "active": true
        });
        let submitted = serde_json::json!({
            "resourceType": "Patient",
            "id": "p1",
            "gender": "male"
        });
        let merged = merge_resource(&stored, &submitted);
        // Submitted element overwrites...
        assert_eq!(merged["gender"], serde_json::json!("male"));
        // ...absent elements survive (this is the whole point of merge).
        assert_eq!(merged["name"], serde_json::json!([{"family": "Original"}]));
        assert_eq!(merged["active"], serde_json::json!(true));
    }

    #[test]
    fn test_merge_resource_replaces_arrays_and_deletes_nulls() {
        let stored = serde_json::json!({
            "resourceType": "Patient",
            "id": "p1",
            "name": [{"family": "A"}, {"family": "B"}],
            "telecom": [{"system": "phone", "value": "555"}]
        });
        let submitted = serde_json::json!({
            "resourceType": "Patient",
            "name": [{"family": "C"}],
            "telecom": null
        });
        let merged = merge_resource(&stored, &submitted);
        // RFC 7396: arrays are replaced wholesale, never merged element-wise.
        assert_eq!(merged["name"], serde_json::json!([{"family": "C"}]));
        // RFC 7396: a null member removes the stored element.
        assert!(merged.get("telecom").is_none());
    }

    #[test]
    fn test_merge_resource_merges_nested_objects_and_keeps_stored_id() {
        let stored = serde_json::json!({
            "resourceType": "Observation",
            "id": "o1",
            "code": {"text": "BP", "coding": [{"code": "1234"}]},
            "status": "final"
        });
        let submitted = serde_json::json!({
            "resourceType": "Observation",
            "id": "other",
            "code": {"text": "Blood pressure"}
        });
        let merged = merge_resource(&stored, &submitted);
        assert_eq!(merged["code"]["text"], serde_json::json!("Blood pressure"));
        assert_eq!(
            merged["code"]["coding"],
            serde_json::json!([{"code": "1234"}])
        );
        assert_eq!(merged["status"], serde_json::json!("final"));
        // A submission cannot re-key the resource it merges into.
        assert_eq!(merged["id"], serde_json::json!("o1"));
    }

    #[test]
    fn test_content_to_write_follows_import_mode() {
        let stored = serde_json::json!({
            "resourceType": "Patient", "id": "p1", "gender": "female", "active": true
        });
        let submitted = serde_json::json!({"resourceType": "Patient", "id": "p1"});

        let replace = BulkProcessingOptions::new();
        assert_eq!(
            replace.content_to_write(Some(&stored), &submitted),
            submitted
        );

        let merge = BulkProcessingOptions::new().with_import_mode(ImportMode::Merge);
        let merged = merge.content_to_write(Some(&stored), &submitted);
        assert_eq!(merged["gender"], serde_json::json!("female"));
    }

    /// #2554: under merge a `null` member removes the stored element and an empty
    /// array clears the stored one; the merged result, not the submission, is what
    /// is cleaned.
    #[test]
    fn test_content_to_write_merges_before_dropping_empty_elements() {
        let stored = serde_json::json!({
            "resourceType": "Patient", "id": "p1", "gender": "female",
            "telecom": [{"system": "phone", "value": "1"}],
            "name": [{"family": "Stale"}]
        });
        let submitted = serde_json::json!({
            "resourceType": "Patient", "id": "p1",
            "telecom": null, "name": [], "address": [{}], "active": true
        });
        let merge = BulkProcessingOptions::new().with_import_mode(ImportMode::Merge);
        assert_eq!(
            merge.content_to_write(Some(&stored), &submitted),
            serde_json::json!({
                "resourceType": "Patient", "id": "p1", "gender": "female", "active": true
            })
        );
    }

    /// #2554: replace mode and new resources (either mode) are cleaned too.
    #[test]
    fn test_content_to_write_drops_empty_elements_for_replace_and_new_resources() {
        let stored = serde_json::json!({"resourceType": "Patient", "id": "p1", "gender": "female"});
        let submitted = serde_json::json!({
            "resourceType": "Patient", "id": "p1", "active": true,
            "name": [{}], "telecom": [], "gender": null
        });
        let clean = serde_json::json!({"resourceType": "Patient", "id": "p1", "active": true});
        let replace = BulkProcessingOptions::new();
        let merge = BulkProcessingOptions::new().with_import_mode(ImportMode::Merge);
        assert_eq!(replace.content_to_write(Some(&stored), &submitted), clean);
        assert_eq!(replace.content_to_write(None, &submitted), clean);
        assert_eq!(merge.content_to_write(None, &submitted), clean);
    }
}
