//! Core storage traits and abstractions.
//!
//! This module provides the foundational traits for the persistence layer:
//!
//! - [`Backend`] - Database driver abstraction
//! - [`ResourceStorage`] - Core CRUD operations
//! - [`VersionedStorage`] - Version-aware operations
//! - [`InstanceHistoryProvider`], [`TypeHistoryProvider`], [`SystemHistoryProvider`] - History access
//! - [`SearchProvider`], [`MultiTypeSearchProvider`] - Search capability
//! - [`Transaction`] - ACID transaction support
//! - [`CapabilityProvider`] - Summary of a storage's capabilities (not the
//!   source of `GET /metadata`; see below)
//!
//! # Trait Hierarchy
//!
//! The traits form a progressive hierarchy where more advanced traits
//! extend simpler ones:
//!
//! ```text
//! ResourceStorage
//!     └── VersionedStorage
//!             └── InstanceHistoryProvider
//!                     └── TypeHistoryProvider
//!                             └── SystemHistoryProvider
//!
//! ResourceStorage
//!     └── SearchProvider
//!             ├── MultiTypeSearchProvider
//!             ├── IncludeProvider
//!             ├── RevincludeProvider
//!             ├── TerminologySearchProvider
//!             └── TextSearchProvider
//!
//! ResourceStorage
//!     └── TransactionProvider
//!             └── BundleProvider
//! ```
//!
//! # Backend Capabilities
//!
//! Not all backends support all features. A storage answers what it really
//! implements through per-capability methods on the storage traits, and the
//! REST layer builds `GET /metadata` from those answers:
//!
//! - [`SearchProvider::supports_search`], [`SearchProvider::supports_contained_search`]
//!   and [`SearchProvider::modifiers_for_param_type`]
//! - [`ConditionalStorage::supports_conditional`]
//! - [`BundleProvider::supports_atomic_transactions`]
//! - [`Backend::supports`] for the declared [`BackendCapability`] list
//!
//! ```
//! use helios_persistence::core::{ConditionalInteraction, ConditionalStorage, SearchProvider};
//!
//! fn describe<S: SearchProvider + ConditionalStorage>(storage: &S) {
//!     if storage.supports_search() {
//!         // `search` is implemented; a search request is served.
//!     }
//!     if storage.supports_conditional(ConditionalInteraction::Update) {
//!         // `PUT [type]?criteria` is served.
//!     }
//! }
//! ```
//!
//! [`CapabilityProvider`] is a separate summary type. The REST layer does not
//! read it, so it does not change what `/metadata` says.
//!
//! # Example: Implementing a Storage Backend
//!
//! ```ignore
//! use async_trait::async_trait;
//! use helios_persistence::core::{ResourceStorage, Backend, BackendKind};
//! use helios_persistence::tenant::TenantContext;
//! use helios_persistence::types::StoredResource;
//! use helios_persistence::error::StorageResult;
//!
//! struct MyBackend {
//!     // ... backend-specific fields
//! }
//!
//! #[async_trait]
//! impl ResourceStorage for MyBackend {
//!     fn backend_name(&self) -> &'static str {
//!         "my-backend"
//!     }
//!
//!     async fn create(
//!         &self,
//!         tenant: &TenantContext,
//!         resource_type: &str,
//!         resource: serde_json::Value,
//!     ) -> StorageResult<StoredResource> {
//!         // Implementation...
//!         todo!()
//!     }
//!
//!     // ... implement other required methods
//! }
//! ```

pub mod backend;
pub mod bulk_export;
pub mod bulk_export_output;
pub mod bulk_export_worker;
pub mod bulk_provider;
pub mod bulk_submit;
pub mod bulk_submit_input;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) mod bulk_submit_legacy;
pub mod bulk_submit_output;
pub mod bulk_submit_publication;
pub(crate) mod bulk_submit_receipts;
pub mod bulk_submit_secrets;
pub mod bulk_submit_stream;
pub mod bulk_submit_worker;
pub mod bundle_conditionals;
pub mod capabilities;
pub mod database_url;
pub mod empty_elements;
pub mod history;
pub mod patch;
pub mod patient_compartment;
pub mod preconditions;
pub mod search;
pub mod sof_runner;
pub mod sof_terminology;
pub mod storage;
pub mod subscription_authority;
pub mod tenant_discovery;
pub mod transaction;
pub mod user_settings;
pub mod versioned;
pub mod write_observer;

