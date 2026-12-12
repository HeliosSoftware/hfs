//! Error types for the persistence layer.
//!
//! This module defines all error types used throughout the persistence layer,
//! following a hierarchy that separates storage errors, tenant errors, search errors,
//! and transaction errors.

use std::fmt;

use thiserror::Error;

use crate::tenant::{TenantId, TenantIdError};

/// The primary error type for all storage operations.
///
/// This enum encompasses all possible errors that can occur during persistence
/// operations, organized by category.
#[derive(Error, Debug)]
pub enum StorageError {
    /// Resource state errors
    #[error(transparent)]
    Resource(#[from] ResourceError),

    /// Concurrency and versioning errors
    #[error(transparent)]
    Concurrency(#[from] ConcurrencyError),

    /// Tenant isolation errors
    #[error(transparent)]
    Tenant(#[from] TenantError),

    /// Validation errors
    #[error(transparent)]
    Validation(#[from] ValidationError),

    /// Search operation errors
    #[error(transparent)]
    Search(#[from] SearchError),

    /// Transaction errors
    #[error(transparent)]
    Transaction(#[from] TransactionError),

    /// Backend-specific errors
    #[error(transparent)]
    Backend(#[from] BackendError),

    /// Bulk export errors
    #[error(transparent)]
    BulkExport(#[from] BulkExportError),

    /// Bulk submit errors
    #[error(transparent)]
    BulkSubmit(#[from] BulkSubmitError),
}

/// Errors related to resource state.
#[derive(Error, Debug)]
pub enum ResourceError {
    /// The requested resource was not found.
    #[error("resource not found: {resource_type}/{id}")]
    NotFound {
        /// FHIR resource type (e.g., `Patient`).
        resource_type: String,
        /// Logical id of the missing resource.
        id: String,
    },

    /// A resource with the given ID already exists.
    #[error("resource already exists: {resource_type}/{id}")]
    AlreadyExists {
        /// FHIR resource type.
        resource_type: String,
        /// Logical id that is already in use.
        id: String,
    },

    /// The resource has been deleted (HTTP 410 Gone).
    #[error("resource deleted: {resource_type}/{id}")]
    Gone {
        /// FHIR resource type of the deleted resource.
        resource_type: String,
        /// Logical id of the deleted resource.
        id: String,
        /// Timestamp at which the resource was deleted, when known.
        deleted_at: Option<chrono::DateTime<chrono::Utc>>,
    },

    /// The requested version of the resource was not found.
    #[error("version not found: {resource_type}/{id}/_history/{version_id}")]
    VersionNotFound {
        /// FHIR resource type.
        resource_type: String,
        /// Logical id of the resource.
        id: String,
        /// Version id that could not be located.
        version_id: String,
    },
}

/// Errors related to concurrency control.
#[derive(Error, Debug)]
pub enum ConcurrencyError {
    /// Version conflict detected during optimistic locking.
    #[error("version conflict: expected {expected_version}, found {actual_version}")]
    VersionConflict {
        /// FHIR resource type.
        resource_type: String,
        /// Logical id of the resource.
        id: String,
        /// Version id the client expected.
        expected_version: String,
        /// Version id currently stored.
        actual_version: String,
    },

    /// Optimistic lock failure (If-Match precondition failed).
    #[error("optimistic lock failure: resource {resource_type}/{id} has been modified")]
    OptimisticLockFailure {
        /// FHIR resource type.
        resource_type: String,
        /// Logical id of the resource.
        id: String,
        /// ETag value supplied by the client.
        expected_etag: String,
        /// Current ETag, if it could be read.
        actual_etag: Option<String>,
    },

    /// Deadlock detected during pessimistic locking.
    #[error("deadlock detected while accessing {resource_type}/{id}")]
    Deadlock {
        /// FHIR resource type.
        resource_type: String,
        /// Logical id of the resource.
        id: String,
    },

    /// Lock acquisition timed out.
    #[error("lock timeout after {timeout_ms}ms for {resource_type}/{id}")]
    LockTimeout {
        /// FHIR resource type.
        resource_type: String,
        /// Logical id of the resource.
        id: String,
        /// Lock-acquisition timeout that elapsed.
        timeout_ms: u64,
    },
}

/// Errors related to tenant isolation.
#[derive(Error, Debug)]
pub enum TenantError {
    /// Access to resource denied for the current tenant.
    #[error("access denied: tenant {tenant_id} cannot access {resource_type}/{resource_id}")]
    AccessDenied {
        /// Tenant attempting the access.
        tenant_id: TenantId,
        /// FHIR resource type.
        resource_type: String,
        /// Logical id of the protected resource.
        resource_id: String,
    },

    /// The specified tenant does not exist or is invalid.
    #[error("invalid tenant: {tenant_id}")]
    InvalidTenant {
        /// Tenant identifier that failed validation.
        tenant_id: TenantId,
    },

    /// The tenant is well-formed but this deployment has nowhere to store it.
    ///
    /// Raised by the S3 backend in bucket-per-tenant mode for a tenant absent
    /// from its tenant→bucket map, both when a request names such a tenant and
    /// when `register_tenant` is asked to provision one: registering it would
    /// succeed and then every request for it would fail, so the mint point is
    /// refused instead. Distinct from [`InvalidTenant`](Self::InvalidTenant)
    /// because the fix is operational (map the tenant to a bucket and restart),
    /// not a malformed id, and the message has to say so.
    // One line on purpose: thiserror re-emits the literal, and a `\`-continued
    // literal reached the wire with its indentation intact.
    #[error(
        "tenant '{tenant_id}' has no bucket assigned: bucket-per-tenant storage serves only the tenants in its tenant-to-bucket map; add the tenant and its bucket to the map and restart"
    )]
    UnmappedTenant {
        /// The tenant that has no bucket.
        tenant_id: TenantId,
    },

    /// A tenant id offered for provisioning is not canonical.
    ///
    /// Distinct from [`InvalidTenant`](Self::InvalidTenant) because it carries
    /// the *reason*: this reaches an operator through the admin API, where "the
    /// id is 71 bytes" is actionable and "invalid tenant" is not.
    #[error("tenant id '{tenant_id}' is not valid: {reason}")]
    NonCanonicalTenantId {
        /// The rejected identifier, as supplied.
        tenant_id: String,
        /// Why [`TenantId::parse`](crate::tenant::TenantId::parse) rejected it.
        reason: TenantIdError,
    },

    /// Tenant is suspended and cannot perform operations.
    #[error("tenant suspended: {tenant_id}")]
    TenantSuspended {
        /// Identifier of the suspended tenant.
        tenant_id: TenantId,
    },

    /// Cross-tenant reference not allowed.
    #[error(
        "cross-tenant reference not allowed: resource in tenant {source_tenant} references resource in tenant {target_tenant}"
    )]
    CrossTenantReference {
        /// Tenant owning the referring resource.
        source_tenant: TenantId,
        /// Tenant owning the referenced resource.
        target_tenant: TenantId,
        /// Reference value that crossed the boundary.
        reference: String,
    },

    /// Operation not permitted for tenant.
    #[error("operation {operation} not permitted for tenant {tenant_id}")]
    OperationNotPermitted {
        /// Tenant attempting the operation.
        tenant_id: TenantId,
        /// Name of the operation that was rejected.
        operation: String,
    },
}

/// Errors related to resource validation.
#[derive(Error, Debug)]
pub enum ValidationError {
    /// The resource failed validation.
    #[error("invalid resource: {message}")]
    InvalidResource {
        /// Human-readable summary of the failure.
        message: String,
        /// Per-field validation details.
        details: Vec<ValidationDetail>,
    },

    /// The search parameter is invalid.
    #[error("invalid search parameter: {parameter}")]
    InvalidSearchParameter {
        /// Name of the offending search parameter.
        parameter: String,
        /// Human-readable explanation of the failure.
        message: String,
    },

    /// The resource type is not supported.
    #[error("unsupported resource type: {resource_type}")]
    UnsupportedResourceType {
        /// Unsupported FHIR resource type.
        resource_type: String,
    },

    /// Missing required field.
    #[error("missing required field: {field}")]
    MissingRequiredField {
        /// Name of the missing field.
        field: String,
    },

    /// Invalid reference format.
    #[error("invalid reference: {reference}")]
    InvalidReference {
        /// Reference string that failed parsing.
        reference: String,
        /// Human-readable failure detail.
        message: String,
    },

    /// A patch document could not be applied; nothing was written. Kept typed
    /// so the REST layer chooses the status per cause (#1406).
    #[error(transparent)]
    Patch(#[from] crate::core::PatchError),
}

/// Detailed validation error information.
#[derive(Debug, Clone)]
pub struct ValidationDetail {
    /// The path to the field with the error (FHIRPath expression).
    pub path: String,
    /// A human-readable error message.
    pub message: String,
    /// The type of validation error.
    pub severity: ValidationSeverity,
}

/// Severity level for validation errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValidationSeverity {
    /// Fatal error - operation cannot proceed.
    Error,
    /// Warning - operation can proceed but with concerns.
    Warning,
    /// Informational - no action required.
    Information,
}

impl fmt::Display for ValidationSeverity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ValidationSeverity::Error => write!(f, "error"),
            ValidationSeverity::Warning => write!(f, "warning"),
            ValidationSeverity::Information => write!(f, "information"),
        }
    }
}

/// Errors related to search operations.
#[derive(Error, Debug)]
pub enum SearchError {
    /// The search parameter type is not supported.
    #[error("unsupported search parameter type: {param_type}")]
    UnsupportedParameterType {
        /// Unsupported parameter type label.
        param_type: String,
    },

    /// The search modifier is not supported for this parameter type.
    #[error("unsupported modifier '{modifier}' for parameter type '{param_type}'")]
    UnsupportedModifier {
        /// Modifier name (e.g., `contains`).
        modifier: String,
        /// Parameter type the modifier was applied to.
        param_type: String,
    },

    /// Chained search is not supported by this backend.
    #[error("chained search not supported: {chain}")]
    ChainedSearchNotSupported {
        /// Chain expression that was rejected.
        chain: String,
    },

    /// Reverse chaining (_has) is not supported by this backend.
    #[error("reverse chaining (_has) not supported")]
    ReverseChainNotSupported,

    /// Include/revinclude not supported.
    #[error("{operation} not supported by this backend")]
    IncludeNotSupported {
        /// Operation name (e.g., `_include`, `_revinclude`).
        operation: String,
    },

    /// Too many results to return.
    #[error("search result limit exceeded: found {count}, maximum is {max}")]
    TooManyResults {
        /// Number of matches the query produced.
        count: usize,
        /// Maximum allowed result count.
        max: usize,
    },

    /// A chained or `_has` search reaches a resource type the caller may not
    /// search, so the whole search is refused (#2501). Raised by the
    /// caller's [`ChainHopGuard`](crate::search::ChainHopGuard), and by its
    /// [`MembershipGuard`](crate::search::MembershipGuard) for a `_list` or
    /// `_in` container type it may not read.
    #[error("{message}")]
    ChainHopRefused {
        /// Why the hop is refused, for the client.
        message: String,
    },

    /// Invalid cursor for pagination.
    #[error("invalid pagination cursor: {cursor}")]
    InvalidCursor {
        /// Cursor value that could not be decoded.
        cursor: String,
    },

    /// Search query parsing failed.
    #[error("failed to parse search query: {message}")]
    QueryParseError {
        /// Parser failure detail.
        message: String,
    },

    /// A date search value that is not a FHIR date, dateTime or instant.
    ///
    /// Raised by [`crate::search::validate_date_values`] before any backend
    /// builds a query, so every backend answers an invalid date the same way.
    #[error("invalid value for date parameter '{param}': {reason}")]
    InvalidDateValue {
        /// Name of the search parameter carrying the value.
        param: String,
        /// The rejected value, as received.
        value: String,
        /// What is wrong with it, and the forms that are accepted.
        reason: String,
    },

    /// A number or quantity search value whose number is not a finite decimal.
    ///
    /// Raised by [`crate::search::validate_numeric_values`] before any backend
    /// builds a query, so every backend answers an invalid number the same way.
    #[error("invalid value for number or quantity parameter '{param}': {reason}")]
    InvalidNumberValue {
        /// Name of the search parameter carrying the value.
        param: String,
        /// The rejected value, as received.
        value: String,
        /// What is wrong with it, and the forms that are accepted.
        reason: String,
    },

    /// A search value that is empty, or has an empty alternative in its
    /// comma-separated list (`family=Zzz,`).
    ///
    /// Raised by [`crate::search::validate_value_presence`] before any backend
    /// builds a query: the empty string is a prefix of every string, so such a
    /// value used to match everything (#1380).
    #[error(
        "invalid value for parameter '{param}': {}",
        crate::search::EMPTY_VALUE_REASON
    )]
    EmptyValue {
        /// The search parameter carrying the value, as nearly as written.
        param: String,
    },

    /// Composite search parameter error.
    #[error("invalid composite search parameter: {message}")]
    InvalidComposite {
        /// Human-readable failure detail.
        message: String,
    },

    /// Text search not available.
    #[error("full-text search not available")]
    TextSearchNotAvailable,

    /// The modifier needs a terminology server (value-set membership, or code
    /// subsumption on a token) and none is configured. Raised for a direct
    /// parameter and for the terminal parameter of a chained / `_has` search
    /// alike, so both forms report it identically.
    #[error(
        "search modifier ':{modifier}' on token parameter '{param}' requires a \
         configured terminology server (set HFS_TERMINOLOGY_SERVER)"
    )]
    TerminologyRequired {
        /// Modifier name (e.g., `in`, `below`).
        modifier: String,
        /// The parameter as the client wrote it (`code`, `subject.gender`,
        /// `_has:Observation:subject:code`).
        param: String,
    },
}

