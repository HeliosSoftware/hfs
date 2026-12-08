//! Bulk export types and traits.
//!
//! This module provides types and traits for implementing FHIR Bulk Data Export
//! as specified in the [FHIR Bulk Data Access IG](https://hl7.org/fhir/uv/bulkdata/export.html).
//!
//! # Export Levels
//!
//! The Bulk Data Export specification supports three levels of export:
//!
//! - **System-level** (`[base]/$export`) - Exports all resources in the system
//! - **Patient-level** (`[base]/Patient/$export`) - Exports all patient compartment resources
//! - **Group-level** (`[base]/Group/[id]/$export`) - Exports resources for patients in a group
//!
//! # Example
//!
//! ```ignore
//! use helios_persistence::core::bulk_export::{
//!     BulkExportStorage, ExportRequest, ExportLevel, ExportStatus,
//! };
//!
//! async fn export_patients<S: BulkExportStorage>(storage: &S, tenant: &TenantContext) {
//!     // Start a system-level export of Patient resources
//!     let request = ExportRequest::new(ExportLevel::System)
//!         .with_types(vec!["Patient".to_string()]);
//!
//!     let job_id = storage.start_export(tenant, request).await.unwrap();
//!
//!     // Poll for completion
//!     loop {
//!         let progress = storage.get_export_status(tenant, &job_id).await.unwrap();
//!         match progress.status {
//!             ExportStatus::Complete => break,
//!             ExportStatus::Error => panic!("Export failed"),
//!             _ => tokio::time::sleep(std::time::Duration::from_secs(1)).await,
//!         }
//!     }
//!
//!     // Get the manifest
//!     let manifest = storage.get_export_manifest(tenant, &job_id).await.unwrap();
//!     for file in manifest.output {
//!         println!("Exported {} {} resources to {}", file.count, file.resource_type, file.url);
//!     }
//! }
//! ```

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::types::SearchQuery;
use uuid::Uuid;

/// Audit event helpers for bulk export operations.
pub mod audit {
    use helios_audit::{AuditAction, AuditEventBuilder, AuditSink};

    use super::ExportLevel;

    /// Record an audit event for a bulk export lifecycle event.
    ///
    /// `phase` names the lifecycle transition being recorded — `"kickoff"`,
    /// `"status"`, `"cancel"`, `"download"` from the REST surface, and
    /// `"complete"` / `"cancelled"` / `"failed"` from the export worker — and
    /// is emitted as the `bulk-export-operation` detail. Without it a completed
    /// export and a cancelled one produce indistinguishable events.
    #[allow(clippy::too_many_arguments)]
    pub async fn record_export_event(
        sink: &dyn AuditSink,
        source_observer: &str,
        agent: Option<&str>,
        tenant: Option<&str>,
        job_id: &str,
        phase: &str,
        level: &ExportLevel,
        resource_types: &[String],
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
            .detail("audit-operation", "bulk-export")
            .detail("bulk-export-operation", phase)
            .detail("job-id", job_id)
            .detail("export-level", level.to_string());
        if !resource_types.is_empty() {
            builder = builder.detail("resource-types", resource_types.join(","));
        }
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
        use super::*;
        use crate::core::bulk_export::ExportLevel;
        use crate::test_audit::{CollectorSink, detail_map};

        #[tokio::test]
        async fn test_export_event_records_job_id_and_type() {
            let sink = CollectorSink::new();
            record_export_event(
                &sink,
                "Device/hfs",
                Some("Practitioner/dr-1"),
                None,
                "job-abc",
                "kickoff",
                &ExportLevel::System,
                &["Patient".to_string()],
                "0",
                None,
            )
            .await;

            let events = sink.events();
            assert_eq!(events.len(), 1);
            assert_eq!(
                events[0]
                    .r#type
                    .code
                    .as_ref()
                    .and_then(|c| c.value.as_deref()),
                Some("object")
            );
            let details = detail_map(&events[0]);
            assert_eq!(details.get("job-id").map(String::as_str), Some("job-abc"));
            assert_eq!(
                details.get("resource-types").map(String::as_str),
                Some("Patient")
            );
        }

        /// The `phase` (`bulk-export-operation`) detail is what distinguishes a
        /// completed export from a cancelled or failed one. Without it every
        /// lifecycle event for a job is indistinguishable in the audit log.
        #[tokio::test]
        async fn test_export_phase_distinguishes_lifecycle_events() {
            let sink = CollectorSink::new();
            for (phase, outcome) in [("kickoff", "0"), ("complete", "0"), ("failed", "8")] {
                record_export_event(
                    &sink,
                    "Device/hfs",
                    Some("Practitioner/dr-1"),
                    None,
                    "job-abc",
                    phase,
                    &ExportLevel::System,
                    &[],
                    outcome,
                    None,
                )
                .await;
            }

            let phases: Vec<String> = sink
                .events()
                .iter()
                .filter_map(|e| detail_map(e).get("bulk-export-operation").cloned())
                .collect();
            assert_eq!(phases, ["kickoff", "complete", "failed"]);
        }
    }
}

use crate::error::StorageResult;
use crate::tenant::TenantContext;