// Re-export main types
pub use backend::{Backend, BackendCapability, BackendConfig, BackendKind, BackendPoolStats};
pub use bulk_export::{
    BulkExportStorage, ExpiredExportRef, ExportDataProvider, ExportFileMetadata, ExportJobId,
    ExportJobMetadata, ExportLevel, ExportManifest, ExportOutputFile, ExportProgress,
    ExportRequest, ExportStatus, GroupExportProvider, NdjsonBatch, PatientExportProvider,
    RawExportManifest, RawManifestEntry, StartExportInput, TypeExportProgress, TypeFilter,
};
pub use bulk_export_output::{
    DownloadUrl, ExportOutputStore, ExportPartKey, ExportPartWriter, FinalizedPart,
    delete_tenant_outputs_everywhere,
};
pub use bulk_export_worker::{
    BulkExportJobStore, DefaultExportWorker, ExportClaimStrategy, ExportJobLease,
    ExportResourceProvider, ExportWorkerStorage, LeaseError, WorkerId, WorkerJobView,
    abandoned_export_message,
};
pub use bulk_provider::{BulkProviderStore, StoredProviderSubmission};
pub use bulk_submit::{
    BatchCommitObserver, BatchCommitted, BatchObserverHandle, BulkEntryOutcome, BulkEntryResult,
    BulkProcessingOptions, BulkSubmitProvider, BulkSubmitReceiptMode, BulkSubmitRollbackProvider,
    ChangeType, EntryCountSummary, EntryResultContinuation, EntryResultCursor, EntryResultPage,
    IMPORT_MODE_PARAMETER_URL, ImportMode, ManifestPhase, ManifestStatus, NdjsonEntry,
    PagedEntryResult, ReceiptListingCursor, StreamProcessingResult, StreamingBulkSubmitProvider,
    SubmissionChange, SubmissionId, SubmissionManifest, SubmissionStatus, SubmissionSummary,
    UnindexedEntry, merge_resource,
};
pub use bulk_submit_input::{
    FileTokenError, FileTokenProvider, RemoteFile, RemoteManifest, SubmitInputFetcher,
    submission_output_job_id,
};
pub use bulk_submit_output::{submit_artifact_key, submit_artifact_locator};
pub use bulk_submit_publication::{ManifestPublicationResult, ManifestPublicationStatus};
pub use bulk_submit_stream::{
    BatchSequencer, BatchTicket, ChargeTurn, StreamBatchWriter, drive_ndjson_stream,
    effective_batch_writers,
};
pub use bulk_submit_worker::{
    BulkSubmitJobStore, DEFAULT_REINDEX_IDS_MAX, DEFAULT_REINDEX_SINCE_MARGIN, DefaultSubmitWorker,
    DeferredReindexContext, DeferredReindexHook, DeferredReindexScoping, IndexDrift,
    IngestSyncReport, ManifestFetchParams, ManifestLease, ManifestWorkerView, PendingReindex,
    PollTokenTarget, SubmitClaimStrategy, SubmitFileRecord, SubmitFileRow, SubmitWorkerStorage,
    deferred_reindex_ledger_ids, deferred_reindex_since, fire_deferred_reindex,
};
pub use bundle_conditionals::{
    CONDITIONAL_MATCH_LIMIT, ConditionalTarget, check_identity_overlap, conditional_delete_entry,
    conditional_query, conditional_resource_type, conditional_target, conditional_update_entry,
    resolve_conditional_targets, unsupported_conditional_entry,
};
pub use capabilities::{
    CapabilityProvider, GlobalSearchCapabilities, Interaction, ResourceCapabilities,
    ResourceSearchCapabilities, SearchCapabilityProvider, SearchParamCapability,
    StorageCapabilities, SystemInteraction, UnsupportedFeatureType, UnsupportedSearchFeature,
};
pub use empty_elements::drop_empty_elements;
pub use history::{
    DifferentialHistoryProvider, HistoryEntry, HistoryMethod, HistoryPage, HistoryParams,
    InstanceHistoryProvider, SystemHistoryProvider, TypeHistoryProvider,
};
pub use patch::{
    PatchError, StoredContentUse, apply_patch, apply_patch_for_version,
    decode_bundle_patch_resource, patch_stored_content_use,
};
pub use preconditions::{
    EntityTag, EntityTagPrecondition, MalformedPrecondition, bundle_if_match_gate,
    bundle_if_none_exist_gate, bundle_read_result, conditional_if_match_gate,
    delete_under_precondition, if_match_field_satisfied, multiple_matches_entry,
    not_supported_entry, precondition_failed_entry, update_create_refusal,
    update_create_refused_diagnostics, update_create_refused_entry,
};
pub use search::{
    FullSearchProvider, INCLUDE_TRUNCATION_OUTCOME_ID, IncludeProvider, MAX_ITERATE_INCLUDED,
    MultiTypeSearchProvider, RevincludeProvider, SearchProvider, SearchResult,
    TerminologySearchProvider, TextSearchProvider, include_truncation_outcome,
    is_include_truncation_marker, resolve_includes_iterate_continuation,
    resolve_includes_iterative,
};
pub use sof_runner::{
    BatchStream, NativeRelation, NativeRelationSource, NativeSqlQuery, PageBound, PeekOrder,
    ResolveGrant, RowStream, SofError, SofRunner, ViewFilters, ViewRow, ViewSlice,
};
pub use storage::{
    ActivityCell, ConditionalCreateResult, ConditionalDeleteResult, ConditionalInteraction,
    ConditionalPatchPreparation, ConditionalPatchResult, ConditionalStorage,
    ConditionalUpdateResult, DailyResourceCount, PatchFormat, PurgableStorage, ResourceCountDelta,
    ResourceStorage, TenantRecord, WriteMarker, bucket_floor, restore_cas_miss,
};
pub use subscription_authority::{SubscriptionAuthority, SubscriptionAuthorityStore};
pub use tenant_discovery::{
    CountBasis, DiscoveredTenant, DiscoveryCoverage, DiscoveryCursor, DiscoveryRequest,
    PresenceBasis, TenantDataEvidence, TenantDiscovery,
};
pub use transaction::{
    BundleEntry, BundleEntryEffect, BundleEntryResult, BundleEntryTarget, BundleMethod,
    BundleProvider, BundleResult, BundleType, ConditionalTransaction, IsolationLevel,
    LockingStrategy, PatchCandidateValidator, Transaction, TransactionOptions, TransactionProvider,
    parse_bundle_entry_target,
};
pub use user_settings::{
    BY_TENANT_KEY, GLOBAL_SETTINGS_KEYS, SettingsStore, StoredUserSettings, apply_merge_patch,
    normalize_legacy, project_for_tenant, purge_tenant_subtree, scope_merge_patch, stored_for_put,
};
pub use versioned::{VersionConflictInfo, VersionedStorage, check_version_match, normalize_etag};
pub use write_observer::{
    ErasedScope, ResourceWrite, WriteEvent, WriteKind, WriteNotice, WriteObserver, WriteObservers,
    WriteOrigin,
};