/// Errors related to transactions.
#[derive(Error, Debug)]
pub enum TransactionError {
    /// Transaction timed out.
    ///
    /// A MongoDB transaction Bundle whose topology check the server stops at its
    /// deadline (`MaxTimeMSExpired` 50 or `ExceededTimeLimit` 262) ends as
    /// `Timeout` before any entry ran, with `timeout_ms` the time its setup ran
    /// (#2410).
    #[error("transaction timed out after {timeout_ms}ms")]
    Timeout {
        /// Timeout that elapsed before the transaction completed.
        timeout_ms: u64,
    },

    /// Transaction was rolled back.
    #[error("transaction rolled back: {reason}")]
    RolledBack {
        /// Human-readable explanation of why the transaction rolled back.
        reason: String,
    },

    /// The backend aborted the transaction with a transient error (for MongoDB,
    /// a `TransientTransactionError` such as `WriteConflict`) on every attempt
    /// it was allowed (#1586).
    ///
    /// Distinct from [`RolledBack`](Self::RolledBack) and
    /// [`BundleError`](Self::BundleError): nothing committed and nothing in the
    /// request was wrong — the transaction lost a race with concurrent writers
    /// and the backend re-ran it `attempts` times before giving up. It carries
    /// no entry index because the conflict is not the entry's fault. Callers
    /// should surface it as a retryable `503`, not a client error.
    ///
    /// A MongoDB transaction Bundle whose setup (session, topology check or
    /// transaction start) fails with a transient error or finds no usable server
    /// ends as `Transient` after one attempt too, before any entry ran (#2410);
    /// its `reason` names the step and carries no driver text.
    ///
    /// `reason` is the last attempt's raw backend detail: it is for logs and
    /// must never reach a client response.
    #[error("transaction aborted by a transient backend error after {attempts} attempts: {reason}")]
    Transient {
        /// How many times the transaction ran, the first attempt included.
        attempts: u32,
        /// Raw backend detail of the last attempt's failure. Log-only.
        reason: String,
    },

    /// The transaction's commit was sent but its outcome could not be learned
    /// (#1586).
    ///
    /// The commit may or may not have been applied, so unlike
    /// [`Transient`](Self::Transient) the transaction was not re-run — running
    /// it again could apply every entry twice. The caller must verify the
    /// stored state before retrying.
    ///
    /// A MongoDB single-resource write (create, update, delete or restore)
    /// raises it too (#2270), as [`StorageError::Transaction`], after sending
    /// its commit again up to the same bounded number of times. The write's own
    /// operations are never re-run, so the change was applied at most once, and
    /// the caller must read the resource before retrying.
    ///
    /// `reason` is raw backend detail: for logs, never for a client response.
    #[error("transaction commit outcome unknown: {reason}")]
    CommitOutcomeUnknown {
        /// Raw backend detail of the commit failure. Log-only.
        reason: String,
    },

    /// The transaction's uncommitted writes did not fit in the backend's
    /// storage-engine cache, and the backend rolled it back (#1837). For MongoDB
    /// this is `TransactionTooLargeForCache` (388): WiredTiger's "transaction is
    /// too large and will not fit in the storage engine cache", on one of the
    /// transaction's writes (an entry's, or the deferred search index ledger's)
    /// or on its commit, which also writes the
    /// transaction's oplog entry (#1991). It is also a cache-pressure rollback
    /// (112 "rolled back for eviction", or 365) of a Bundle that held the whole
    /// admission room and so ran alone, which a replay meets again (#1895).
    ///
    /// Distinct from [`Transient`](Self::Transient): running it again meets the
    /// same cache, so the backend does not. Distinct from
    /// [`BundleError`](Self::BundleError): no entry is at fault, because the
    /// Bundle exceeds a server capacity limit. Nothing was applied. Callers
    /// should surface it as a `5xx` without `Retry-After`, naming the Bundle's
    /// size rather than the backend detail.
    ///
    /// [`cause`](TooLargeForCacheCause) says which of the two ended it, because
    /// they differ in what an unchanged resubmit can expect (#1993): 388 is the
    /// backend's verdict on the write set itself, while a lone Bundle's eviction
    /// rollback also depends on what else fills the cache. Tell a client that a
    /// resubmit will fail only for
    /// [`WriteSetTooLarge`](TooLargeForCacheCause::WriteSetTooLarge).
    ///
    /// It is also the opt-in refusal before the transaction starts, when the
    /// Bundle's payload is above a configured limit (#2351,
    /// [`PayloadOverLimit`](TooLargeForCacheCause::PayloadOverLimit)). Then
    /// nothing ran and nothing was rolled back, and a client is told that an
    /// unchanged resubmit is refused the same way.
    ///
    /// `reason` is raw backend detail: for logs, never for a client response.
    #[error(
        "transaction too large for the storage engine cache ({entries} entries, {cause}): {reason}"
    )]
    TooLargeForCache {
        /// Which signal ended the transaction; it decides what a client is
        /// told about an unchanged resubmit (#1993). Shown in the log line.
        cause: TooLargeForCacheCause,
        /// Entries in the transaction Bundle, so an operator can size the cache
        /// from the log.
        entries: usize,
        /// Raw backend detail of the failure, after a prefix naming the entry
        /// being written (`Entry N ...`), the write of the deferred search index
        /// ledger (`Deferred search index ledger write ...`), the commit
        /// (`Commit ...`) or, for
        /// [`PayloadOverLimit`](TooLargeForCacheCause::PayloadOverLimit), the
        /// refusal (`Refused before admission: ...`). Log-only.
        reason: String,
    },

    /// Transaction is no longer valid (already committed or rolled back).
    #[error("transaction no longer valid")]
    InvalidTransaction,

    /// Nested transactions not supported.
    #[error("nested transactions not supported")]
    NestedNotSupported,

    /// Bundle processing error.
    #[error("bundle processing error at entry {index}: {message}")]
    BundleError {
        /// Zero-based index of the bundle entry that failed.
        index: usize,
        /// Human-readable failure detail.
        message: String,
    },

    /// A conditional entry's resolved identity is also addressed by another
    /// entry, so the whole bundle fails (R4 §3.1.0.11.2, #859).
    ///
    /// A variant of its own, not a [`BundleError`](Self::BundleError) with the
    /// text written out, because it names *two* entries and a caller that
    /// hands the executor a reordered list (the REST layer sorts a transaction
    /// by method) has to translate both back to the client's Bundle positions
    /// before they are shown (#922). `index` and `other` are positions in the
    /// ordered list the executor received, as every index on this type is.
    #[error(
        "bundle processing error at entry {index}: {}",
        Self::identity_overlap_description(entry, identity, *other, other_entry)
    )]
    OverlappingIdentity {
        /// Zero-based index of the conditional entry whose resolved identity
        /// is also addressed by `other`.
        index: usize,
        /// The conditional entry as `METHOD url`.
        entry: String,
        /// The `Type/id` the conditional entry resolved to.
        identity: String,
        /// Zero-based index of the other entry that addresses `identity`.
        other: usize,
        /// The other entry as `METHOD url`.
        other_entry: String,
    },

    /// A PATCH entry rejected a candidate and the whole bundle rolled back.
    /// Preserve the entry's status and full OperationOutcome for the REST layer.
    #[error("PATCH entry {index} failed with status {status}")]
    PatchEntry {
        /// Zero-based index of the failed entry.
        index: usize,
        /// HTTP status code of the refusal.
        status: u16,
        /// Complete FHIR OperationOutcome.
        outcome: serde_json::Value,
    },

    /// A `PUT` entry marked [`update_only`](crate::core::BundleEntry::update_only)
    /// found no current resource to update — the id was never stored, the
    /// resource is deleted, or the entry's criteria matched nothing — and was
    /// refused rather than created under the client's id (#3611). The bundle
    /// rolled back.
    #[error("update-as-create refused at entry {index}: PUT {target}")]
    UpdateCreateRefused {
        /// Zero-based index of the refused entry.
        index: usize,
        /// What the entry addressed: `Type/id`, or `Type?criteria`.
        target: String,
    },

    /// A conditional entry's `ifMatch` was not satisfied by the resource its
    /// criteria resolved to — or its criteria resolved to nothing, which no
    /// `ifMatch` (`*` included) is satisfied by (#1381). Raised while the
    /// entries are being resolved, before any is written.
    #[error("precondition failed at entry {index}: {message}")]
    PreconditionFailed {
        /// Zero-based index of the bundle entry whose precondition failed.
        index: usize,
        /// Human-readable failure detail.
        message: String,
    },

    /// Conditional operation matched multiple resources.
    #[error("conditional {operation} matched {count} resources, expected at most 1")]
    MultipleMatches {
        /// Conditional operation name (e.g., `update`, `delete`).
        operation: String,
        /// Number of matching resources found.
        count: usize,
    },

    /// Isolation level not supported.
    #[error("isolation level {level} not supported by this backend")]
    UnsupportedIsolationLevel {
        /// Isolation level requested but not supported.
        level: String,
    },

    /// The backend cannot provide the all-or-nothing semantics a FHIR
    /// `transaction` bundle requires.
    ///
    /// Distinct from [`RolledBack`](Self::RolledBack): nothing was attempted,
    /// so no partial state exists. Raised *before* the first write so the
    /// refusal is total — the failure mode in #489 was the opposite, a
    /// best-effort attempt that committed 466 of 473 entries and reported
    /// failure. Callers should surface this as a client error suggesting a
    /// `batch` bundle, which carries no atomicity requirement.
    #[error(
        "backend '{backend_name}' cannot guarantee transaction atomicity; use a batch bundle instead"
    )]
    AtomicityUnsupported {
        /// Backend identifier (e.g., `s3`).
        backend_name: String,
    },
}

impl TransactionError {
    /// The failure text of a [`TransactionError::OverlappingIdentity`].
    ///
    /// `other` is whichever index the caller means to show: a position in the
    /// executor's list here, the client's Bundle index once the REST layer has
    /// translated it. One definition, so the two cannot word it differently.
    pub fn identity_overlap_description(
        entry: &str,
        identity: &str,
        other: usize,
        other_entry: &str,
    ) -> String {
        format!(
            "{entry} resolves to {identity}, which entry {other} ({other_entry}) also \
             addresses; a transaction whose resolved identities overlap fails as a whole \
             (R4 §3.1.0.11.2)"
        )
    }
}

/// Why a transaction ended as [`TransactionError::TooLargeForCache`] (#1993).
///
/// The causes differ in what an unchanged resubmit can expect, so a caller
/// that answers a client words each on its own. Every constructor must name
/// one. Deliberately not `#[non_exhaustive]`: a caller's `match` (the
/// `too-costly` text in `helios-rest`) then has to word a new cause on purpose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TooLargeForCacheCause {
    /// The backend reported that the transaction's own write set does not fit
    /// its cache. For MongoDB, `TransactionTooLargeForCache` (388), which
    /// mongod sends only when the transaction holds more than
    /// `transactionTooLargeForCacheThreshold` (0.75) of the cache's dirty
    /// bytes. An unchanged resubmit brings the same write set to the same
    /// cache and fails again.
    WriteSetTooLarge,
    /// The backend rolled the transaction back under cache pressure while it
    /// ran alone: it held the whole admission room, so no other transaction
    /// Bundle of this backend instance was open (#1895). For MongoDB, a
    /// `WriteConflict` (112) "rolled back for eviction" or a
    /// `TemporarilyUnavailable` (365). A replay usually fails again (49 of 50
    /// in the benchmark) but not always: the room bounds only this backend
    /// instance's transaction Bundles, and single-resource writes, batch
    /// Bundles, other HFS instances and other clients share the same cache.
    LoneEviction,
    /// The Bundle was refused before it ran (#2351): the BSON payload of its
    /// POST and PUT resources is above the configured
    /// `transaction_bundle_max_payload_bytes`. For MongoDB the refusal comes
    /// before the admission gate, so no session and no transaction were
    /// started, nothing was written and nothing was rolled back. An unchanged
    /// resubmit is refused the same way while the limit stays.
    PayloadOverLimit {
        /// The Bundle's counted payload, in bytes.
        payload_bytes: u64,
        /// The configured limit, in bytes.
        limit_bytes: u64,
    },
}

impl fmt::Display for TooLargeForCacheCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TooLargeForCacheCause::WriteSetTooLarge => write!(f, "write set too large"),
            TooLargeForCacheCause::LoneEviction => write!(f, "lone eviction rollback"),
            TooLargeForCacheCause::PayloadOverLimit { .. } => {
                write!(f, "payload over the configured limit")
            }
        }
    }
}

/// Errors originating from the database backend.
#[derive(Error, Debug)]
pub enum BackendError {
    /// The backend is currently unavailable.
    #[error("backend unavailable: {backend_name}: {message}")]
    Unavailable {
        /// Backend identifier (e.g., `postgres`).
        backend_name: String,
        /// Human-readable failure detail. The REST layer sends it to the client
        /// verbatim as the 503 text, so it should not carry driver detail that
        /// names hosts or the topology; log that instead (#2303).
        message: String,
    },

    /// Connection to the backend failed.
    #[error("connection failed to {backend_name}: {message}")]
    ConnectionFailed {
        /// Backend identifier.
        backend_name: String,
        /// Human-readable failure detail. Sent to the client verbatim as the
        /// 503 text, like [`Self::Unavailable`]'s, so a request-path site
        /// builds it with [`connection_failed`], which logs the driver text
        /// (a pool error can carry the database file path) and keeps it out
        /// of the response.
        message: String,
    },

    /// Connection pool exhausted.
    #[error("connection pool exhausted for {backend_name}")]
    PoolExhausted {
        /// Backend identifier whose pool was exhausted.
        backend_name: String,
    },