/// Unique identifier for an export job.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ExportJobId(String);

impl ExportJobId {
    /// Creates a new random export job ID.
    pub fn new() -> Self {
        Self(Uuid::new_v4().to_string())
    }

    /// Creates an export job ID from an existing string.
    pub fn from_string(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Returns the ID as a string reference.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for ExportJobId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for ExportJobId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<String> for ExportJobId {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl From<&str> for ExportJobId {
    fn from(s: &str) -> Self {
        Self(s.to_string())
    }
}

/// Status of an export job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExportStatus {
    /// Job has been accepted but not yet started processing.
    Accepted,
    /// Job is currently processing.
    InProgress,
    /// Job has completed successfully.
    Complete,
    /// Job failed with an error.
    Error,
    /// Job was cancelled by the user.
    Cancelled,
}

impl ExportStatus {
    /// Returns true if the job is in a terminal state (complete, error, or cancelled).
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Complete | Self::Error | Self::Cancelled)
    }

    /// Returns true if the job is still active (accepted or in progress).
    pub fn is_active(&self) -> bool {
        matches!(self, Self::Accepted | Self::InProgress)
    }
}

impl std::fmt::Display for ExportStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Accepted => write!(f, "accepted"),
            Self::InProgress => write!(f, "in-progress"),
            Self::Complete => write!(f, "complete"),
            Self::Error => write!(f, "error"),
            Self::Cancelled => write!(f, "cancelled"),
        }
    }
}

impl std::str::FromStr for ExportStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "accepted" => Ok(Self::Accepted),
            "in-progress" | "in_progress" => Ok(Self::InProgress),
            "complete" => Ok(Self::Complete),
            "error" => Ok(Self::Error),
            "cancelled" => Ok(Self::Cancelled),
            _ => Err(format!("unknown export status: {}", s)),
        }
    }
}

/// Level at which the export is being performed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExportLevel {
    /// System-level export (`[base]/$export`).
    System,
    /// Patient-level export (`[base]/Patient/$export`).
    Patient,
    /// Group-level export (`[base]/Group/[id]/$export`).
    Group {
        /// The group ID to export.
        group_id: String,
    },
}

impl ExportLevel {
    /// Creates a system-level export.
    pub fn system() -> Self {
        Self::System
    }

    /// Creates a patient-level export.
    pub fn patient() -> Self {
        Self::Patient
    }

    /// Creates a group-level export for the given group ID.
    pub fn group(group_id: impl Into<String>) -> Self {
        Self::Group {
            group_id: group_id.into(),
        }
    }
}

impl std::fmt::Display for ExportLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::System => write!(f, "system"),
            Self::Patient => write!(f, "patient"),
            Self::Group { group_id } => write!(f, "group/{}", group_id),
        }
    }
}

/// A type filter for the export request.
///
/// Type filters allow specifying FHIR search parameters that should be applied
/// when exporting a specific resource type.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypeFilter {
    /// The resource type this filter applies to.
    pub resource_type: String,
    /// The search query parameters.
    pub query: String,
    /// The filter compiled against the search parameter registry at kick-off.
    ///
    /// `None` only for jobs persisted before the filter was compiled; the
    /// worker refuses to run those rather than exporting an unfiltered set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compiled: Option<SearchQuery>,
}

impl TypeFilter {
    /// Creates a new type filter.
    pub fn new(resource_type: impl Into<String>, query: impl Into<String>) -> Self {
        Self {
            resource_type: resource_type.into(),
            query: query.into(),
            compiled: None,
        }
    }

    /// Attaches the compiled search query that the worker should execute for
    /// this filter, replacing text re-parsing at run time.
    pub fn with_compiled(mut self, query: SearchQuery) -> Self {
        self.compiled = Some(query);
        self
    }
}

/// Request parameters for starting an export job.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportRequest {
    /// The level at which to perform the export.
    pub level: ExportLevel,

    /// Resource types to export. If empty, all applicable types are exported.
    #[serde(default)]
    pub resource_types: Vec<String>,

    /// Only include resources modified at or after this time (`_since`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<DateTime<Utc>>,

    /// Only include resources modified at or before this time (`_until`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<DateTime<Utc>>,

    /// Type-specific filters to apply during export.
    #[serde(default)]
    pub type_filters: Vec<TypeFilter>,

    /// Element paths to include (`_elements`). When non-empty, exported
    /// resources are subset to these paths plus mandatory elements and tagged
    /// `SUBSETTED`.
    #[serde(default)]
    pub elements: Vec<String>,

    /// `includeAssociatedData` hint values. Parsed but currently a no-op
    /// (rejected under `Prefer: handling=strict`, ignored otherwise).
    #[serde(default)]
    pub include_associated_data: Vec<String>,

    /// Patient references restricting the export (POST `patient` parameter).
    /// Only valid for patient- and group-level exports.
    #[serde(default)]
    pub patient_refs: Vec<String>,

    /// Batch size for processing (implementation-specific).
    #[serde(default = "default_batch_size")]
    pub batch_size: u32,

    /// Output format (default: "application/fhir+ndjson").
    #[serde(default = "default_output_format")]
    pub output_format: String,

    /// The FHIR version the export runs against; it selects the
    /// CompartmentDefinition that decides Patient-compartment membership.
    #[serde(default = "helios_fhir::FhirVersion::default_enabled")]
    pub fhir_version: helios_fhir::FhirVersion,

    /// The launch patient the kick-off was confined to, when the token that
    /// started the job read any of its types through a `patient/` scope.
    /// `None` for a job started without that confinement, and for a job
    /// stored before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confined_to_patient: Option<String>,
}