    /// The backend cancelled the operation because it exceeded a server-side
    /// time limit.
    ///
    /// This is a *statement*-level deadline (PostgreSQL `statement_timeout`
    /// → SQLSTATE `57014`, MongoDB `maxTimeMS` → `MaxTimeMSExpired`, an
    /// explicit SQLite `interrupt`), not a connection-level failure: the
    /// backend is healthy and reachable, and it deliberately stopped *this*
    /// statement. That distinction is why it does not map onto
    /// [`Self::Unavailable`] — the server is fine, the query was too
    /// expensive — and why the REST layer answers `504` rather than `503`
    /// (see `helios_rest::error`, issue #353).
    ///
    /// Lock-wait expiry is deliberately **not** this variant. SQLite's
    /// `SQLITE_BUSY` after `busy_timeout` means "someone else held the write
    /// lock", which a retry genuinely resolves, so it classifies as
    /// [`Self::Unavailable`] (503 + `Retry-After`) instead.
    #[error("{backend_name} operation timed out: {message}")]
    Timeout {
        /// Backend identifier (e.g., `postgres`).
        backend_name: String,
        /// Human-readable failure detail, including the driver context. Never
        /// surfaced to HTTP clients — the REST layer logs it and replies with a
        /// fixed, backend-agnostic message.
        message: String,
    },

    /// The requested capability is not supported by this backend.
    #[error("capability '{capability}' not supported by {backend_name}")]
    UnsupportedCapability {
        /// Backend identifier.
        backend_name: String,
        /// Capability name that was requested.
        capability: String,
    },

    /// Schema migration error.
    #[error("schema migration failed: {message}")]
    MigrationError {
        /// Migration failure detail.
        message: String,
    },

    /// The backend's configuration is invalid (an unknown `sslmode`, an
    /// unreadable certificate file, ...). Raised at startup, before any
    /// request; the message says what to change.
    #[error("invalid {backend_name} configuration: {message}")]
    InvalidConfiguration {
        /// Backend identifier.
        backend_name: String,
        /// What is wrong and how to fix it.
        message: String,
    },

    /// Internal backend error.
    #[error("internal error in {backend_name}: {message}")]
    Internal {
        /// Backend identifier.
        backend_name: String,
        /// Human-readable failure detail.
        message: String,
        /// Underlying error, when one is available.
        #[source]
        source: Option<Box<dyn std::error::Error + Send + Sync>>,
    },

    /// Query execution error.
    #[error("query execution failed: {message}")]
    QueryError {
        /// Failure detail from the database driver.
        message: String,
    },

    /// Serialization/deserialization error.
    #[error("serialization error: {message}")]
    SerializationError {
        /// Failure detail from the serializer.
        message: String,
    },
}

impl BackendError {
    /// Whether this is a transient infrastructure failure (the backend is
    /// down, unreachable or saturated) rather than a fault in the request or
    /// the server: [`Self::Unavailable`], [`Self::ConnectionFailed`] and
    /// [`Self::PoolExhausted`].
    ///
    /// This is the single definition of "transient" for the layers that answer
    /// `503` rather than `500` for these errors, so adding a variant here
    /// changes their status codes together (#2048).
    /// [`Self::Timeout`] is deliberately not included: it is a `504`.
    pub fn is_unavailable(&self) -> bool {
        matches!(
            self,
            BackendError::Unavailable { .. }
                | BackendError::ConnectionFailed { .. }
                | BackendError::PoolExhausted { .. }
        )
    }
}

/// The client text of a server-side storage fault; the detail is logged.
pub const INTERNAL_STORAGE_TEXT: &str = "internal storage error; the server log has the detail";

/// The client text of a transaction whose commit outcome could not be learned;
/// the backend detail is logged.
pub const COMMIT_OUTCOME_UNKNOWN_TEXT: &str = "the outcome of the storage commit is unknown: the change may or may not be stored; \
     check the stored state before retrying";

/// The client text of a transaction the backend rolled back; the backend
/// detail is logged.
pub const TRANSACTION_ROLLED_BACK_TEXT: &str =
    "the storage transaction was rolled back; the server log has the detail";

impl StorageError {
    /// Whether this error is a transient backend failure; see
    /// [`BackendError::is_unavailable`].
    pub fn is_unavailable(&self) -> bool {
        matches!(self, StorageError::Backend(e) if e.is_unavailable())
    }

    /// The text a client may see for this error, by the rule the REST error
    /// path applies: a server-side fault (internal, query, serialization,
    /// migration, configuration, timeout) is [`INTERNAL_STORAGE_TEXT`] with the
    /// detail logged at `warn`; a transaction the backend aborted, rolled back
    /// or could not confirm is a fixed sentence per variant, without the
    /// backend's `reason`, which is logged at `warn`; an unavailable backend
    /// keeps the message its backend worded for clients; any other error is
    /// about the request and keeps its text. For outputs other than the HTTP
    /// error body: receipts, job status, UI alerts, audit outcome descriptions.
    pub fn client_text(&self) -> String {
        match self {
            StorageError::Transaction(
                transaction @ (TransactionError::Transient { .. }
                | TransactionError::CommitOutcomeUnknown { .. }
                | TransactionError::RolledBack { .. }
                | TransactionError::TooLargeForCache { .. }),
            ) => {
                tracing::warn!(error = %self, "storage error withheld from a client-visible output");
                match transaction {
                    TransactionError::Transient { attempts, .. } => format!(
                        "the storage backend aborted the write on a transient error after \
                         {attempts} attempt(s); retry the request"
                    ),
                    TransactionError::CommitOutcomeUnknown { .. } => {
                        COMMIT_OUTCOME_UNKNOWN_TEXT.to_string()
                    }
                    TransactionError::TooLargeForCache { entries, .. } => format!(
                        "the transaction ({entries} entries) did not fit in the storage engine \
                         cache and was rolled back"
                    ),
                    _ => TRANSACTION_ROLLED_BACK_TEXT.to_string(),
                }
            }
            StorageError::Backend(
                BackendError::Internal { .. }
                | BackendError::QueryError { .. }
                | BackendError::SerializationError { .. }
                | BackendError::MigrationError { .. }
                | BackendError::InvalidConfiguration { .. }
                | BackendError::Timeout { .. },
            ) => {
                tracing::warn!(error = %self, "storage error withheld from a client-visible output");
                INTERNAL_STORAGE_TEXT.to_string()
            }
            StorageError::Backend(
                BackendError::Unavailable { message, .. }
                | BackendError::ConnectionFailed { message, .. },
            ) => message.clone(),
            other => other.to_string(),
        }
    }
}

/// Errors related to bulk export operations.
#[derive(Error, Debug)]
pub enum BulkExportError {
    /// The export job was not found.
    #[error("export job not found: {job_id}")]
    JobNotFound {
        /// Identifier of the export job.
        job_id: String,
    },

    /// The job is in an invalid state for the requested operation.
    #[error("invalid job state: job {job_id} is {actual}, expected {expected}")]
    InvalidJobState {
        /// Identifier of the export job.
        job_id: String,
        /// State required for the operation.
        expected: String,
        /// State the job is currently in.
        actual: String,
    },

    /// The resource type cannot be exported.
    #[error("resource type '{resource_type}' is not exportable")]
    TypeNotExportable {
        /// FHIR resource type that cannot be exported.
        resource_type: String,
    },

    /// Invalid export request.
    #[error("invalid export request: {message}")]
    InvalidRequest {
        /// Human-readable explanation of the failure.
        message: String,
    },

    /// The specified group was not found.
    #[error("group not found: {group_id}")]
    GroupNotFound {
        /// Identifier of the missing group.
        group_id: String,
    },

    /// The output format is not supported.
    #[error("unsupported export format: {format}")]
    UnsupportedFormat {
        /// Requested output format.
        format: String,
    },

    /// Invalid type filter.
    #[error("invalid type filter for {resource_type}: {message}")]
    InvalidTypeFilter {
        /// FHIR resource type the filter applied to.
        resource_type: String,
        /// Human-readable explanation of the failure.
        message: String,
    },

    /// The export was cancelled.
    #[error("export job {job_id} was cancelled")]
    Cancelled {
        /// Identifier of the cancelled job.
        job_id: String,
    },

    /// Error writing export output.
    #[error("export write error: {message}")]
    WriteError {
        /// Underlying write failure detail.
        message: String,
    },

    /// Too many concurrent exports.
    #[error("too many concurrent exports (maximum: {max_concurrent})")]
    TooManyConcurrentExports {
        /// Configured concurrency cap.
        max_concurrent: u32,
    },

    /// The worker lease for this job was lost (reclaimed by another worker).
    #[error("export job {job_id} lease lost (reclaimed by another worker)")]
    LeaseLost {
        /// Identifier of the job whose lease was lost.
        job_id: String,
    },
}

/// Errors related to bulk submit operations.
#[derive(Error, Debug)]
pub enum BulkSubmitError {
    /// The submission was not found.
    #[error("submission not found: {submitter}/{submission_id}")]
    SubmissionNotFound {
        /// Submitter identifier.
        submitter: String,
        /// Submission identifier.
        submission_id: String,
    },

    /// The manifest was not found.
    #[error("manifest not found: {submission_id}/{manifest_id}")]
    ManifestNotFound {
        /// Parent submission identifier.
        submission_id: String,
        /// Manifest identifier.
        manifest_id: String,
    },

    /// The submission is in an invalid state for the requested operation.
    #[error("invalid submission state: {submission_id} is {actual}, expected {expected}")]
    InvalidState {
        /// Submission identifier.
        submission_id: String,
        /// State required for the operation.
        expected: String,
        /// State the submission is currently in.
        actual: String,
    },

    /// The submission is already complete.
    #[error("submission {submission_id} is already complete")]
    AlreadyComplete {
        /// Submission identifier.
        submission_id: String,
    },

    /// The submission was aborted.
    #[error("submission {submission_id} was aborted: {reason}")]
    Aborted {
        /// Submission identifier.
        submission_id: String,
        /// Human-readable abort reason.
        reason: String,
    },

    /// Maximum errors exceeded.
    #[error("submission {submission_id} exceeded maximum errors ({max_errors})")]
    MaxErrorsExceeded {
        /// Submission identifier.
        submission_id: String,
        /// Configured per-submission error cap.
        max_errors: u32,
    },

    /// Error parsing NDJSON entry.
    #[error("parse error at line {line}: {message}")]
    ParseError {
        /// 1-based line number where parsing failed.
        line: u64,
        /// Parser failure detail.
        message: String,
    },

    /// Invalid resource in submission.
    #[error("invalid resource at line {line}: {message}")]
    InvalidResource {
        /// 1-based line number of the invalid resource.
        line: u64,
        /// Validation failure detail.
        message: String,
    },

    /// Duplicate submission ID.
    #[error("duplicate submission: {submitter}/{submission_id}")]
    DuplicateSubmission {
        /// Submitter identifier.
        submitter: String,
        /// Submission identifier that was reused.
        submission_id: String,
    },

    /// Error replacing manifest.
    #[error("cannot replace manifest {manifest_url}: {reason}")]
    ManifestReplacementError {
        /// URL of the manifest that could not be replaced.
        manifest_url: String,
        /// Human-readable reason for the failure.
        reason: String,
    },

    /// A submitted file's body could not be read to the end (#1127) — a broken
    /// connection, a timeout, or a resume that could not be completed. The
    /// message is the reader's own, so the cause reaches the manifest's error
    /// artifact unprefixed; the reader's error is kept as `source`.
    #[error("{message}")]
    InputStream {
        /// The reader's own failure message, reproduced verbatim.
        message: String,
        /// The underlying reader error, when one is available.
        #[source]
        source: Option<Box<dyn std::error::Error + Send + Sync>>,
    },

    /// Rollback failed.
    #[error("rollback failed for submission {submission_id}: {message}")]
    RollbackFailed {
        /// Submission identifier.
        submission_id: String,
        /// Rollback failure detail.
        message: String,
    },
}

/// Result type alias for storage operations.
pub type StorageResult<T> = Result<T, StorageError>;

/// Result type alias for search operations.
pub type SearchResult<T> = Result<T, SearchError>;

/// Result type alias for transaction operations.
pub type TransactionResult<T> = Result<T, TransactionError>;

// Implement conversions from common error types

impl From<serde_json::Error> for StorageError {
    fn from(err: serde_json::Error) -> Self {
        StorageError::Backend(BackendError::SerializationError {
            message: err.to_string(),
        })
    }
}

impl From<std::io::Error> for BackendError {
    fn from(err: std::io::Error) -> Self {
        BackendError::Internal {
            backend_name: "unknown".to_string(),
            message: err.to_string(),
            source: Some(Box::new(err)),
        }
    }
}

/// Classifies a `rusqlite` error into a [`BackendError`], preserving the
/// driver's `ErrorCode` rather than collapsing everything to `Internal`.
///
/// `context` is prepended to the driver text so the caller's description of
/// *what* it was doing survives classification.
///
/// - `SQLITE_INTERRUPT` — the statement was deliberately cancelled
///   (`Connection::interrupt`) → [`BackendError::Timeout`] (504).
/// - `SQLITE_BUSY` / `SQLITE_LOCKED` — the `busy_timeout` elapsed waiting for
///   the write lock. The database is healthy and merely contended, and a retry
///   usually succeeds, so this is [`BackendError::Unavailable`] (503 +
///   `Retry-After`) — *not* `Timeout`. Before #353 it was a 500, which told
///   clients a transient lock conflict was a server defect.
/// - everything else — unchanged: [`BackendError::Internal`], with the message
///   this helper's callers produced before.
///
/// The message keeps at most [`MAX_DRIVER_TEXT_LEN`] bytes of the driver text.
/// SQLite's text for a statement it cannot prepare includes the statement,
/// which for a search is as long as the request that produced it, and the
/// message is logged wherever the error is.
#[cfg(feature = "sqlite")]
pub fn classify_sqlite_error(context: &str, err: rusqlite::Error) -> BackendError {
    use rusqlite::ErrorCode;

    // `sqlite_error_code()` is rusqlite's own accessor for the primary result
    // code; it yields `None` for the non-`SqliteFailure` variants (e.g.
    // `QueryReturnedNoRows`, a type-conversion failure), which correctly fall
    // through to `Internal` below.
    let code = err.sqlite_error_code();
    let message = bounded_driver_text(if context.is_empty() {
        err.to_string()
    } else {
        format!("{context}: {err}")
    });

    match code {
        Some(ErrorCode::OperationInterrupted) => BackendError::Timeout {
            backend_name: "sqlite".to_string(),
            message,
        },
        _ if is_sqlite_busy_or_locked(&err) => sqlite_unavailable(context, &err),
        _ => BackendError::Internal {
            backend_name: "sqlite".to_string(),
            message,
            source: Some(Box::new(err)),
        },
    }
}