fn default_batch_size() -> u32 {
    1000
}

fn default_output_format() -> String {
    "application/fhir+ndjson".to_string()
}

impl ExportRequest {
    /// Creates a new export request with the given level.
    pub fn new(level: ExportLevel) -> Self {
        Self {
            level,
            resource_types: Vec::new(),
            since: None,
            until: None,
            type_filters: Vec::new(),
            elements: Vec::new(),
            include_associated_data: Vec::new(),
            patient_refs: Vec::new(),
            batch_size: default_batch_size(),
            output_format: default_output_format(),
            fhir_version: helios_fhir::FhirVersion::default_enabled(),
            confined_to_patient: None,
        }
    }

    /// The launch patient a stored, serialized request records as its
    /// confinement ([`confined_to_patient`](Self::confined_to_patient)).
    /// `None` when the request records none or cannot be read.
    pub fn confined_patient_in(request_json: &str) -> Option<String> {
        serde_json::from_str::<Value>(request_json)
            .ok()?
            .get("confined_to_patient")?
            .as_str()
            .map(str::to_string)
    }

    /// Sets the FHIR version the export runs against.
    pub fn with_fhir_version(mut self, fhir_version: helios_fhir::FhirVersion) -> Self {
        self.fhir_version = fhir_version;
        self
    }

    /// Creates a system-level export request.
    pub fn system() -> Self {
        Self::new(ExportLevel::System)
    }

    /// Creates a patient-level export request.
    pub fn patient() -> Self {
        Self::new(ExportLevel::Patient)
    }

    /// Creates a group-level export request.
    pub fn group(group_id: impl Into<String>) -> Self {
        Self::new(ExportLevel::Group {
            group_id: group_id.into(),
        })
    }

    /// Sets the resource types to export.
    pub fn with_types(mut self, types: Vec<String>) -> Self {
        self.resource_types = types;
        self
    }

    /// Sets the since filter.
    pub fn with_since(mut self, since: DateTime<Utc>) -> Self {
        self.since = Some(since);
        self
    }

    /// Sets the until filter.
    pub fn with_until(mut self, until: DateTime<Utc>) -> Self {
        self.until = Some(until);
        self
    }

    /// Sets the `_elements` element paths.
    pub fn with_elements(mut self, elements: Vec<String>) -> Self {
        self.elements = elements;
        self
    }

    /// Sets the patient references (POST `patient` filter).
    pub fn with_patient_refs(mut self, patient_refs: Vec<String>) -> Self {
        self.patient_refs = patient_refs;
        self
    }

    /// Adds a type filter.
    pub fn with_type_filter(mut self, filter: TypeFilter) -> Self {
        self.type_filters.push(filter);
        self
    }

    /// Adds multiple type filters.
    pub fn with_type_filters(mut self, filters: Vec<TypeFilter>) -> Self {
        self.type_filters.extend(filters);
        self
    }

    /// Sets the batch size.
    pub fn with_batch_size(mut self, batch_size: u32) -> Self {
        self.batch_size = batch_size;
        self
    }

    /// Returns the group ID if this is a group-level export.
    pub fn group_id(&self) -> Option<&str> {
        match &self.level {
            ExportLevel::Group { group_id } => Some(group_id),
            _ => None,
        }
    }
}

/// Progress information for a single resource type in an export.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypeExportProgress {
    /// The resource type.
    pub resource_type: String,
    /// Total number of resources to export (may be estimated).
    pub total_count: Option<u64>,
    /// Number of resources exported so far.
    pub exported_count: u64,
    /// Number of errors encountered.
    pub error_count: u64,
    /// Current cursor state for resuming (opaque to clients).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor_state: Option<String>,
}

impl TypeExportProgress {
    /// Creates new progress tracking for a resource type.
    pub fn new(resource_type: impl Into<String>) -> Self {
        Self {
            resource_type: resource_type.into(),
            total_count: None,
            exported_count: 0,
            error_count: 0,
            cursor_state: None,
        }
    }

    /// Sets the total count.
    pub fn with_total(mut self, total: u64) -> Self {
        self.total_count = Some(total);
        self
    }

    /// Returns the progress as a percentage (0.0 to 1.0).
    pub fn progress_fraction(&self) -> Option<f64> {
        self.total_count.map(|total| {
            if total == 0 {
                1.0
            } else {
                self.exported_count as f64 / total as f64
            }
        })
    }
}

/// Overall progress of an export job.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportProgress {
    /// The job ID.
    pub job_id: ExportJobId,
    /// Current status of the job.
    pub status: ExportStatus,
    /// The export level.
    pub level: ExportLevel,
    /// Time the export was initiated.
    pub transaction_time: DateTime<Utc>,
    /// Time the export started processing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    /// Time the export completed (success, error, or cancelled).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<DateTime<Utc>>,
    /// Per-type progress information.
    pub type_progress: Vec<TypeExportProgress>,
    /// Current type being processed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_type: Option<String>,
    /// Resource types fully written so far; 0 before the worker starts.
    #[serde(default)]
    pub types_done: u32,
    /// Resource types to write in total; 0 before the worker starts.
    #[serde(default)]
    pub types_total: u32,
    /// Error message if status is Error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
}

impl ExportProgress {
    /// Creates new progress for an accepted job.
    pub fn accepted(
        job_id: ExportJobId,
        level: ExportLevel,
        transaction_time: DateTime<Utc>,
    ) -> Self {
        Self {
            job_id,
            status: ExportStatus::Accepted,
            level,
            transaction_time,
            started_at: None,
            completed_at: None,
            type_progress: Vec::new(),
            current_type: None,
            types_done: 0,
            types_total: 0,
            error_message: None,
        }
    }

    /// Returns the overall progress as a percentage (0.0 to 1.0).
    pub fn overall_progress(&self) -> f64 {
        if self.type_progress.is_empty() {
            return 0.0;
        }

        let (total_exported, total_count) = self
            .type_progress
            .iter()
            .fold((0u64, 0u64), |(exp, tot), tp| {
                (exp + tp.exported_count, tot + tp.total_count.unwrap_or(0))
            });

        if total_count == 0 {
            0.0
        } else {
            total_exported as f64 / total_count as f64
        }
    }
}

/// An output file in the export manifest.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportOutputFile {
    /// The resource type contained in this file.
    #[serde(rename = "type")]
    pub resource_type: String,
    /// URL to access the file.
    pub url: String,
    /// Number of resources in the file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<u64>,
}

impl ExportOutputFile {
    /// Creates a new output file descriptor.
    pub fn new(resource_type: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            resource_type: resource_type.into(),
            url: url.into(),
            count: None,
        }
    }

    /// Sets the count.
    pub fn with_count(mut self, count: u64) -> Self {
        self.count = Some(count);
        self
    }
}

/// The export manifest returned when an export completes.
///
/// This follows the FHIR Bulk Data Export manifest format.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportManifest {
    /// Time the export was initiated.
    #[serde(rename = "transactionTime")]
    pub transaction_time: DateTime<Utc>,
    /// The original export request URL.
    pub request: String,
    /// Whether the client should check for deleted resources.
    #[serde(rename = "requiresAccessToken")]
    pub requires_access_token: bool,
    /// Output files containing the exported resources.
    pub output: Vec<ExportOutputFile>,
    /// Output files containing OperationOutcome resources for errors.
    #[serde(default)]
    pub error: Vec<ExportOutputFile>,
    /// Files containing deleted resource references (always empty for now).
    #[serde(default)]
    pub deleted: Vec<ExportOutputFile>,
    /// Pagination links for partial manifests (always empty — `allowPartialManifests` unsupported).
    #[serde(default)]
    pub link: Vec<String>,
    /// Informational messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Extension data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extension: Option<Value>,
}

impl ExportManifest {
    /// Creates a new export manifest.
    pub fn new(transaction_time: DateTime<Utc>, request: impl Into<String>) -> Self {
        Self {
            transaction_time,
            request: request.into(),
            requires_access_token: true,
            output: Vec::new(),
            error: Vec::new(),
            deleted: Vec::new(),
            link: Vec::new(),
            message: None,
            extension: None,
        }
    }

    /// Adds an output file.
    pub fn with_output(mut self, file: ExportOutputFile) -> Self {
        self.output.push(file);
        self
    }

    /// Adds an error file.
    pub fn with_error(mut self, file: ExportOutputFile) -> Self {
        self.error.push(file);
        self
    }

    /// Sets a message.
    pub fn with_message(mut self, message: impl Into<String>) -> Self {
        self.message = Some(message.into());
        self
    }
}

/// A batch of NDJSON resources for streaming export.
#[derive(Debug, Clone)]
pub struct NdjsonBatch {
    /// The serialized NDJSON lines (one JSON object per line).
    pub lines: Vec<String>,
    /// Cursor for fetching the next batch, if any.
    pub next_cursor: Option<String>,
    /// Whether this is the last batch.
    pub is_last: bool,
}

impl NdjsonBatch {
    /// Creates a new batch.
    pub fn new(lines: Vec<String>) -> Self {
        Self {
            lines,
            next_cursor: None,
            is_last: false,
        }
    }

    /// Creates an empty final batch.
    pub fn empty() -> Self {
        Self {
            lines: Vec::new(),
            next_cursor: None,
            is_last: true,
        }
    }

    /// Sets the next cursor.
    pub fn with_cursor(mut self, cursor: impl Into<String>) -> Self {
        self.next_cursor = Some(cursor.into());
        self
    }

    /// Marks this as the last batch.
    pub fn as_last(mut self) -> Self {
        self.is_last = true;
        self.next_cursor = None;
        self
    }

    /// Returns the number of resources in this batch.
    pub fn len(&self) -> usize {
        self.lines.len()
    }