/// Most bytes of driver error text [`classify_sqlite_error`] keeps in a
/// message.
#[cfg(feature = "sqlite")]
pub const MAX_DRIVER_TEXT_LEN: usize = 1024;

/// Cuts `text` to [`MAX_DRIVER_TEXT_LEN`] bytes, at a character boundary, and
/// says how many bytes were left out.
#[cfg(feature = "sqlite")]
fn bounded_driver_text(mut text: String) -> String {
    if text.len() <= MAX_DRIVER_TEXT_LEN {
        return text;
    }
    let mut end = MAX_DRIVER_TEXT_LEN;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let omitted = text.len() - end;
    text.truncate(end);
    text.push_str(&format!("... ({omitted} more bytes omitted)"));
    text
}

/// Whether `err` is `SQLITE_BUSY` or `SQLITE_LOCKED`: the `busy_timeout`
/// elapsed waiting for a lock held by another connection.
///
/// The one definition of "SQLite is merely contended" —
/// [`classify_sqlite_error`] maps it to [`BackendError::Unavailable`], and the
/// transaction Bundle path maps it to [`TransactionError::Transient`] (#1636),
/// so the two cannot disagree about which codes count.
#[cfg(feature = "sqlite")]
pub(crate) fn is_sqlite_busy_or_locked(err: &rusqlite::Error) -> bool {
    use rusqlite::ErrorCode;

    matches!(
        err.sqlite_error_code(),
        Some(ErrorCode::DatabaseBusy) | Some(ErrorCode::DatabaseLocked)
    )
}

#[cfg(feature = "sqlite")]
impl From<rusqlite::Error> for StorageError {
    fn from(err: rusqlite::Error) -> Self {
        StorageError::Backend(classify_sqlite_error("", err))
    }
}

#[cfg(feature = "sqlite")]
impl From<r2d2::Error> for StorageError {
    fn from(_err: r2d2::Error) -> Self {
        StorageError::Backend(BackendError::PoolExhausted {
            backend_name: "sqlite".to_string(),
        })
    }
}

/// Client text for a backend connection that could not be obtained.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
const CONNECTION_FAILED_TEXT: &str = "the database could not be reached; retry the request";

/// Client text for a SQLite database that is busy or locked.
#[cfg(feature = "sqlite")]
const SQLITE_BUSY_TEXT: &str = "the database is busy; retry the request";

/// Client text for a PostgreSQL server that is not accepting connections.
#[cfg(feature = "postgres")]
const POSTGRES_UNAVAILABLE_TEXT: &str =
    "the database is not accepting connections; retry the request";

/// `"{context}: {text}"`, or `text` alone when there is no context.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
fn with_context(context: &str, text: &str) -> String {
    if context.is_empty() {
        text.to_string()
    } else {
        format!("{context}: {text}")
    }
}

/// A [`BackendError::ConnectionFailed`] for a request-path pool acquisition
/// that failed. The driver's text goes to the log: an r2d2 or deadpool
/// failure carries the last connect error, and for a file-backed SQLite
/// database that is the file path. The client learns that the database could
/// not be reached and that the request is retryable, which is what the 503
/// is for.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) fn connection_failed(
    backend_name: &str,
    detail: &dyn std::fmt::Display,
) -> BackendError {
    tracing::warn!(
        backend = backend_name,
        error = %detail,
        "backend connection could not be obtained"
    );
    BackendError::ConnectionFailed {
        backend_name: backend_name.to_string(),
        message: CONNECTION_FAILED_TEXT.to_string(),
    }
}

/// A [`BackendError::Unavailable`] for `SQLITE_BUSY` / `SQLITE_LOCKED`, with
/// the driver text in the log and the fixed client text in the message, as
/// [`mongodb_unavailable`] does for its driver.
#[cfg(feature = "sqlite")]
pub(crate) fn sqlite_unavailable(context: &str, detail: &dyn std::fmt::Display) -> BackendError {
    tracing::warn!(context, error = %detail, "SQLite is busy or locked");
    BackendError::Unavailable {
        backend_name: "sqlite".to_string(),
        message: with_context(context, SQLITE_BUSY_TEXT),
    }
}

/// A [`BackendError::Unavailable`] for a PostgreSQL connection-capacity or
/// shutdown SQLSTATE, with the driver text in the log and the fixed client
/// text in the message.
#[cfg(feature = "postgres")]
fn postgres_unavailable(context: &str, detail: &dyn std::fmt::Display) -> BackendError {
    tracing::warn!(context, error = %detail, "PostgreSQL is not accepting connections");
    BackendError::Unavailable {
        backend_name: "postgres".to_string(),
        message: with_context(context, POSTGRES_UNAVAILABLE_TEXT),
    }
}

/// A [`BackendError::Unavailable`] for a `health_check` whose probe query
/// failed. The driver text goes to the log and the message is the operation
/// and the fixed client text, because every layer serves an `Unavailable`
/// message to the client.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) fn health_check_unavailable(
    backend_name: &str,
    detail: &dyn std::fmt::Display,
) -> BackendError {
    tracing::warn!(
        backend = backend_name,
        error = %detail,
        "backend health check failed"
    );
    BackendError::Unavailable {
        backend_name: backend_name.to_string(),
        message: with_context("Health check failed", CONNECTION_FAILED_TEXT),
    }
}

/// Client text for an object store that could not be reached.
#[cfg(feature = "s3")]
pub(crate) const OBJECT_STORE_UNAVAILABLE_TEXT: &str =
    "the object store could not be reached; retry the request";

/// Client text for an object store that is throttling requests.
#[cfg(feature = "s3")]
pub(crate) const OBJECT_STORE_THROTTLED_TEXT: &str =
    "the object store is throttling requests; retry the request";

/// Client text for a conditional write the object store refused as conflicting.
#[cfg(feature = "s3")]
pub(crate) const OBJECT_STORE_CONFLICT_TEXT: &str =
    "the object store reported a conflicting concurrent write; retry the request";

/// Client text for a bucket that is missing or not visible to the credentials.
#[cfg(feature = "s3")]
pub(crate) const OBJECT_STORE_BUCKET_TEXT: &str =
    "the object store bucket is not accessible; the server log has the detail";

/// Client text for an object store that refused the server's credentials.
#[cfg(feature = "s3")]
pub(crate) const OBJECT_STORE_ACCESS_TEXT: &str =
    "the object store refused the server's credentials; the server log has the detail";

/// A [`BackendError::Unavailable`] for the S3 backend with the SDK or service
/// text in the log and a fixed client sentence in the message, as the other
/// backends do: the detail names the endpoint, the bucket and the provider's
/// wording, none of which belongs in a 503 body.
#[cfg(feature = "s3")]
pub(crate) fn s3_unavailable(
    what: &str,
    text: &str,
    detail: &dyn std::fmt::Display,
) -> BackendError {
    tracing::warn!(what, error = %detail, "S3 request failed");
    BackendError::Unavailable {
        backend_name: "s3".to_string(),
        message: text.to_string(),
    }
}

/// Classifies a `tokio_postgres` error into a [`BackendError`] by SQLSTATE,
/// preserving the code rather than collapsing everything to `Internal`.
///
/// `context` is prepended to the driver text so the caller's description of
/// *what* it was doing survives classification.
///
/// SQLSTATE is the only stable signal here: PostgreSQL localizes error
/// *messages* through `lc_messages`, so matching on the text
/// ("canceling statement due to statement timeout") breaks on any server not
/// running an English locale. Classification must therefore happen while the
/// typed error is still in hand — once it has been through `format!` the code
/// is gone (issue #353).
///
/// - `57014 query_canceled` — the statement exceeded `statement_timeout` (see
///   `HFS_PG_STATEMENT_TIMEOUT_MS`) or was cancelled by `pg_cancel_backend`
///   → [`BackendError::Timeout`] (504).
/// - `53300 too_many_connections`, `53400 configuration_limit_exceeded`,
///   `57P01 admin_shutdown`, `57P02 crash_shutdown`, `57P03 cannot_connect_now`
///   — the server is saturated or going away, and a retry may well land
///   → [`BackendError::Unavailable`] (503 + `Retry-After`).
/// - everything else — unchanged: [`BackendError::Internal`], byte-for-byte the
///   message this helper's callers produced before.
///
/// Deliberately **not** reclassified here: `40001 serialization_failure` and
/// `40P01 deadlock_detected`. Both are retryable, but deciding what a FHIR
/// client should see for a write conflict is a separate question from
/// timeouts, and silently 503-ing a deadlock could mask a real lock-ordering
/// defect.
#[cfg(feature = "postgres")]
pub fn classify_postgres_error(context: &str, err: tokio_postgres::Error) -> BackendError {
    use tokio_postgres::error::SqlState;

    // `SqlState` is compared with `==`, never matched as a pattern: it is a
    // newtype over an enum with an `Other(Box<str>)` variant, which makes it
    // non-structural-match, so `SqlState::QUERY_CANCELED` in a pattern position
    // does not compile.
    let code = err.code().cloned();
    let message = if context.is_empty() {
        err.to_string()
    } else {
        format!("{context}: {err}")
    };

    if code.as_ref() == Some(&SqlState::QUERY_CANCELED) {
        return BackendError::Timeout {
            backend_name: "postgres".to_string(),
            message,
        };
    }

    let unavailable = matches!(
        code.as_ref(),
        Some(c) if *c == SqlState::TOO_MANY_CONNECTIONS
            || *c == SqlState::CONFIGURATION_LIMIT_EXCEEDED
            || *c == SqlState::ADMIN_SHUTDOWN
            || *c == SqlState::CRASH_SHUTDOWN
            || *c == SqlState::CANNOT_CONNECT_NOW
    );
    if unavailable {
        return postgres_unavailable(context, &err);
    }

    BackendError::Internal {
        backend_name: "postgres".to_string(),
        message,
        source: Some(Box::new(err)),
    }
}

#[cfg(feature = "postgres")]
impl From<tokio_postgres::Error> for StorageError {
    fn from(err: tokio_postgres::Error) -> Self {
        StorageError::Backend(classify_postgres_error("", err))
    }
}

/// MongoDB server error code for a query that exceeded `maxTimeMS`.
#[cfg(feature = "mongodb")]
const MONGO_MAX_TIME_MS_EXPIRED: i32 = 50;
/// MongoDB server error code for an operation that exceeded its time limit.
#[cfg(feature = "mongodb")]
const MONGO_EXCEEDED_TIME_LIMIT: i32 = 262;

/// Server error codes that mean the node could not serve a command just now: an election, a
/// restart, a step-down (#2302, #2334). `classify_mongodb_error` answers a failed command that
/// carries one of them [`BackendError::Unavailable`] for every query and write it classifies
/// (#2334), and the backend's `read_driver_error` reads the same list. So does `retry::exhausted`,
/// for the error a `$bulk-submit` write or ingest read is left with (#2383). The driver retries a
/// read once (`retryReads`) on every one of them except 10058 LegacyNotPrimary, so a read that
/// still carries one of the others has outlasted that retry. 10058 is a not-primary state-change
/// code the driver does not retry a read on, so it reaches HFS on the first attempt. A
/// multi-document write (`delete_many`, `update_many`) gets no driver retry at all.
///
/// This mirrors the mongodb 3.7 driver's `pub(crate)` `NOTWRITABLEPRIMARY_CODES` (10107
/// NotWritablePrimary, 13435 NotPrimaryNoSecondaryOk, 10058 LegacyNotPrimary) and
/// `RECOVERING_CODES` (11602 InterruptedDueToReplStateChange, 13436 NotPrimaryOrSecondary, 189
/// PrimarySteppedDown, 11600 InterruptedAtShutdown, 91 ShutdownInProgress), plus the rest of its
/// `RETRYABLE_READ_CODES` (6 HostUnreachable, 7 HostNotFound, 89 NetworkTimeout, 9001
/// SocketException, 134 ReadConcernMajorityNotAvailableYet).
///
/// 262 ExceededTimeLimit is deliberately left out although the driver retries it:
/// `classify_mongodb_error` answers it, with 50, as a server deadline (`Timeout`, 504), so the
/// unavailable and timed-out kinds stay disjoint.
#[cfg(feature = "mongodb")]
pub(crate) const TRANSIENT_READ_SERVER_CODES: [i32; 13] = [
    10107, 13435, 10058, 11602, 13436, 189, 11600, 91, 6, 7, 89, 9001, 134,
];

/// True when a failed command carries one of [`TRANSIENT_READ_SERVER_CODES`].
///
/// Not part of `retry::is_transient_mongo_error`, which also decides which writes
/// `retry::retry_transient_with` runs again; `retry::exhausted` uses it alongside that predicate
/// (#2383). Only a failed command's own code counts: a write-concern error with one of these codes
/// means the write was applied, so it is not a refusal and stays `Internal` in
/// `classify_mongodb_error`.
#[cfg(feature = "mongodb")]
pub(crate) fn is_transient_read_server_error(err: &mongodb::error::Error) -> bool {
    matches!(
        err.kind.as_ref(),
        mongodb::error::ErrorKind::Command(command)
            if TRANSIENT_READ_SERVER_CODES.contains(&command.code)
    )
}

/// The client-facing text of a driver-free MongoDB [`BackendError::Unavailable`]
/// (#2303). REST sends the message to the client verbatim as the 503 text, so it
/// carries no driver text. The only non-test reader is
/// [`mongodb_unavailable_detail`] (which [`mongodb_unavailable`] calls), so this is
/// the one definition (#2325).
#[cfg(feature = "mongodb")]
const MONGODB_UNAVAILABLE_TEXT: &str = "the database is temporarily unavailable; retry the request";

/// The server error code a MongoDB driver error carries; `None` for a transport,
/// pool or server-selection failure.
#[cfg(feature = "mongodb")]
pub(crate) fn mongodb_error_code(err: &mongodb::error::Error) -> Option<i32> {
    use mongodb::error::{ErrorKind, WriteFailure};

    match err.kind.as_ref() {
        ErrorKind::Command(command) => Some(command.code),
        ErrorKind::Write(WriteFailure::WriteError(write)) => Some(write.code),
        ErrorKind::Write(WriteFailure::WriteConcernError(concern)) => Some(concern.code),
        _ => None,
    }
}

/// The one place a driver-free MongoDB [`BackendError::Unavailable`] is built and
/// the one place its hidden driver error is logged (#2303, #2325).
///
/// `classify_mongodb_error` and the backend's `read_driver_error` build their
/// `Unavailable` here, so they share one client text and one log line. So do
/// `retry::exhausted`, `reindex_pipeline`'s `PageFailure`, `health_check`,
/// `readiness_check` and `schema::check_required_query_indexes` (#2324). A path
/// with no driver error in hand (a server reply document, or a `StorageError`
/// that wraps one) uses [`mongodb_unavailable_detail`], which this calls.
///
/// The client text is `"{context}: the database is temporarily unavailable; retry
/// the request"`, or the bare advice when `context` is empty. The log line is one
/// `warn` with the constant message `MongoDB is temporarily unavailable` and the
/// fields `context`, `error_code` (only when the server sent a code) and `error`
/// (the driver error, which can name the topology and every server address). An
/// alert on that message matches every path that calls this.
///
/// `classify_mongodb_error` calls it for its transport, server-selection and
/// state-change arm (#2334). New paths call it rather than build
/// their own.
#[cfg(feature = "mongodb")]
pub(crate) fn mongodb_unavailable(context: &str, err: &mongodb::error::Error) -> BackendError {
    mongodb_unavailable_detail(context, mongodb_error_code(err), err)
}

/// [`mongodb_unavailable`] for a failure that is not a driver error in hand: a
/// server reply document, or a `StorageError` that wraps one (#2324).
///
/// It gives the same client text and the same `warn` line as
/// [`mongodb_unavailable`]; this is the one `warn!` call site. `error_code` is
/// the server code as the caller read it (`None` when there is none), and
/// `detail` is what the log line records as `error`.
#[cfg(feature = "mongodb")]
pub(crate) fn mongodb_unavailable_detail(
    context: &str,
    error_code: Option<i32>,
    detail: &dyn std::fmt::Display,
) -> BackendError {
    tracing::warn!(
        context,
        error_code,
        error = %detail,
        "MongoDB is temporarily unavailable"
    );
    BackendError::Unavailable {
        backend_name: "mongodb".to_string(),
        message: if context.is_empty() {
            MONGODB_UNAVAILABLE_TEXT.to_string()
        } else {
            format!("{context}: {MONGODB_UNAVAILABLE_TEXT}")
        },
    }
}

/// Classifies a MongoDB driver error into a [`BackendError`], preserving the
/// server error code rather than collapsing everything to `Internal`.
///
/// `context` names what the caller was doing and survives classification. A
/// `Timeout` or `Internal` carries `"{context}: {err}"`. An `Unavailable`
/// carries `"{context}: the database is temporarily unavailable; retry the
/// request"` (no prefix when `context` is empty), because the REST layer sends
/// an `Unavailable` message to the client verbatim and a server-selection error
/// names the topology and every server address; the `Unavailable` and its
/// `warn` line come from `mongodb_unavailable` (#2303, #2325), so the driver
/// text goes to the log instead.
///
/// - `MaxTimeMSExpired` (50) / `ExceededTimeLimit` (262) — the server stopped
///   the operation at its deadline → [`BackendError::Timeout`] (504).
/// - `Io` / `ConnectionPoolCleared` / `ServerSelection` — transport or
///   topology failure → [`BackendError::Unavailable`] (503 + `Retry-After`),
///   with the driver text logged rather than returned. Since #2334 the same
///   goes for a failed command whose code is in `TRANSIENT_READ_SERVER_CODES`
///   (the node is not, or no longer, the primary, is recovering or shutting
///   down, or could not reach another node: an election, a step-down, a
///   restart). A write-concern error with such a code stays `Internal`: it
///   means the write was applied.
/// - everything else — unchanged: [`BackendError::Internal`], byte-for-byte the
///   message this helper's callers produced before.
///
/// Search commands can set `maxTimeMS` from an optional whole-search deadline.
/// Optional planner probes classify their own shorter timeouts before this helper.
/// The cross-tenant `count_by_tenant` aggregate has a separate budget (#1828,
/// `MongoBackendConfig::count_by_tenant_max_time_ms`). `maxTimeMS` bounds server
/// execution at interrupt points; server selection, pool checkout and socket
/// time are outside it.
#[cfg(feature = "mongodb")]
pub fn classify_mongodb_error(context: &str, err: mongodb::error::Error) -> BackendError {
    use mongodb::error::ErrorKind;

    // `Unavailable` is checked first: its text carries no driver text, so the
    // message built below (which does) is only paid for on the other two paths.
    // The unavailable and timed-out kinds are disjoint, because 50 and 262 are not
    // in `TRANSIENT_READ_SERVER_CODES`, so the order changes nothing else.
    let unreachable = matches!(
        err.kind.as_ref(),
        ErrorKind::Io(_)
            | ErrorKind::ConnectionPoolCleared { .. }
            | ErrorKind::ServerSelection { .. }
    ) || is_transient_read_server_error(&err);
    if unreachable {
        // A server-selection error spells out the topology and every server
        // address, and a state-change reply's text names the node as well
        // (#2334). REST sends an `Unavailable` message to the client as the 503
        // text, so the driver text goes to the log only, through
        // `mongodb_unavailable` (#2303, #2325).
        return mongodb_unavailable(context, &err);
    }

    let message = if context.is_empty() {
        err.to_string()
    } else {
        format!("{context}: {err}")
    };

    let timed_out = matches!(
        err.kind.as_ref(),
        ErrorKind::Command(cmd)
            if cmd.code == MONGO_MAX_TIME_MS_EXPIRED || cmd.code == MONGO_EXCEEDED_TIME_LIMIT
    );
    if timed_out {
        return BackendError::Timeout {
            backend_name: "mongodb".to_string(),
            message,
        };
    }

    BackendError::Internal {
        backend_name: "mongodb".to_string(),
        message,
        source: Some(Box::new(err)),
    }
}

#[cfg(feature = "mongodb")]
impl From<mongodb::error::Error> for StorageError {
    fn from(err: mongodb::error::Error) -> Self {
        StorageError::Backend(classify_mongodb_error("", err))
    }
}

/// The client-facing text of an Elasticsearch [`BackendError::Unavailable`]
/// (#2385). REST sends an `Unavailable` message to the client verbatim as the 503
/// text and bulk ingest copies it into receipts, so it carries no transport
/// error. The only non-test reader is [`elasticsearch_unavailable_message`], so
/// this is the one definition.
#[cfg(feature = "elasticsearch")]
const ELASTICSEARCH_UNAVAILABLE_TEXT: &str =
    "the search index is temporarily unavailable; retry the request";

/// The client text of an Elasticsearch [`BackendError::Unavailable`], and the one
/// place its hidden detail is logged (#2385). This is the one `warn!` call site.
///
/// `detail` is what the log line records as `error`: the transport error (which
/// names the Elasticsearch host and port, the index and the query string), or the
/// Elasticsearch status and response body. The client text is `"{context}: the
/// search index is temporarily unavailable; retry the request"`, or the bare
/// advice when `context` is empty. The log line is one `warn` with the constant
/// message `Elasticsearch is temporarily unavailable` and the fields `context` and
/// `error`, so one alert on that message matches every path.
///
/// A path that holds a [`BackendError`] wants [`elasticsearch_unavailable`], which
/// calls this. This form is for the path that needs only the text: `send_bulk_index`
/// builds one failure per batch and fans it out to every resource of the batch, so
/// the batch logs once rather than once per document.
#[cfg(feature = "elasticsearch")]
pub(crate) fn elasticsearch_unavailable_message(
    context: &str,
    detail: &dyn std::fmt::Display,
) -> String {
    tracing::warn!(
        context,
        error = %detail,
        "Elasticsearch is temporarily unavailable"
    );
    if context.is_empty() {
        ELASTICSEARCH_UNAVAILABLE_TEXT.to_string()
    } else {
        format!("{context}: {ELASTICSEARCH_UNAVAILABLE_TEXT}")
    }
}

/// The one place an Elasticsearch [`BackendError::Unavailable`] is built (#2385).
///
/// Every Elasticsearch path that answers `Unavailable` goes through this or
/// through [`elasticsearch_unavailable_message`], which it calls, so they share
/// one client text and one log line. The paths that hold a [`BackendError`] call
/// this: the search read path (`search_impl::send_read_with_retry`), the
/// single-document write path (`storage::send_write_once` and
/// `send_write_with_retry`), the index setup (`schema::ensure_index`) and the
/// backend's `health_check` and `initialize`. The `_bulk` writer
/// (`storage::send_bulk_index`) calls the text-only form for each transient
/// failure, whether a transport error or an Elasticsearch answer, and
/// `write_search_page` wraps the text in the `Unavailable`. New paths call one of
/// the two rather than build their own.
///
/// `context` names only the operation. The index name, the host, the URL, the
/// query string, the Elasticsearch response body and the transport error all go
/// to `detail`, which is logged and never returned.
///
/// The text says "the search index", not "the database": Elasticsearch is only
/// ever the search secondary of a composite backend, whose primary is still
/// serving reads by id. It matches `bad_query_message`'s wording.
#[cfg(feature = "elasticsearch")]
pub(crate) fn elasticsearch_unavailable(
    context: &str,
    detail: &dyn std::fmt::Display,
) -> BackendError {
    BackendError::Unavailable {
        backend_name: "elasticsearch".to_string(),
        message: elasticsearch_unavailable_message(context, detail),
    }
}

/// Classifies a raw driver error into a [`StorageError`] in place, tagging it
/// with `context` — what the caller was doing when the driver failed.
///
/// This is the form every backend call site uses. It replaces the pre-#353
/// spelling, which stringified the driver error and so threw away the SQLSTATE
/// / `ErrorCode` that distinguishes a cancelled statement from a real defect:
///
/// ```ignore
/// // before — classification impossible, everything is a 500
/// .map_err(|e| internal_error(format!("Failed to prepare count_by_types: {e}")))?
/// // after
/// .or_query_error("Failed to prepare count_by_types")?
/// ```
///
/// A method rather than a `.map_err(|e| …)` closure, for two reasons beyond
/// brevity. First, the driver error type is named once, here, instead of being
/// re-bound at ~150 call sites. Second, the conversion sits on the call chain
/// rather than inside a closure body that only ever runs on failure, so
/// coverage tooling attributes it to the enclosing function instead of marking
/// every error-handling site in the backends as unexecuted — #353 rewrote all
/// of them at once, which made that reporting artifact impossible to miss.
///
/// The classification itself is unchanged and still lives in
/// `classify_sqlite_error` / `classify_postgres_error` / `classify_mongodb_error`,
/// where it is unit tested: a server-side deadline becomes
/// [`BackendError::Timeout`] (504), an unreachable or saturated server becomes
/// [`BackendError::Unavailable`] (503 + `Retry-After`), and everything else
/// stays [`BackendError::Internal`] (500) with byte-identical text to the
/// `internal_error(format!(…))` these call sites used before.
///
/// Because each impl is written for one concrete driver error type, a site
/// whose `Result` carries some other error (serde, chrono, a parse) fails to
/// compile rather than being silently mis-converted.
pub trait QueryErrorExt<T> {
    /// Converts a driver failure into a classified [`StorageError`], prefixing
    /// the driver text with `context`.
    fn or_query_error(self, context: &str) -> Result<T, StorageError>;
}

#[cfg(feature = "sqlite")]
impl<T> QueryErrorExt<T> for Result<T, rusqlite::Error> {
    fn or_query_error(self, context: &str) -> Result<T, StorageError> {
        self.map_err(|err| StorageError::Backend(classify_sqlite_error(context, err)))
    }
}

#[cfg(feature = "postgres")]
impl<T> QueryErrorExt<T> for Result<T, tokio_postgres::Error> {
    fn or_query_error(self, context: &str) -> Result<T, StorageError> {
        self.map_err(|err| StorageError::Backend(classify_postgres_error(context, err)))
    }
}