    /// Returns true if this batch is empty.
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }
}

/// Kickoff metadata for starting an export job.
///
/// Bundles the [`ExportRequest`] (what to export) with the server-frozen
/// metadata captured once at kickoff time: `transaction_time`, the original
/// request URL, the owning principal's subject, and the FHIR version. These
/// are the single source of truth — the worker only ever reads them back.
#[derive(Debug, Clone)]
pub struct StartExportInput {
    /// What to export.
    pub request: ExportRequest,
    /// Server wall-clock frozen at kickoff (the manifest `transactionTime`).
    pub transaction_time: DateTime<Utc>,
    /// The full kickoff request URL (echoed in the manifest `request` field).
    pub request_url: String,
    /// The subject of the authenticated principal that kicked off the export.
    pub owner_subject: Option<String>,
    /// The FHIR version the export runs against.
    pub fhir_version: helios_fhir::FhirVersion,
}

/// A single entry in a [`RawExportManifest`] — carries a storage key, never a URL.
#[derive(Debug, Clone)]
pub struct RawManifestEntry {
    /// The resource type contained in this part.
    pub resource_type: String,
    /// The output-store key for this part (URL minting happens in the REST layer).
    pub key: crate::core::bulk_export_output::ExportPartKey,
    /// Number of resources in the part.
    pub count: u64,
}

/// The storage-side view of a completed export's manifest.
///
/// Carries keys rather than URLs — the REST layer mints download URLs via the
/// [`ExportOutputStore`](crate::core::bulk_export_output::ExportOutputStore)
/// and assembles the wire-format [`ExportManifest`].
#[derive(Debug, Clone)]
pub struct RawExportManifest {
    /// Server wall-clock frozen at kickoff.
    pub transaction_time: DateTime<Utc>,
    /// The original kickoff request URL.
    pub request_url: String,
    /// Current job status.
    pub status: ExportStatus,
    /// Error message if the job failed.
    pub error_message: Option<String>,
    /// Time the job completed.
    pub completed_at: Option<DateTime<Utc>>,
    /// Output parts (`file_type = "output"`).
    pub output: Vec<RawManifestEntry>,
    /// Error parts (`file_type = "error"`).
    pub errors: Vec<RawManifestEntry>,
}

/// Lightweight job metadata for authorization checks.
///
/// Returned by `get_export_job_metadata` — a single cheap row lookup the REST
/// status/cancel handlers call *before* any heavier status/manifest query.
#[derive(Debug, Clone)]
pub struct ExportJobMetadata {
    /// The job ID.
    pub job_id: ExportJobId,
    /// Current status.
    pub status: ExportStatus,
    /// The export level.
    pub level: ExportLevel,
    /// Subject of the principal that owns the job.
    pub owner_subject: Option<String>,
    /// The launch patient the kick-off was confined to, if it was.
    pub confined_to_patient: Option<String>,
    /// Server wall-clock frozen at kickoff.
    pub transaction_time: DateTime<Utc>,
    /// Time the job completed.
    pub completed_at: Option<DateTime<Utc>>,
    /// The original kickoff request URL.
    pub request_url: String,
}

/// Metadata for a single output/error file, for the download handler.
#[derive(Debug, Clone)]
pub struct ExportFileMetadata {
    /// The output-store key for this part.
    pub key: crate::core::bulk_export_output::ExportPartKey,
    /// The resource type contained in the file.
    pub resource_type: String,
    /// `"output"` or `"error"`.
    pub file_type: String,
    /// Number of resources (lines) in the file.
    pub line_count: u64,
    /// Subject of the principal that owns the job.
    pub job_owner_subject: Option<String>,
    /// The launch patient the job's kick-off was confined to, if it was.
    pub job_confined_to_patient: Option<String>,
}

/// A reference to an expired export job, for the cleanup task.
#[derive(Debug, Clone)]
pub struct ExpiredExportRef {
    /// The tenant the job belongs to.
    pub tenant: TenantContext,
    /// The expired job ID.
    pub job_id: ExportJobId,
}

// ============================================================================
// Traits
// ============================================================================

/// Storage trait for bulk export job management.
///
/// This trait handles the lifecycle of export jobs: creating, tracking,
/// completing, and cleaning up exports.
#[async_trait]
pub trait BulkExportStorage: Send + Sync {
    /// Starts a new export job.
    ///
    /// # Arguments
    ///
    /// * `tenant` - The tenant context
    /// * `input` - The kickoff metadata (request + frozen `transaction_time`,
    ///   `request_url`, `owner_subject`, `fhir_version`)
    ///
    /// # Returns
    ///
    /// The job ID for tracking the export.
    ///
    /// # Errors
    ///
    /// * `BulkExportError::TooManyConcurrentExports` - If too many exports are running
    /// * `BulkExportError::InvalidRequest` - If the request is invalid
    async fn start_export(
        &self,
        tenant: &TenantContext,
        input: StartExportInput,
    ) -> StorageResult<ExportJobId>;

    /// Gets the current status of an export job.
    ///
    /// # Arguments
    ///
    /// * `tenant` - The tenant context
    /// * `job_id` - The export job ID
    ///
    /// # Returns
    ///
    /// The current progress of the export.
    ///
    /// # Errors
    ///
    /// * `BulkExportError::JobNotFound` - If the job doesn't exist
    async fn get_export_status(
        &self,
        tenant: &TenantContext,
        job_id: &ExportJobId,
    ) -> StorageResult<ExportProgress>;

    /// Cancels an in-progress export job.
    ///
    /// # Arguments
    ///
    /// * `tenant` - The tenant context
    /// * `job_id` - The export job ID
    ///
    /// # Errors
    ///
    /// * `BulkExportError::JobNotFound` - If the job doesn't exist
    /// * `BulkExportError::InvalidJobState` - If the job is already complete
    async fn cancel_export(
        &self,
        tenant: &TenantContext,
        job_id: &ExportJobId,
    ) -> StorageResult<()>;

    /// Deletes an export job's rows (the job, its progress and its file
    /// records).
    ///
    /// Output artifacts are not touched: they live in the
    /// [`ExportOutputStore`](crate::core::bulk_export_output::ExportOutputStore),
    /// which this store does not know about, and the caller removes them with
    /// `delete_job_outputs`. A worker may still be running the job when this
    /// returns — cancellation is cooperative — so a caller tearing down a live
    /// job should sweep the outputs again after deleting the row (#1272).
    ///
    /// # Arguments
    ///
    /// * `tenant` - The tenant context
    /// * `job_id` - The export job ID
    ///
    /// # Errors
    ///
    /// * `BulkExportError::JobNotFound` - If the job doesn't exist
    async fn delete_export(
        &self,
        tenant: &TenantContext,
        job_id: &ExportJobId,
    ) -> StorageResult<()>;

    /// Gets the storage-side manifest for a completed export.
    ///
    /// Returns a [`RawExportManifest`] carrying output-store *keys* — the REST
    /// layer mints download URLs and assembles the wire-format
    /// [`ExportManifest`].
    ///
    /// # Errors
    ///
    /// * `BulkExportError::JobNotFound` - If the job doesn't exist
    async fn get_export_manifest(
        &self,
        tenant: &TenantContext,
        job_id: &ExportJobId,
    ) -> StorageResult<RawExportManifest>;

    /// Lists export jobs for a tenant.
    ///
    /// # Arguments
    ///
    /// * `tenant` - The tenant context
    /// * `include_completed` - Whether to include completed jobs
    ///
    /// # Returns
    ///
    /// List of export progress records.
    async fn list_exports(
        &self,
        tenant: &TenantContext,
        include_completed: bool,
    ) -> StorageResult<Vec<ExportProgress>>;

    /// Returns lightweight job metadata for an authorization check.
    ///
    /// Called by the REST status/cancel handlers *before* any heavier query.
    ///
    /// # Errors
    ///
    /// * `BulkExportError::JobNotFound` - If the job doesn't exist
    async fn get_export_job_metadata(
        &self,
        tenant: &TenantContext,
        job_id: &ExportJobId,
    ) -> StorageResult<ExportJobMetadata>;

    /// Returns file metadata for a single output/error part, for the download
    /// handler. `part` is the `{resource_type}-{part_index}` route segment.
    ///
    /// # Errors
    ///
    /// * `BulkExportError::JobNotFound` - If the job or part doesn't exist
    async fn get_export_file_metadata(
        &self,
        tenant: &TenantContext,
        job_id: &ExportJobId,
        part: &str,
    ) -> StorageResult<ExportFileMetadata>;

    /// Counts active (`accepted` or `in_progress`) jobs for a tenant — used to
    /// enforce the per-tenant concurrency cap at kickoff.
    async fn count_active_exports(&self, tenant: &TenantContext) -> StorageResult<u64>;

    /// Counts active (`accepted` or `in_progress`) jobs across *all* tenants —
    /// used to enforce the server-wide cap on kick-offs whose tenant is not
    /// validated by authentication.
    async fn count_active_exports_all_tenants(&self) -> StorageResult<u64>;

    /// Counts the tenant's export jobs currently in `status`.
    ///
    /// Used by the dashboard to show the running (`in-progress`) / queued
    /// (`accepted`) split. The per-tenant concurrency cap keeps using
    /// [`count_active_exports`](Self::count_active_exports).
    async fn count_exports_by_status(
        &self,
        tenant: &TenantContext,
        status: ExportStatus,
    ) -> StorageResult<u64>;

    /// Lists expired completed jobs across *all* tenants, for the cleanup task.
    ///
    /// This is intentionally cross-tenant — the cleanup task is a server-wide
    /// background job, so this is the one method that does not take a tenant.
    async fn list_expired_exports(
        &self,
        now: DateTime<Utc>,
        output_ttl: std::time::Duration,
        limit: u32,
    ) -> StorageResult<Vec<ExpiredExportRef>>;

    /// Deletes every export job of `tenant_id`, with its file and progress
    /// rows, and returns how many jobs were removed. A tenant purge calls it
    /// on the export job store as well as on the primary: on a MongoDB or S3
    /// primary the jobs live in an embedded SQLite sidecar that
    /// `purge_tenant_data` does not reach. Idempotent.
    async fn purge_tenant_exports(&self, tenant_id: &str) -> StorageResult<u64>;
}