#[cfg(feature = "mongodb")]
impl<T> QueryErrorExt<T> for Result<T, mongodb::error::Error> {
    fn or_query_error(self, context: &str) -> Result<T, StorageError> {
        self.map_err(|err| StorageError::Backend(classify_mongodb_error(context, err)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_text_withholds_server_side_faults_and_keeps_the_rest() {
        let withheld = [
            BackendError::Internal {
                backend_name: "s3".to_string(),
                message: "DispatchFailure 127.0.0.1:59759".to_string(),
                source: None,
            },
            BackendError::QueryError {
                message: "syntax error at or near SELECT".to_string(),
            },
            BackendError::SerializationError {
                message: "expected value at line 1".to_string(),
            },
            BackendError::MigrationError {
                message: "migration 42 failed".to_string(),
            },
            BackendError::InvalidConfiguration {
                backend_name: "mongodb".to_string(),
                message: "mongodb://user:secret@host".to_string(),
            },
        ];
        for error in withheld {
            let text = StorageError::Backend(error).client_text();
            assert_eq!(text, INTERNAL_STORAGE_TEXT);
        }

        let unavailable = StorageError::Backend(BackendError::Unavailable {
            backend_name: "s3".to_string(),
            message: "the object store could not be reached; retry the request".to_string(),
        });
        assert_eq!(
            unavailable.client_text(),
            "the object store could not be reached; retry the request"
        );

        let not_found = StorageError::Resource(ResourceError::NotFound {
            resource_type: "Patient".to_string(),
            id: "p1".to_string(),
        });
        assert_eq!(not_found.client_text(), not_found.to_string());
    }

    #[test]
    fn client_text_withholds_the_backend_reason_of_a_failed_transaction() {
        const DRIVER_DETAIL: &str = "WriteConflict on fhir.resources at 10.0.3.7:27017";
        let transient = StorageError::Transaction(TransactionError::Transient {
            attempts: 6,
            reason: DRIVER_DETAIL.to_string(),
        });
        let unknown = StorageError::Transaction(TransactionError::CommitOutcomeUnknown {
            reason: DRIVER_DETAIL.to_string(),
        });
        let rolled_back = StorageError::Transaction(TransactionError::RolledBack {
            reason: DRIVER_DETAIL.to_string(),
        });
        let too_large = StorageError::Transaction(TransactionError::TooLargeForCache {
            cause: TooLargeForCacheCause::WriteSetTooLarge,
            entries: 250,
            reason: DRIVER_DETAIL.to_string(),
        });

        for error in [&transient, &unknown, &rolled_back, &too_large] {
            assert!(error.to_string().contains(DRIVER_DETAIL), "{error}");
            let text = error.client_text();
            assert!(!text.contains("WriteConflict"), "{text}");
            assert!(!text.contains("10.0.3.7"), "{text}");
            assert!(!text.contains("fhir.resources"), "{text}");
        }
        assert!(transient.client_text().contains("6 attempt(s)"));
        assert!(transient.client_text().contains("retry the request"));
        assert_eq!(unknown.client_text(), COMMIT_OUTCOME_UNKNOWN_TEXT);
        assert_eq!(rolled_back.client_text(), TRANSACTION_ROLLED_BACK_TEXT);
        assert!(too_large.client_text().contains("250 entries"));

        let timeout = StorageError::Transaction(TransactionError::Timeout { timeout_ms: 30_000 });
        assert_eq!(timeout.client_text(), timeout.to_string());
    }

    #[test]
    fn test_storage_error_display() {
        let err = StorageError::Resource(ResourceError::NotFound {
            resource_type: "Patient".to_string(),
            id: "123".to_string(),
        });
        assert_eq!(err.to_string(), "resource not found: Patient/123");
    }

    #[test]
    fn test_concurrency_error_display() {
        let err = ConcurrencyError::VersionConflict {
            resource_type: "Patient".to_string(),
            id: "123".to_string(),
            expected_version: "1".to_string(),
            actual_version: "2".to_string(),
        };
        assert_eq!(err.to_string(), "version conflict: expected 1, found 2");
    }

    #[test]
    fn test_tenant_error_display() {
        let err = TenantError::AccessDenied {
            tenant_id: TenantId::new("tenant-a"),
            resource_type: "Patient".to_string(),
            resource_id: "123".to_string(),
        };
        assert!(err.to_string().contains("access denied"));
    }

    #[test]
    fn test_search_error_display() {
        let err = SearchError::UnsupportedModifier {
            modifier: "contains".to_string(),
            param_type: "token".to_string(),
        };
        assert!(err.to_string().contains("unsupported modifier"));
    }

    #[test]
    fn test_validation_severity_display() {
        assert_eq!(ValidationSeverity::Error.to_string(), "error");
        assert_eq!(ValidationSeverity::Warning.to_string(), "warning");
        assert_eq!(ValidationSeverity::Information.to_string(), "information");
    }

    #[test]
    fn test_bulk_export_error_display() {
        let err = BulkExportError::JobNotFound {
            job_id: "abc-123".to_string(),
        };
        assert_eq!(err.to_string(), "export job not found: abc-123");

        let err = BulkExportError::InvalidJobState {
            job_id: "abc-123".to_string(),
            expected: "in-progress".to_string(),
            actual: "complete".to_string(),
        };
        assert!(err.to_string().contains("invalid job state"));
    }

    #[test]
    fn test_bulk_submit_error_display() {
        let err = BulkSubmitError::SubmissionNotFound {
            submitter: "test-system".to_string(),
            submission_id: "sub-123".to_string(),
        };
        assert_eq!(err.to_string(), "submission not found: test-system/sub-123");

        let err = BulkSubmitError::ParseError {
            line: 42,
            message: "invalid JSON".to_string(),
        };
        assert!(err.to_string().contains("line 42"));
    }

    /// A file body that breaks mid-stream must reach the manifest's error
    /// artifact as the reader wrote it — no `internal error in sqlite: ` and
    /// no `parse error at line N: ` in front of it (#1127) — and the io error
    /// must stay reachable through the standard `source()` chain.
    #[test]
    fn test_bulk_submit_input_stream_display_is_unprefixed() {
        let reader_message = "reading file http://host/patients.ndjson?[redacted]: \
                              connection reset by peer (gave up after 512 bytes and 3 retries)";
        let io_err = std::io::Error::new(std::io::ErrorKind::ConnectionReset, reader_message);

        let storage_err: StorageError = BulkSubmitError::InputStream {
            message: io_err.to_string(),
            source: Some(Box::new(io_err)),
        }
        .into();

        // `StorageError::BulkSubmit` is `#[error(transparent)]` and the
        // variant's Display is just `{message}`, so the two hops add nothing.
        assert_eq!(storage_err.to_string(), reader_message);

        // The io error is still walkable: StorageError → BulkSubmitError → io.
        let mut source = std::error::Error::source(&storage_err);
        let mut found_io = false;
        while let Some(err) = source {
            if err.downcast_ref::<std::io::Error>().is_some() {
                found_io = true;
                break;
            }
            source = err.source();
        }
        assert!(found_io, "the io error should be reachable via source()");
    }

    // ── Driver-error classification (issue #353) ────────────────────────────
    //
    // `rusqlite::Error` is constructible, so the SQLite classifier is unit
    // testable. `tokio_postgres::Error` and `mongodb::error::Error` have no
    // public constructors, so their classifiers are covered by the
    // testcontainer integration tests instead (see `tests/postgres_tests.rs`).

    /// Builds a `rusqlite::Error` carrying the given primary result code.
    #[cfg(feature = "sqlite")]
    fn sqlite_failure(primary_code: std::os::raw::c_int) -> rusqlite::Error {
        rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(primary_code), None)
    }

    /// An interrupted statement is a server-side deadline, not a server fault:
    /// it must classify as `Timeout` so the REST layer answers 504.
    #[cfg(feature = "sqlite")]
    #[test]
    fn test_classify_sqlite_interrupt_is_timeout() {
        // SQLITE_INTERRUPT == 9
        let err = classify_sqlite_error("Failed to execute search", sqlite_failure(9));
        assert!(
            matches!(err, BackendError::Timeout { ref backend_name, .. } if backend_name == "sqlite"),
            "SQLITE_INTERRUPT must classify as Timeout, got {err:?}"
        );
        // The caller's context survives classification.
        assert!(err.to_string().contains("Failed to execute search"));
    }

    /// A lock-wait expiry is contention, not an over-long query: a retry
    /// genuinely succeeds, so it must be `Unavailable` (503 + Retry-After),
    /// NOT `Timeout` (504, which advises against retrying). Before #353 this
    /// was a 500.
    #[cfg(feature = "sqlite")]
    #[test]
    fn test_classify_sqlite_busy_and_locked_are_unavailable() {
        // SQLITE_BUSY == 5, SQLITE_LOCKED == 6
        for code in [5, 6] {
            let err = classify_sqlite_error("Failed to insert resource", sqlite_failure(code));
            assert!(
                matches!(err, BackendError::Unavailable { .. }),
                "SQLite primary code {code} must classify as Unavailable, got {err:?}"
            );
        }
    }

    /// The busy text is the driver's and can name the file; the client gets
    /// the fixed text, with the context in front, and the driver text goes to
    /// the log.
    #[cfg(feature = "sqlite")]
    #[test]
    fn test_classify_sqlite_busy_leaves_the_driver_text_to_the_log() {
        let raw = sqlite_failure(5).to_string();
        let err = classify_sqlite_error("Failed to execute search", sqlite_failure(5));
        match err {
            BackendError::Unavailable { message, .. } => {
                assert_eq!(
                    message,
                    "Failed to execute search: the database is busy; retry the request"
                );
                assert!(!message.contains(&raw), "{message}");
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }
        match classify_sqlite_error("", sqlite_failure(6)) {
            BackendError::Unavailable { message, .. } => {
                assert_eq!(message, "the database is busy; retry the request");
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }

    /// The SDK text, the endpoint address and the bucket name stay in the log.
    #[cfg(feature = "s3")]
    #[test]
    fn test_s3_unavailable_leaves_the_detail_to_the_log() {
        let detail = "connection failed: DispatchFailure(ConnectorError { kind: Io, source: \
                      hyper::Error(Connect, ConnectError(\"tcp connect error\", Os { code: 111, \
                      kind: ConnectionRefused }))) bucket hfs-prod-phi endpoint 10.0.3.7:9000";
        match s3_unavailable("put_object", OBJECT_STORE_UNAVAILABLE_TEXT, &detail) {
            BackendError::Unavailable {
                backend_name,
                message,
            } => {
                assert_eq!(backend_name, "s3");
                assert_eq!(message, OBJECT_STORE_UNAVAILABLE_TEXT);
                assert!(!message.contains("10.0.3.7"));
                assert!(!message.contains("hfs-prod-phi"));
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }

    /// A pool-acquire failure carries the last connect error, which for a
    /// file-backed SQLite database is the file path; none of it reaches the
    /// client.
    #[cfg(any(feature = "sqlite", feature = "postgres"))]
    #[test]
    fn test_connection_failed_leaves_the_detail_to_the_log() {
        let detail =
            "timed out waiting for connection: unable to open database file: /srv/hfs/secret.db";
        match connection_failed("sqlite", &detail) {
            BackendError::ConnectionFailed {
                backend_name,
                message,
            } => {
                assert_eq!(backend_name, "sqlite");
                assert_eq!(
                    message,
                    "the database could not be reached; retry the request"
                );
                assert!(!message.contains("secret"));
            }
            other => panic!("expected ConnectionFailed, got {other:?}"),
        }
    }

    /// A failed health-check probe carries the driver's text, which can name
    /// the database file or the server address; the message is the operation
    /// and the fixed client text, and the detail is logged once.
    #[cfg(any(feature = "sqlite", feature = "postgres"))]
    #[test]
    #[tracing_test::traced_test]
    fn test_health_check_unavailable_leaves_the_detail_to_the_log() {
        let detail = "unable to open database file: /srv/hfs/secret.db";
        match health_check_unavailable("sqlite", &detail) {
            BackendError::Unavailable {
                backend_name,
                message,
            } => {
                assert_eq!(backend_name, "sqlite");
                assert_eq!(
                    message,
                    "Health check failed: the database could not be reached; retry the request"
                );
                assert!(!message.contains("secret"));
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }
        assert!(logs_contain("backend health check failed"));
        assert!(logs_contain("/srv/hfs/secret.db"));
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn test_postgres_unavailable_is_the_fixed_client_text() {
        match postgres_unavailable("Failed to count resources", &"db error") {
            BackendError::Unavailable { message, .. } => assert_eq!(
                message,
                "Failed to count resources: the database is not accepting connections; retry the request"
            ),
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }

    /// Everything else keeps today's behaviour exactly: `Internal`, with the
    /// same `"{context}: {err}"` message the call sites built before. This is
    /// the property that makes the call-site conversion safe — an unclassified
    /// error is byte-identical to the pre-#353 result.
    #[cfg(feature = "sqlite")]
    #[test]
    fn test_classify_sqlite_other_errors_are_unchanged_internal() {
        // SQLITE_CONSTRAINT == 19 — a genuine defect, must stay a 500.
        let raw = sqlite_failure(19);
        let expected = format!("Failed to insert resource: {raw}");
        let err = classify_sqlite_error("Failed to insert resource", sqlite_failure(19));
        match err {
            BackendError::Internal {
                backend_name,
                message,
                ..
            } => {
                assert_eq!(backend_name, "sqlite");
                assert_eq!(
                    message, expected,
                    "unclassified errors must keep the pre-#353 message verbatim"
                );
            }
            other => panic!("SQLITE_CONSTRAINT must stay Internal, got {other:?}"),
        }

        // A non-`SqliteFailure` variant has no code at all and must also pass
        // through untouched.
        let err = classify_sqlite_error("ctx", rusqlite::Error::QueryReturnedNoRows);
        assert!(matches!(err, BackendError::Internal { .. }));
    }

    /// SQLite's text for a statement it cannot prepare carries the statement.
    /// The classified message keeps a bounded prefix of it.
    #[cfg(feature = "sqlite")]
    #[test]
    fn test_classify_sqlite_bounds_the_driver_text() {
        let statement = format!("SELECT {} FROM t", "ñ, ".repeat(100_000));
        let raw = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(1),
            Some(format!(
                "variable number must be between ?1 and ?32766 in {statement}"
            )),
        );
        let message = match classify_sqlite_error("Failed to prepare search query", raw) {
            BackendError::Internal { message, .. } => message,
            other => panic!("expected Internal, got {other:?}"),
        };
        assert!(
            message.starts_with(
                "Failed to prepare search query: variable number must be between ?1 and ?32766"
            ),
            "{message}"
        );
        assert!(message.ends_with("more bytes omitted)"), "{message}");
        assert!(
            message.len() < MAX_DRIVER_TEXT_LEN + 64,
            "{}",
            message.len()
        );

        let conn = rusqlite::Connection::open_in_memory().unwrap();
        let sql = format!("SELECT {} FROM no_such_table", "x, ".repeat(100_000));
        let Err(raw) = conn.prepare(&sql) else {
            panic!("the statement must not prepare");
        };
        let message = match classify_sqlite_error("Failed to prepare search query", raw) {
            BackendError::Internal { message, .. } => message,
            other => panic!("expected Internal, got {other:?}"),
        };
        assert!(
            message.len() < MAX_DRIVER_TEXT_LEN + 64,
            "{}",
            message.len()
        );

        let short = "x".repeat(MAX_DRIVER_TEXT_LEN);
        assert_eq!(bounded_driver_text(short.clone()), short);
    }

    /// The `From` impl (used by bare `?` call sites) classifies too, with no
    /// context prefix — so the message is the driver text alone, as before.
    #[cfg(feature = "sqlite")]
    #[test]
    fn test_sqlite_from_impl_classifies_without_context_prefix() {
        let raw = sqlite_failure(9);
        let expected = raw.to_string();
        let err: StorageError = sqlite_failure(9).into();
        match err {
            StorageError::Backend(BackendError::Timeout { message, .. }) => {
                assert_eq!(message, expected, "empty context must add no prefix");
            }
            other => panic!("expected a classified Timeout, got {other:?}"),
        }
    }

    /// Builds a `mongodb::error::Error` carrying a server command error with
    /// the given code.
    ///
    /// `CommandError` is `#[non_exhaustive]` and has a private field, so it
    /// cannot be built with a struct literal from outside the driver — but it
    /// derives `Deserialize`, which is exactly how the driver itself builds one
    /// from a server reply. Going through serde therefore constructs the same
    /// value the driver would, rather than a test-only approximation.
    #[cfg(feature = "mongodb")]
    fn mongo_command_error(code: i32, code_name: &str) -> mongodb::error::Error {
        let command_error: mongodb::error::CommandError =
            serde_json::from_value(serde_json::json!({
                "code": code,
                "codeName": code_name,
                "errmsg": "operation exceeded time limit",
                "topologyVersion": null,
            }))
            .expect("CommandError deserializes from a server-shaped reply");
        mongodb::error::ErrorKind::Command(command_error).into()
    }

    /// Both server-side deadline codes must classify as `Timeout` so the REST
    /// layer answers 504 rather than 500.
    #[cfg(feature = "mongodb")]
    #[test]
    fn test_classify_mongodb_deadline_codes_are_timeout() {
        for (code, name) in [
            (MONGO_MAX_TIME_MS_EXPIRED, "MaxTimeMSExpired"),
            (MONGO_EXCEEDED_TIME_LIMIT, "ExceededTimeLimit"),
        ] {
            let err =
                classify_mongodb_error("Failed to execute search", mongo_command_error(code, name));
            assert!(
                matches!(err, BackendError::Timeout { ref backend_name, .. } if backend_name == "mongodb"),
                "MongoDB {name} ({code}) must classify as Timeout, got {err:?}"
            );
            // The caller's context survives classification.
            assert!(err.to_string().contains("Failed to execute search"));
        }
    }

    /// A transport failure is the server being unreachable, not a statement
    /// running long: `Unavailable` (503 + `Retry-After`), not `Timeout` (504).
    #[cfg(feature = "mongodb")]
    #[test]
    fn test_classify_mongodb_io_is_unavailable() {
        let io = std::io::Error::new(std::io::ErrorKind::ConnectionReset, "connection reset");
        let err: mongodb::error::Error =
            mongodb::error::ErrorKind::Io(std::sync::Arc::new(io)).into();
        let err = classify_mongodb_error("Failed to read resource", err);
        assert!(
            matches!(err, BackendError::Unavailable { ref backend_name, .. } if backend_name == "mongodb"),
            "a MongoDB I/O failure must classify as Unavailable, got {err:?}"
        );
    }

    /// #2303: REST sends an `Unavailable` message to the client verbatim as the
    /// 503 text, and a transport error's driver text names the server it failed
    /// to reach (a server-selection error lists the whole topology). The message
    /// names the operation and the advice only; the driver text goes to the log.
    #[cfg(feature = "mongodb")]
    #[test]
    #[tracing_test::traced_test]
    fn test_classify_mongodb_unavailable_leaves_the_driver_text_to_the_log() {
        const DRIVER_DETAIL: &str = "connection reset by 203.0.113.7:27017";
        let io_error = || -> mongodb::error::Error {
            mongodb::error::ErrorKind::Io(std::sync::Arc::new(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                DRIVER_DETAIL,
            )))
            .into()
        };

        match classify_mongodb_error("Failed to execute MongoDB search", io_error()) {
            BackendError::Unavailable {
                backend_name,
                message,
            } => {
                assert_eq!(backend_name, "mongodb");
                assert_eq!(
                    message,
                    "Failed to execute MongoDB search: the database is temporarily unavailable; retry the request"
                );
            }
            other => panic!("a MongoDB I/O failure must classify as Unavailable, got {other:?}"),
        }

        // The bare `?` spelling (`From`, empty context): no prefix, no driver text.
        match StorageError::from(io_error()) {
            StorageError::Backend(BackendError::Unavailable { message, .. }) => {
                assert_eq!(message, MONGODB_UNAVAILABLE_TEXT);
            }
            other => panic!("expected a classified Unavailable, got {other:?}"),
        }

        // The operator keeps the driver text, with the context, in the log: one
        // `warn` line per classification (the explicit call and the bare `From`).
        // The closure returns `Err` instead of asserting: it runs under the
        // global buffer lock, and a panic there would poison it for every other
        // traced test in the binary.
        logs_assert(|lines: &[&str]| {
            let found: Vec<&&str> = lines
                .iter()
                .filter(|line| line.contains("MongoDB is temporarily unavailable"))
                .collect();
            if found.len() != 2 {
                return Err(format!("expected exactly 2 log lines, got {found:?}"));
            }
            if let Some(line) = found.iter().find(|l| !l.contains("WARN")) {
                return Err(format!("the line is not at WARN: {line}"));
            }
            if let Some(line) = found.iter().find(|l| !l.contains(DRIVER_DETAIL)) {
                return Err(format!("the line lacks the driver text: {line}"));
            }
            if !found
                .iter()
                .any(|l| l.contains("Failed to execute MongoDB search"))
            {
                return Err(format!("no line carries the context: {found:?}"));
            }
            Ok(())
        });
    }

    /// #2325: `mongodb_unavailable` is the one place that builds a driver-free
    /// MongoDB `Unavailable` and the one place that logs the hidden driver error,
    /// so every path that uses it shares one client text and one log line.
    #[cfg(feature = "mongodb")]
    #[test]
    #[tracing_test::traced_test]
    fn test_mongodb_unavailable_is_the_one_driver_free_text_and_log_line() {
        match mongodb_unavailable(
            "Failed to read resource",
            &mongo_command_error(10107, "NotWritablePrimary"),
        ) {
            BackendError::Unavailable {
                backend_name,
                message,
            } => {
                assert_eq!(backend_name, "mongodb");
                assert_eq!(
                    message,
                    "Failed to read resource: the database is temporarily unavailable; retry the request"
                );
                assert!(!message.contains("NotWritablePrimary"));
                assert!(!message.contains("Command failed"));
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }

        let io: mongodb::error::Error = mongodb::error::ErrorKind::Io(std::sync::Arc::new(
            std::io::Error::new(std::io::ErrorKind::ConnectionReset, "connection reset"),
        ))
        .into();
        match mongodb_unavailable("", &io) {
            BackendError::Unavailable { message, .. } => {
                assert_eq!(message, MONGODB_UNAVAILABLE_TEXT);
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }

        // One log line per call, at `warn`; `error_code` is recorded only when
        // the driver error carries a server code. The closure returns `Err`
        // rather than asserting, see the test above.
        logs_assert(|lines: &[&str]| {
            let found: Vec<&&str> = lines
                .iter()
                .filter(|line| line.contains("MongoDB is temporarily unavailable"))
                .collect();
            if found.len() != 2 {
                return Err(format!("expected exactly 2 log lines, got {found:?}"));
            }
            if let Some(line) = found.iter().find(|l| !l.contains("WARN")) {
                return Err(format!("the line is not at WARN: {line}"));
            }
            let command_line = found
                .iter()
                .find(|l| l.contains("NotWritablePrimary"))
                .ok_or_else(|| format!("no line carries the command error: {found:?}"))?;
            if !command_line.contains("error_code=10107") {
                return Err(format!(
                    "the command-error line lacks its code: {command_line}"
                ));
            }
            let io_line = found
                .iter()
                .find(|l| l.contains("connection reset"))
                .ok_or_else(|| format!("no line carries the Io error: {found:?}"))?;
            if io_line.contains("error_code") {
                return Err(format!("the Io line carries a code: {io_line}"));
            }
            Ok(())
        });
    }

    /// #2334: a failed command whose code is a server state change or a retryable-read
    /// code (an election, a step-down, a restart) is `Unavailable` (503 + `Retry-After`)
    /// through every spelling `classify_mongodb_error` has, with the driver text in the
    /// log only (#2303, #2325), not `Internal` (500).
    #[cfg(feature = "mongodb")]
    #[test]
    #[tracing_test::traced_test]
    fn test_classify_mongodb_state_change_codes_are_unavailable() {
        let table: [(i32, &str); 13] = [
            (10107, "NotWritablePrimary"),
            (13435, "NotPrimaryNoSecondaryOk"),
            (10058, "LegacyNotPrimary"),
            (11602, "InterruptedDueToReplStateChange"),
            (13436, "NotPrimaryOrSecondary"),
            (189, "PrimarySteppedDown"),
            (11600, "InterruptedAtShutdown"),
            (91, "ShutdownInProgress"),
            (6, "HostUnreachable"),
            (7, "HostNotFound"),
            (89, "NetworkTimeout"),
            (9001, "SocketException"),
            (134, "ReadConcernMajorityNotAvailableYet"),
        ];
        let mut table_codes: Vec<i32> = table.iter().map(|(code, _)| *code).collect();
        let mut listed_codes = TRANSIENT_READ_SERVER_CODES.to_vec();
        table_codes.sort_unstable();
        listed_codes.sort_unstable();
        assert_eq!(
            table_codes, listed_codes,
            "the table and the code list must name the same codes"
        );

        for (code, name) in table {
            match classify_mongodb_error(
                "Failed to check resource history",
                mongo_command_error(code, name),
            ) {
                BackendError::Unavailable {
                    backend_name,
                    message,
                } => {
                    assert_eq!(backend_name, "mongodb", "code {code} ({name})");
                    // Exactly the shared text: the code name, the server's message and
                    // the driver's `Kind:` never reach the client.
                    assert_eq!(
                        message,
                        "Failed to check resource history: the database is temporarily unavailable; retry the request",
                        "code {code} ({name})"
                    );
                }
                other => panic!("code {code} ({name}) must classify as Unavailable, got {other:?}"),
            }
        }

        // The bare `?` spelling (`From`, empty context): no prefix.
        match StorageError::from(mongo_command_error(
            11602,
            "InterruptedDueToReplStateChange",
        )) {
            StorageError::Backend(BackendError::Unavailable { message, .. }) => {
                assert_eq!(message, MONGODB_UNAVAILABLE_TEXT);
            }
            other => panic!("expected a classified Unavailable, got {other:?}"),
        }

        // The spelling every backend call site uses.
        match Err::<(), _>(mongo_command_error(189, "PrimarySteppedDown"))
            .or_query_error("Failed to execute MongoDB search")
        {
            Err(StorageError::Backend(BackendError::Unavailable { message, .. })) => {
                assert_eq!(
                    message,
                    "Failed to execute MongoDB search: the database is temporarily unavailable; retry the request"
                );
            }
            other => panic!("expected a context-tagged Unavailable, got {other:?}"),
        }

        // One shared `warn` line per classification: 13 table rows, the `From` and the
        // `or_query_error` call. The closure returns `Err` instead of asserting, as in
        // the tests above. The trailing ` error=` keeps 134 from matching 13435 and
        // 13436; the fields print in declaration order: context, error_code, error.
        logs_assert(|lines: &[&str]| {
            let found: Vec<&&str> = lines
                .iter()
                .filter(|line| line.contains("MongoDB is temporarily unavailable"))
                .collect();
            if found.len() != 15 {
                return Err(format!("expected exactly 15 log lines, got {found:?}"));
            }
            if let Some(line) = found.iter().find(|l| !l.contains("WARN")) {
                return Err(format!("the line is not at WARN: {line}"));
            }
            for (code, name) in table {
                let field = format!("error_code={code} error=");
                if !found.iter().any(|l| l.contains(&field)) {
                    return Err(format!("no line carries `{field}` for {name}: {found:?}"));
                }
            }
            Ok(())
        });
        assert!(logs_contain("InterruptedDueToReplStateChange"));
    }

    /// #2334: the codes outside the state-change list keep their classification.
    /// 50 and 262 are server deadlines (`Timeout`); a write conflict, a bad value or a
    /// duplicate key is a defect or a conflict the caller reads from the kept driver
    /// error (112 matters most: the Bundle replay needs it), so they stay `Internal`; and
    /// only a failed command's own code counts, so a write-concern error with a
    /// state-change code means the write was applied and stays `Internal` too.
    #[cfg(feature = "mongodb")]
    #[test]
    fn test_classify_mongodb_codes_outside_the_state_change_list_keep_their_classification() {
        for (code, name) in [(50, "MaxTimeMSExpired"), (262, "ExceededTimeLimit")] {
            assert!(
                !TRANSIENT_READ_SERVER_CODES.contains(&code),
                "{code} is a deadline, not a state change"
            );
            let err = classify_mongodb_error("ctx", mongo_command_error(code, name));
            assert!(
                matches!(err, BackendError::Timeout { .. }),
                "code {code} ({name}) must stay Timeout, got {err:?}"
            );
        }

        for (code, name) in [
            (2, "BadValue"),
            (8, "UnknownError"),
            (112, "WriteConflict"),
            (251, "NoSuchTransaction"),
            (11000, "DuplicateKey"),
        ] {
            assert!(!TRANSIENT_READ_SERVER_CODES.contains(&code));
            match classify_mongodb_error("ctx", mongo_command_error(code, name)) {
                BackendError::Internal {
                    backend_name,
                    message,
                    source: Some(source),
                } => {
                    assert_eq!(backend_name, "mongodb", "code {code} ({name})");
                    assert_eq!(
                        message,
                        format!("ctx: {}", mongo_command_error(code, name)),
                        "code {code} ({name})"
                    );
                    assert!(
                        source.downcast_ref::<mongodb::error::Error>().is_some(),
                        "code {code} ({name}): the driver error must stay the source"
                    );
                }
                other => panic!("code {code} ({name}) must stay Internal, got {other:?}"),
            }
        }

        // A write-concern error with a state-change code: the write was applied.
        let concern: mongodb::error::WriteConcernError =
            mongodb::bson::from_document(mongodb::bson::doc! {
                "code": 91,
                "codeName": "ShutdownInProgress",
                "errmsg": "acknowledgement uncertain",
            })
            .expect("a WriteConcernError deserializes from a server reply");
        let err: mongodb::error::Error = mongodb::error::ErrorKind::Write(
            mongodb::error::WriteFailure::WriteConcernError(concern),
        )
        .into();
        assert!(!is_transient_read_server_error(&err));
        match classify_mongodb_error("ctx", err) {
            BackendError::Internal {
                source: Some(source),
                ..
            } => {
                assert!(source.downcast_ref::<mongodb::error::Error>().is_some());
            }
            other => panic!("a write-concern error must stay Internal, got {other:?}"),
        }
    }

    /// #2324: `mongodb_unavailable_detail` is what `mongodb_unavailable` calls, for
    /// the paths with no driver error in hand (a server reply document). It gives
    /// the same client text and the same `warn` line, with the code the caller read.
    #[cfg(feature = "mongodb")]
    #[test]
    #[tracing_test::traced_test]
    fn test_mongodb_unavailable_detail_shares_the_text_and_log_line() {
        let reply = mongodb::bson::doc! {
            "ok": 0,
            "errmsg": "not primary, last seen 10.0.0.9:27017",
        };
        match mongodb_unavailable_detail(
            "Unacknowledged reindex missing metadata update",
            Some(91),
            &reply,
        ) {
            BackendError::Unavailable {
                backend_name,
                message,
            } => {
                assert_eq!(backend_name, "mongodb");
                assert_eq!(
                    message,
                    "Unacknowledged reindex missing metadata update: the database is temporarily unavailable; retry the request"
                );
                assert!(!message.contains("10.0.0.9"), "{message}");
                assert!(!message.contains("errmsg"), "{message}");
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }

        match mongodb_unavailable_detail("", None, &"x") {
            BackendError::Unavailable { message, .. } => {
                assert_eq!(message, MONGODB_UNAVAILABLE_TEXT);
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }

        // Two `warn` lines with the shared message. Only the first has a code and
        // the reply text. The closure returns `Err` rather than asserting, see
        // `test_classify_mongodb_unavailable_leaves_the_driver_text_to_the_log`.
        logs_assert(|lines: &[&str]| {
            let found: Vec<&&str> = lines
                .iter()
                .filter(|line| line.contains("MongoDB is temporarily unavailable"))
                .collect();
            if found.len() != 2 {
                return Err(format!("expected exactly 2 log lines, got {found:?}"));
            }
            if let Some(line) = found.iter().find(|l| !l.contains("WARN")) {
                return Err(format!("the line is not at WARN: {line}"));
            }
            let coded: Vec<&&&str> = found
                .iter()
                .filter(|l| l.contains("error_code=91") && l.contains("10.0.0.9"))
                .collect();
            if coded.len() != 1 {
                return Err(format!(
                    "expected exactly 1 line with the code and the reply, got {found:?}"
                ));
            }
            let bare: Vec<&&&str> = found.iter().filter(|l| !l.contains("error_code")).collect();
            if bare.len() != 1 {
                return Err(format!(
                    "expected exactly 1 line without a code, got {found:?}"
                ));
            }
            Ok(())
        });
    }

    /// A transport error as reqwest spells it: its text names the Elasticsearch
    /// host and port, the index and the query string. `elasticsearch::Error` has a
    /// public `From<io::Error>`, so no network is needed to build one.
    #[cfg(feature = "elasticsearch")]
    fn elasticsearch_transport_error() -> elasticsearch::Error {
        elasticsearch::Error::from(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            "error sending request for url (http://es.internal:9200/hfs_acme_patient/_search?typed_keys=true&q=family:Smith)",
        ))
    }

    /// #2385: REST sends an `Unavailable` message to the client verbatim as the 503
    /// text, and the transport error's text names the request URL: the host and
    /// port, the index and the query string. The message names the operation and
    /// the advice only; the transport error goes to the log.
    #[cfg(feature = "elasticsearch")]
    #[test]
    #[tracing_test::traced_test]
    fn test_elasticsearch_unavailable_leaves_the_transport_error_to_the_log() {
        let transport = elasticsearch_transport_error();
        match elasticsearch_unavailable("Search failed after 3 attempts", &transport) {
            BackendError::Unavailable {
                backend_name,
                message,
            } => {
                assert_eq!(backend_name, "elasticsearch");
                assert_eq!(
                    message,
                    "Search failed after 3 attempts: the search index is temporarily unavailable; retry the request"
                );
                for leaked in [
                    "es.internal",
                    "9200",
                    "hfs_acme_patient",
                    "_search",
                    "typed_keys",
                    "Smith",
                    "error sending request",
                ] {
                    assert!(!message.contains(leaked), "{leaked} leaked: {message}");
                }
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }

        // No context: the bare advice, no prefix.
        match elasticsearch_unavailable("", &"x") {
            BackendError::Unavailable { message, .. } => {
                assert_eq!(message, ELASTICSEARCH_UNAVAILABLE_TEXT);
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }

        // The operator keeps the transport error, with the context, in the log:
        // one `warn` line per call. The closure returns `Err` instead of
        // asserting: it runs under the global buffer lock, and a panic there would
        // poison it for every other traced test in the binary.
        logs_assert(|lines: &[&str]| {
            let found: Vec<&&str> = lines
                .iter()
                .filter(|line| line.contains("Elasticsearch is temporarily unavailable"))
                .collect();
            if found.len() != 2 {
                return Err(format!("expected exactly 2 log lines, got {found:?}"));
            }
            if let Some(line) = found.iter().find(|l| !l.contains("WARN")) {
                return Err(format!("the line is not at WARN: {line}"));
            }
            let detailed: Vec<&&&str> = found
                .iter()
                .filter(|l| {
                    l.contains("es.internal:9200/hfs_acme_patient")
                        && l.contains("Search failed after 3 attempts")
                })
                .collect();
            if detailed.len() != 1 {
                return Err(format!(
                    "expected exactly 1 line with the context and the request URL, got {found:?}"
                ));
            }
            Ok(())
        });
    }

    /// #2385: `elasticsearch_unavailable_message` is the text-only form, for
    /// `send_bulk_index`, which fans one failure out to every resource of a batch.
    /// It gives the same client text and logs once per call.
    #[cfg(feature = "elasticsearch")]
    #[test]
    #[tracing_test::traced_test]
    fn test_elasticsearch_unavailable_message_is_the_client_text_and_logs_once() {
        let transport = elasticsearch_transport_error();
        let message =
            elasticsearch_unavailable_message("Failed to send bulk index request", &transport);
        assert_eq!(
            message,
            "Failed to send bulk index request: the search index is temporarily unavailable; retry the request"
        );
        for leaked in ["es.internal", "9200", "hfs_acme_patient", "_search"] {
            assert!(!message.contains(leaked), "{leaked} leaked: {message}");
        }

        logs_assert(|lines: &[&str]| {
            let found: Vec<&&str> = lines
                .iter()
                .filter(|line| line.contains("Elasticsearch is temporarily unavailable"))
                .collect();
            if found.len() != 1 {
                return Err(format!("expected exactly 1 log line, got {found:?}"));
            }
            if !found[0].contains("WARN") {
                return Err(format!("the line is not at WARN: {}", found[0]));
            }
            if !found[0].contains("es.internal:9200/hfs_acme_patient") {
                return Err(format!("the line lacks the request URL: {}", found[0]));
            }
            Ok(())
        });
    }

    /// Any other command failure keeps today's behaviour exactly: `Internal`,
    /// with the same `"{context}: {err}"` text the call sites built before —
    /// the property that makes converting ~150 call sites safe.
    #[cfg(feature = "mongodb")]
    #[test]
    fn test_classify_mongodb_other_errors_are_unchanged_internal() {
        // 11000 DuplicateKey — a genuine defect at these call sites, stays 500.
        let expected = format!(
            "Failed to insert resource: {}",
            mongo_command_error(11000, "DuplicateKey")
        );
        let err = classify_mongodb_error(
            "Failed to insert resource",
            mongo_command_error(11000, "DuplicateKey"),
        );
        match err {
            BackendError::Internal {
                backend_name,
                message,
                ..
            } => {
                assert_eq!(backend_name, "mongodb");
                assert_eq!(
                    message, expected,
                    "unclassified errors must keep the pre-#353 message verbatim"
                );
            }
            other => panic!("DuplicateKey must stay Internal, got {other:?}"),
        }
    }

    /// The `From` impl (used by bare `?` call sites) classifies too, with no
    /// context prefix — so the message is the driver text alone, as before.
    #[cfg(feature = "mongodb")]
    #[test]
    fn test_mongodb_from_impl_classifies_without_context_prefix() {
        let expected =
            mongo_command_error(MONGO_MAX_TIME_MS_EXPIRED, "MaxTimeMSExpired").to_string();
        let err: StorageError =
            mongo_command_error(MONGO_MAX_TIME_MS_EXPIRED, "MaxTimeMSExpired").into();
        match err {
            StorageError::Backend(BackendError::Timeout { message, .. }) => {
                assert_eq!(message, expected, "empty context must add no prefix");
            }
            other => panic!("expected a classified Timeout, got {other:?}"),
        }
    }

    /// `QueryErrorExt` is the spelling every backend call site uses, so the
    /// classification it performs is worth pinning independently of the free
    /// functions: an `Ok` passes through untouched, and an `Err` arrives
    /// classified and context-tagged.
    #[cfg(feature = "sqlite")]
    #[test]
    fn test_query_error_ext_classifies_in_place() {
        let ok: Result<u8, rusqlite::Error> = Ok(7);
        assert_eq!(ok.or_query_error("Failed to count resources").unwrap(), 7);

        // SQLITE_INTERRUPT == 9
        let err: Result<u8, rusqlite::Error> = Err(sqlite_failure(9));
        match err.or_query_error("Failed to count resources") {
            Err(StorageError::Backend(BackendError::Timeout { message, .. })) => {
                assert!(message.starts_with("Failed to count resources: "));
            }
            other => panic!("expected a context-tagged Timeout, got {other:?}"),
        }
    }

    #[test]
    fn test_storage_error_from_bulk_errors() {
        let export_err = BulkExportError::JobNotFound {
            job_id: "test".to_string(),
        };
        let storage_err: StorageError = export_err.into();
        assert!(matches!(storage_err, StorageError::BulkExport(_)));

        let submit_err = BulkSubmitError::SubmissionNotFound {
            submitter: "test".to_string(),
            submission_id: "123".to_string(),
        };
        let storage_err: StorageError = submit_err.into();
        assert!(matches!(storage_err, StorageError::BulkSubmit(_)));
    }

    /// #2048: the one predicate the 503-vs-500 decisions share.
    #[test]
    fn is_unavailable_is_true_only_for_transient_backend_failures() {
        let transient = [
            BackendError::Unavailable {
                backend_name: "s3".to_string(),
                message: "slow down".to_string(),
            },
            BackendError::ConnectionFailed {
                backend_name: "postgres".to_string(),
                message: "refused".to_string(),
            },
            BackendError::PoolExhausted {
                backend_name: "postgres".to_string(),
            },
        ];
        for err in transient {
            assert!(err.is_unavailable(), "{err:?}");
            assert!(StorageError::Backend(err).is_unavailable());
        }

        let not_transient = [
            BackendError::Timeout {
                backend_name: "postgres".to_string(),
                message: "statement_timeout".to_string(),
            },
            BackendError::Internal {
                backend_name: "s3".to_string(),
                message: "boom".to_string(),
                source: None,
            },
            BackendError::QueryError {
                message: "syntax".to_string(),
            },
        ];
        for err in not_transient {
            assert!(!err.is_unavailable(), "{err:?}");
            assert!(!StorageError::Backend(err).is_unavailable());
        }

        let not_backend: StorageError = ResourceError::NotFound {
            resource_type: "Patient".to_string(),
            id: "1".to_string(),
        }
        .into();
        assert!(!not_backend.is_unavailable());
    }

    #[test]
    fn test_unavailable_display_includes_the_failure_reason() {
        let error = BackendError::Unavailable {
            backend_name: "mongodb".to_string(),
            message: "reason-7c1d: no primary in replica set".to_string(),
        };
        let expected = "backend unavailable: mongodb: reason-7c1d: no primary in replica set";

        assert_eq!(error.to_string(), expected);
        assert_eq!(StorageError::Backend(error).to_string(), expected);
    }

    /// #1993: the log line names the cause, keeping the prefix and the count.
    #[test]
    fn test_too_large_for_cache_display_names_the_cause() {
        let err = TransactionError::TooLargeForCache {
            cause: TooLargeForCacheCause::WriteSetTooLarge,
            entries: 7412,
            reason: "raw".to_string(),
        };
        assert_eq!(
            err.to_string(),
            "transaction too large for the storage engine cache (7412 entries, write set too large): raw"
        );
        let err = TransactionError::TooLargeForCache {
            cause: TooLargeForCacheCause::LoneEviction,
            entries: 1502,
            reason: "raw".to_string(),
        };
        assert_eq!(
            err.to_string(),
            "transaction too large for the storage engine cache (1502 entries, lone eviction rollback): raw"
        );
    }

    /// #2351: the pre-admission refusal has its own cause in the log line.
    #[test]
    fn test_too_large_for_cache_display_names_the_payload_cause() {
        let err = TransactionError::TooLargeForCache {
            cause: TooLargeForCacheCause::PayloadOverLimit {
                payload_bytes: 61_234_567,
                limit_bytes: 50_000_000,
            },
            entries: 22,
            reason: "raw".to_string(),
        };
        assert_eq!(
            err.to_string(),
            "transaction too large for the storage engine cache (22 entries, payload over the configured limit): raw"
        );
    }
}