/// Data provider for export operations.
///
/// This trait provides the data retrieval capabilities needed to perform
/// system-level exports.
#[async_trait]
pub trait ExportDataProvider: Send + Sync {
    /// Lists resource types available for export.
    ///
    /// # Arguments
    ///
    /// * `tenant` - The tenant context
    /// * `request` - The export request (used to filter by requested types)
    ///
    /// # Returns
    ///
    /// List of resource type names that should be exported.
    async fn list_export_types(
        &self,
        tenant: &TenantContext,
        request: &ExportRequest,
    ) -> StorageResult<Vec<String>>;

    /// Counts resources of a type for export.
    ///
    /// # Arguments
    ///
    /// * `tenant` - The tenant context
    /// * `request` - The export request (for filters)
    /// * `resource_type` - The resource type to count
    ///
    /// # Returns
    ///
    /// The count of resources matching the export criteria.
    async fn count_export_resources(
        &self,
        tenant: &TenantContext,
        request: &ExportRequest,
        resource_type: &str,
    ) -> StorageResult<u64>;

    /// Fetches a batch of resources for export.
    ///
    /// # Arguments
    ///
    /// * `tenant` - The tenant context
    /// * `request` - The export request (for filters)
    /// * `resource_type` - The resource type to fetch
    /// * `cursor` - Cursor from previous batch, or None for first batch
    /// * `batch_size` - Maximum number of resources to return
    ///
    /// # Returns
    ///
    /// A batch of NDJSON lines with cursor for next batch.
    async fn fetch_export_batch(
        &self,
        tenant: &TenantContext,
        request: &ExportRequest,
        resource_type: &str,
        cursor: Option<&str>,
        batch_size: u32,
    ) -> StorageResult<NdjsonBatch>;
}

/// Provider for patient compartment exports.
///
/// This trait extends `ExportDataProvider` with patient-specific capabilities
/// needed for Patient-level exports.
#[async_trait]
pub trait PatientExportProvider: ExportDataProvider {
    /// Lists patient IDs to include in the export.
    ///
    /// # Arguments
    ///
    /// * `tenant` - The tenant context
    /// * `request` - The export request
    /// * `cursor` - Cursor from previous call, or None for first call
    /// * `batch_size` - Maximum number of patient IDs to return
    ///
    /// # Returns
    ///
    /// A tuple of (patient_ids, next_cursor).
    async fn list_patient_ids(
        &self,
        tenant: &TenantContext,
        request: &ExportRequest,
        cursor: Option<&str>,
        batch_size: u32,
    ) -> StorageResult<(Vec<String>, Option<String>)>;

    /// Fetches a batch of resources from the patient compartment.
    ///
    /// # Arguments
    ///
    /// * `tenant` - The tenant context
    /// * `request` - The export request
    /// * `resource_type` - The resource type to fetch
    /// * `patient_ids` - Patient IDs whose resources to fetch
    /// * `cursor` - Cursor from previous batch, or None for first batch
    /// * `batch_size` - Maximum number of resources to return
    ///
    /// # Returns
    ///
    /// A batch of NDJSON lines with cursor for next batch.
    async fn fetch_patient_compartment_batch(
        &self,
        tenant: &TenantContext,
        request: &ExportRequest,
        resource_type: &str,
        patient_ids: &[String],
        cursor: Option<&str>,
        batch_size: u32,
    ) -> StorageResult<NdjsonBatch>;
}

/// Provider for group-level exports.
///
/// This trait extends `PatientExportProvider` with group-specific capabilities
/// needed for Group-level exports.
#[async_trait]
pub trait GroupExportProvider: PatientExportProvider {
    /// Gets the members of a group.
    ///
    /// # Arguments
    ///
    /// * `tenant` - The tenant context
    /// * `group_id` - The group resource ID
    ///
    /// # Returns
    ///
    /// List of member references (e.g., "Patient/123").
    ///
    /// # Errors
    ///
    /// * `BulkExportError::GroupNotFound` - If the group doesn't exist
    async fn get_group_members(
        &self,
        tenant: &TenantContext,
        group_id: &str,
    ) -> StorageResult<Vec<String>>;

    /// Resolves group members to patient IDs.
    ///
    /// This handles the case where group members may be references to other
    /// resources (like Practitioner) or nested Groups.
    ///
    /// # Arguments
    ///
    /// * `tenant` - The tenant context
    /// * `group_id` - The group resource ID
    ///
    /// # Returns
    ///
    /// List of patient IDs for the group members.
    async fn resolve_group_patient_ids(
        &self,
        tenant: &TenantContext,
        group_id: &str,
    ) -> StorageResult<Vec<String>>;

    /// Returns each member's reference together with its `Group.member.period.start`.
    ///
    /// The default implementation falls back to [`get_group_members`] and
    /// returns `None` for every period start (loses the membership-history
    /// signal the `_since`-newly-added filter relies on). Backends that can
    /// inspect the raw Group resource override this to return real period
    /// starts.
    async fn get_group_members_with_periods(
        &self,
        tenant: &TenantContext,
        group_id: &str,
    ) -> StorageResult<Vec<(String, Option<DateTime<Utc>>)>> {
        let members = self.get_group_members(tenant, group_id).await?;
        Ok(members.into_iter().map(|m| (m, None)).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_export_job_id() {
        let id = ExportJobId::new();
        assert!(!id.as_str().is_empty());

        let id2 = ExportJobId::from_string("test-123");
        assert_eq!(id2.as_str(), "test-123");
        assert_eq!(id2.to_string(), "test-123");
    }

    #[test]
    fn test_export_status() {
        assert!(ExportStatus::Complete.is_terminal());
        assert!(ExportStatus::Error.is_terminal());
        assert!(ExportStatus::Cancelled.is_terminal());
        assert!(!ExportStatus::Accepted.is_terminal());
        assert!(!ExportStatus::InProgress.is_terminal());

        assert!(ExportStatus::Accepted.is_active());
        assert!(ExportStatus::InProgress.is_active());
        assert!(!ExportStatus::Complete.is_active());
    }

    #[test]
    fn test_export_status_display_parse() {
        let status = ExportStatus::InProgress;
        assert_eq!(status.to_string(), "in-progress");

        let parsed: ExportStatus = "in-progress".parse().unwrap();
        assert_eq!(parsed, ExportStatus::InProgress);

        // Also accept underscore variant
        let parsed: ExportStatus = "in_progress".parse().unwrap();
        assert_eq!(parsed, ExportStatus::InProgress);
    }

    #[test]
    fn test_export_level() {
        let system = ExportLevel::system();
        assert!(matches!(system, ExportLevel::System));

        let patient = ExportLevel::patient();
        assert!(matches!(patient, ExportLevel::Patient));

        let group = ExportLevel::group("grp-123");
        assert!(matches!(group, ExportLevel::Group { group_id } if group_id == "grp-123"));
    }

    #[test]
    fn test_export_request_builder() {
        let request = ExportRequest::system()
            .with_types(vec!["Patient".to_string(), "Observation".to_string()])
            .with_batch_size(500)
            .with_type_filter(TypeFilter::new("Observation", "code=1234"));

        assert!(matches!(request.level, ExportLevel::System));
        assert_eq!(request.resource_types, vec!["Patient", "Observation"]);
        assert_eq!(request.batch_size, 500);
        assert_eq!(request.type_filters.len(), 1);
    }

    #[test]
    fn test_type_filter_legacy_json_without_compiled_deserializes_to_none() {
        let json = r#"{"resource_type":"Patient","query":"active=true"}"#;
        let filter: TypeFilter = serde_json::from_str(json).unwrap();
        assert_eq!(filter.resource_type, "Patient");
        assert_eq!(filter.query, "active=true");
        assert!(filter.compiled.is_none());
    }

    #[test]
    fn test_type_filter_compiled_round_trips() {
        let filter =
            TypeFilter::new("Patient", "active=true").with_compiled(SearchQuery::new("Patient"));
        let json = serde_json::to_string(&filter).unwrap();
        let round_tripped: TypeFilter = serde_json::from_str(&json).unwrap();
        let compiled = round_tripped.compiled.expect("compiled query preserved");
        assert_eq!(compiled.resource_type, "Patient");
    }

    #[test]
    fn test_export_request_group_id() {
        let request = ExportRequest::group("grp-123");
        assert_eq!(request.group_id(), Some("grp-123"));

        let system_request = ExportRequest::system();
        assert_eq!(system_request.group_id(), None);
    }

    #[test]
    fn test_type_export_progress() {
        let progress = TypeExportProgress::new("Patient").with_total(100);
        assert_eq!(progress.total_count, Some(100));
        assert_eq!(progress.progress_fraction(), Some(0.0));

        let mut progress = progress;
        progress.exported_count = 50;
        assert_eq!(progress.progress_fraction(), Some(0.5));
    }

    #[test]
    fn test_export_manifest() {
        let manifest = ExportManifest::new(Utc::now(), "https://example.com/$export")
            .with_output(
                ExportOutputFile::new("Patient", "/exports/Patient.ndjson").with_count(100),
            )
            .with_message("Export complete");

        assert_eq!(manifest.output.len(), 1);
        assert_eq!(manifest.output[0].resource_type, "Patient");
        assert_eq!(manifest.output[0].count, Some(100));
        assert!(manifest.message.is_some());
    }

    #[test]
    fn test_ndjson_batch() {
        let batch = NdjsonBatch::new(vec![
            r#"{"resourceType":"Patient","id":"1"}"#.to_string(),
            r#"{"resourceType":"Patient","id":"2"}"#.to_string(),
        ])
        .with_cursor("next-page");

        assert_eq!(batch.len(), 2);
        assert!(!batch.is_empty());
        assert!(!batch.is_last);
        assert_eq!(batch.next_cursor, Some("next-page".to_string()));

        let final_batch = batch.as_last();
        assert!(final_batch.is_last);
        assert!(final_batch.next_cursor.is_none());
    }

    #[test]
    fn test_ndjson_batch_empty() {
        let batch = NdjsonBatch::empty();
        assert!(batch.is_empty());
        assert!(batch.is_last);
    }
}
