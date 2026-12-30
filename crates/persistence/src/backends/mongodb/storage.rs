//! ResourceStorage implementation for MongoDB.

use crate::core::transaction::BundleTransactionState;
use crate::core::{BundleEntryTarget, parse_bundle_entry_target};

use std::collections::{HashMap, HashSet};

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use helios_fhir::FhirVersion;
use mongodb::{
    ClientSession, Collection, Cursor, SessionCursor,
    bson::{self, Bson, DateTime as BsonDateTime, Document, doc},
    error::{
        Error as MongoError, ErrorKind as MongoErrorKind, TRANSIENT_TRANSACTION_ERROR,
        UNKNOWN_TRANSACTION_COMMIT_RESULT,
    },
    options::{FindOptions, Hint},
};
use serde_json::Value;

use crate::core::{
    BundleEntry, BundleEntryResult, BundleMethod, BundleProvider, BundleResult, BundleType,
    HistoryEntry, HistoryMethod, HistoryPage, HistoryParams, InstanceHistoryProvider,
    PatchCandidateValidator, PurgableStorage, ResourceStorage, SettingsStore,
    SystemHistoryProvider, TypeHistoryProvider, VersionedStorage, bundle_if_match_gate,
    bundle_if_none_exist_gate, if_match_field_satisfied, normalize_etag,
};
use crate::error::{
    BackendError, ConcurrencyError, QueryErrorExt, ResourceError, SearchError, StorageError,
    StorageResult, TooLargeForCacheCause, TransactionError, classify_mongodb_error,
    mongodb_error_code as driver_error_code, mongodb_unavailable,
};
use crate::search::converters::IndexValue;
use crate::search::extractor::ExtractedValue;
use crate::search::reindex::{
    ReindexIdRange, ReindexPageStats, ReindexSource, ReindexTarget, ResourcePage,
};
use crate::tenant::{Operation, TenantContext};
use crate::types::{
    CursorValue, Page, PageCursor, PageInfo, SearchParamType, SearchParameter, SearchPrefix,
    SearchQuery, StoredResource, absolute_reference_target, merge_update_meta,
    strip_reference_version,
};

use super::MongoBackend;
use super::bundle_creates::{PendingCreates, StagedCreate};
use super::commit_deadline::{self, ResendWindow};
use super::deferred_index::{
    BundleDeferral, DeferredCommit, DeferredIndexSet, SEARCH_INDEX_PENDING_COLLECTION,
    SEARCH_ROWS_PENDING_FIELD, inline_index_types, ledger_documents,
};
use super::retry::{
    BUNDLE_TRANSACTION_RETRY, is_transient_mongo_error, is_transient_read_server_error,
    jitter_fraction, next_write_replay_delay,
};
use super::schema::{RESOURCES_IDENTITY_INDEX, RESOURCES_TYPE_SCAN_INDEX};
use super::search_impl::MissingSupport;

pub(super) fn internal_error(message: String) -> StorageError {
    StorageError::Backend(BackendError::Internal {
        backend_name: "mongodb".to_string(),
        message,
        source: None,
    })
}

/// [`internal_error`] for a driver failure, keeping the driver's error as the
/// [`source`](std::error::Error::source) instead of flattening it to text.
///
/// The message is the same `"{context}: {err}"` the stringifying spelling
/// produced, so nothing that reads it changes. What is new is that the typed
/// error survives: a `WriteConflict` inside a bundle transaction carries a
/// `TransientTransactionError` label, and only a typed error lets
/// [`transient_transaction_abort`] see it and replay the bundle (#1586).
pub(super) fn internal_driver_error(context: &str, err: MongoError) -> StorageError {
    StorageError::Backend(BackendError::Internal {
        backend_name: "mongodb".to_string(),
        message: format!("{context}: {err}"),
        source: Some(Box::new(err)),
    })
}

/// A failed single-document read (#2271, #2301), classified with the backend's existing transient
/// rules and the driver error kept. A transient failure is `Unavailable`, which REST answers with
/// a retryable 503: a dropped connection, a cleared pool or a retryable label
/// ([`is_transient_mongo_error`]), no server to select, or a server that refused the read with a
/// state-change or retryable-read code, for example during an election
/// ([`is_transient_read_server_error`], #2302; the driver has already retried the read once on
/// every such code but 10058). Its message names the read and nothing else; the `Unavailable` and
/// its `warn` line come from [`crate::error::mongodb_unavailable`], the one text and log shape
/// shared with `classify_mongodb_error` (#2325). Anything else is what [`classify_mongodb_error`]
/// makes of it: `Timeout` (504) for a server deadline, otherwise `Internal` (500) with the driver
/// error as its source and the `"{context}: {err}"` message the stringifying spelling produced.
/// Used by `read`, `vread`, `exists` and the #2301 reads; not by the cursor reads or the reads that
/// go through `or_query_error`. Not retried here: the driver already retried the read once
/// (`retryReads`).
fn read_driver_error(context: &str, err: MongoError) -> StorageError {
    if is_transient_mongo_error(&err)
        || is_transient_read_server_error(&err)
        || matches!(err.kind.as_ref(), MongoErrorKind::ServerSelection { .. })
    {
        return StorageError::Backend(mongodb_unavailable(context, &err));
    }
    StorageError::Backend(classify_mongodb_error(context, err))
}

/// [`read_driver_error`] for the reads of a search index rebuild, which also takes a shard
/// without a primary (133) as `Unavailable`: the rebuild retries such a read, while a permanent
/// error right after a resume discards the stored cursor (#4342).
fn reindex_read_error(context: &str, err: MongoError) -> StorageError {
    if driver_error_code(&err).is_some_and(super::reindex_pipeline::is_transient_write_code) {
        return StorageError::Backend(mongodb_unavailable(context, &err));
    }
    read_driver_error(context, err)
}

/// A SearchParameter mutation staged during a bundle transaction. The variant
/// records *that* a change occurred; the post-commit step only needs to know a
/// tenant's SearchParameter overlay changed (to invalidate its cached registry),
/// so no payload is carried.
#[derive(Debug, Clone)]
enum PendingSearchParameterChange {
    Create,
    Update,
    Delete,
}

/// The version a Bundle writes over a stored document: an update over the live
/// document, or a restore over a tombstone (`deleted`, #2145).
/// See [`MongoBackend::write_next_version_in_bundle_transaction`].
struct NextVersion<'a> {
    resource_type: &'a str,
    id: &'a str,
    stored: &'a Document,
    expected_version: &'a str,
    deleted: bool,
    fhir_version: helios_fhir::FhirVersion,
    change: PendingSearchParameterChange,
}

/// What one attempt at a Bundle transaction has staged: the SearchParameter
/// changes for after its commit, for a Bundle that defers its search rows
/// (#1975) the resources it left without them, and the creates not yet sent to
/// the server (#1977). Every attempt starts with its own, so an aborted attempt
/// leaves nothing behind.
struct BundleWrites {
    search_parameter_changes: Vec<PendingSearchParameterChange>,
    deferred: Option<DeferredIndexSet>,
    /// The creates staged but not yet sent, #1977. The attempt's loop sends them
    /// ([`MongoBackend::send_staged_creates`]).
    creates: PendingCreates,
}

impl BundleWrites {
    fn new(deferral: Option<&BundleDeferral>) -> Self {
        Self {
            search_parameter_changes: Vec::new(),
            deferred: deferral.map(DeferredIndexSet::new),
            creates: PendingCreates::default(),
        }
    }

    /// The marker to stamp on a `resources` document written in this attempt,
    /// when its search rows are deferred: the id of the Bundle.
    fn pending_marker(&self, resource_type: &str) -> Option<String> {
        self.deferred
            .as_ref()
            .filter(|deferred| deferred.defers(resource_type))
            .map(|deferred| deferred.bundle_id().to_string())
    }
}

/// What a committed attempt at a Bundle transaction hands back: the entry
/// results, the staged SearchParameter changes, and, for a Bundle that deferred
/// its search rows, the ledger it committed with (#1975).
struct CommittedAttempt {
    results: Vec<BundleEntryResult>,
    search_parameter_changes: Vec<PendingSearchParameterChange>,
    deferred: Option<DeferredCommit>,
}

/// Request context for one entry of a MongoDB Bundle transaction; everything
/// but `index` is shared by every entry.
struct BundleEntryContext<'a> {
    /// The entry's position in the Bundle; a staged create is charged to it.
    index: usize,
    tenant: &'a TenantContext,
    fhir_version: helios_fhir::FhirVersion,
    patch_validator: Option<&'a dyn PatchCandidateValidator>,
}

/// Whether the entry's create is only staged (#1977), so that processing the
/// entry reads nothing: a POST without `ifNoneExist`. Every other entry may
/// read what an earlier entry wrote, so the staged creates are sent before it.
fn stages_its_create(entry: &BundleEntry) -> bool {
    entry.method == BundleMethod::Post && entry.if_none_exist.is_none()
}

fn is_missing_true_param(param: &SearchParameter) -> bool {
    !matches!(param.name.as_str(), "_id" | "_lastUpdated")
        && matches!(param.modifier, Some(crate::types::SearchModifier::Missing))
        && param
            .values
            .first()
            .is_some_and(|value| value.value == "true")
}

/// Concurrent writers a MongoDB bulk load runs. Each holds a pooled
/// connection, so the pool must stay well above this (see the startup warning
/// in `MongoBackend::new`).
pub(crate) const MONGO_BULK_WRITE_CONCURRENCY: usize = 8;

/// Commit retries after a commit whose outcome is unknown
/// (`UnknownTransactionCommitResult`), on top of the first commit. Only the
/// commit is re-sent: the transaction's writes may already be applied, so the
/// entries are never re-run.
const BUNDLE_COMMIT_RETRIES: u32 = 2;

/// Where in one bundle attempt a failure arrived (#2037): at an entry's write,
/// at the write of the deferred-search-index ledger (#1975), which goes in after
/// the last entry and before the commit, or at the commit.
///
/// One typed fact, so a log field or a reason text can say the ledger for a
/// ledger failure instead of reading `None` as "the commit".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailedAt {
    /// The write of the entry at this position.
    Entry(usize),
    /// The write of the deferred-search-index ledger.
    Ledger,
    /// The commit.
    Commit,
}

impl FailedAt {
    /// The position of the entry, when it was an entry that failed.
    fn entry(self) -> Option<usize> {
        match self {
            FailedAt::Entry(index) => Some(index),
            FailedAt::Ledger | FailedAt::Commit => None,
        }
    }

    /// The place as one word, for the `failed_at` log field.
    fn place(self) -> &'static str {
        match self {
            FailedAt::Entry(_) => "entry",
            FailedAt::Ledger => "ledger",
            FailedAt::Commit => "commit",
        }
    }

    /// What a log-only reason says failed, naming the entry where it was one:
    /// `Entry N processing failed`, `Deferred search index ledger write failed`
    /// or `Commit failed`. A reason is this, a colon and the driver detail.
    fn failed(self) -> String {
        match self {
            FailedAt::Entry(index) => format!("Entry {index} processing failed"),
            FailedAt::Ledger => LEDGER_WRITE_FAILED.to_string(),
            FailedAt::Commit => "Commit failed".to_string(),
        }
    }

    /// [`Self::failed`] without the entry's number, as the reason of a transient
    /// abort at an entry and the message of a [`TransactionError::BundleError`]
    /// (which carries the index in a field of its own) have always said it.
    fn failed_unnumbered(self) -> String {
        match self {
            FailedAt::Entry(_) => "Entry processing failed".to_string(),
            FailedAt::Ledger | FailedAt::Commit => self.failed(),
        }
    }
}

/// What a reason says failed when the deferred-search-index ledger could not be
/// written ([`FailedAt::Ledger`], #2037).
const LEDGER_WRITE_FAILED: &str = "Deferred search index ledger write failed";

/// Why one attempt at a bundle transaction did not commit (#1586).
#[derive(Debug)]
enum BundleAttemptError {
    /// The server aborted the attempt with a `TransientTransactionError`
    /// (`WriteConflict`, an eviction under cache pressure, a dropped
    /// connection): the transaction did not and will not commit, so running the
    /// bundle again from its original entries is safe. Whether to run it again
    /// is the bundle loop's call: it does not replay an eviction rollback of a
    /// Bundle that held the whole admission room (#1895).
    TransientAbort {
        /// Where the abort arrived: the entry that was running, the ledger
        /// write or the commit.
        at: FailedAt,
        /// The server's error code, when the driver error carries one.
        code: Option<i32>,
        /// True when WiredTiger rolled the transaction back for cache pressure
        /// ([`is_eviction_rollback`]); the bundle loop does not replay that for
        /// a Bundle that held the whole admission room (#1895).
        eviction: bool,
        /// Raw driver detail. Log-only.
        reason: String,
    },
    /// The server refused the transaction as an illegal operation (code 20,
    /// [`ILLEGAL_OPERATION_CODE`]), as a server without transactions does
    /// (#2308). Nothing was applied. The bundle loop forgets the kept
    /// transactional answer and ends the Bundle as
    /// [`TransactionError::Transient`] (a retryable `503`) without replaying it:
    /// the next write asks `hello` again.
    TransactionsRefused {
        /// Where the refusal arrived: the entry that was running, the ledger
        /// write or the commit.
        at: FailedAt,
        /// Raw driver detail. Log-only.
        reason: String,
    },
    /// No usable server inside the transaction ([`no_usable_server`], #2308):
    /// the attempt waited out the server-selection timeout. Nothing was applied.
    /// The bundle loop forgets the kept transactional answer and ends the Bundle
    /// as [`TransactionError::Transient`] (a retryable `503`) without replaying
    /// it, since each replay would wait the same selection timeout. The attempt
    /// is not aborted in the foreground ([`abort_failed_attempt`]): the dropped
    /// session aborts in the background, so the Bundle answers after one
    /// selection timeout, not two.
    NoUsableServer {
        /// Where the failure arrived: the entry that was running or the ledger
        /// write (a commit's selection failure is not this variant, see
        /// `CommitAttempts::after_failure`).
        at: FailedAt,
        /// Raw driver detail. Log-only.
        reason: String,
    },
    /// Anything else, already in its final form. Not retried.
    Failed(TransactionError),
}

fn serialization_error(message: String) -> StorageError {
    StorageError::Backend(BackendError::SerializationError { message })
}

pub(super) fn is_duplicate_key_error(err: &MongoError) -> bool {
    err.to_string().contains("E11000")
}

/// The server's `WriteConflict` code.
const WRITE_CONFLICT_CODE: i32 = 112;

/// The server's `IllegalOperation` code. A standalone server (or any member that
/// is neither a replica-set member nor a mongos) answers it to every command
/// that carries a `txnNumber`, so to every command in a transaction:
/// "Transaction numbers are only allowed on a replica set member or mongos"
/// (`uassert(ErrorCodes::IllegalOperation, ...)` in
/// `src/mongo/db/initialize_operation_session_info.cpp`). The driver (mongodb
/// 3.7, `client/executor.rs`) rewrites that message to its own "does not support
/// retryable writes" text, so only the code is matched (#2308).
const ILLEGAL_OPERATION_CODE: i32 = 20;

/// The server's `TemporarilyUnavailable` code. WiredTiger rolled the
/// transaction back under cache pressure ("oldest pinned transaction ID rolled
/// back for eviction"). It comes with no `TransientTransactionError` label, so
/// the code is what identifies it (#1700). On MongoDB 7.0 it has been seen only
/// at commit (#1700). Inside a multi-document transaction the server sends the
/// same rollback as a labelled `WriteConflict` (112) whose message names the
/// reason (#1895). An entry write that does return 365 is still classified by
/// its code.
const TEMPORARILY_UNAVAILABLE_CODE: i32 = 365;

/// The tail of WiredTiger's "oldest pinned transaction ID rolled back for
/// eviction" as mongod puts it in the `WriteConflict` message. Matching only
/// the tail fails safe: if a server rewords it, nothing matches and the Bundle
/// is replayed, as before (#1895).
const EVICTION_ROLLBACK_REASON: &str = "rolled back for eviction";

/// The same rollback as MongoDB 7.0 also words it for a transaction's write
/// that overflows the cache: "Rollback ocurred while performing initial write
/// to '<ns>'. Reason: 'transaction rolled back because of cache overflow'"
/// (WT_ROLLBACK, a labelled 112). Seen on a lone deferred Bundle's ledger
/// write (#1975); unmatched, the Bundle was replayed three times and ended
/// `Transient` instead of `TooLargeForCache`.
const CACHE_OVERFLOW_ROLLBACK_REASON: &str = "rolled back because of cache overflow";

/// MongoDB 9.0 words the same rollback differently: "Rollback ocurred while
/// performing initial write to '<ns>'. Reason: 'Cache capacity has overflown'"
/// (a labelled 112, seen on a lone deferred Bundle's ledger write on 9.0.8,
/// #2605). Unmatched, the Bundle was replayed three times and ended `Transient`
/// instead of `TooLargeForCache`, as on 7.0 before #1975.
const CACHE_CAPACITY_OVERFLOW_REASON: &str = "Cache capacity has overflown";

/// Newer WiredTiger (WT-13947, observed on MongoDB 9.0.8) reports the
/// oldest-pinned eviction rollback on index writes as
/// `"Transaction has the oldest pinned transaction ID"`, without 7.0's
/// `"rolled back for eviction"` tail.
const OLDEST_PINNED_TX_REASON: &str = "Transaction has the oldest pinned transaction ID";

/// The part of mongod's `WriteConflict` message for a transaction whose
/// snapshot predates a catalog change on the collection it writes, such as an
/// index build starting or committing ("Unable to write to collection ... due
/// to catalog changes; please retry the operation"). MongoDB 7.0 fails such a
/// write at once. Nobody won a race on the document, so it is retried like any
/// other replayable abort ([`replayable_abort`]), not reported as a lost race.
const CATALOG_CHANGE_REASON: &str = "due to catalog changes";

/// The server's `SnapshotUnavailable` code: the transaction's snapshot predates
/// a catalog change on a collection it reads ("Unable to read from a snapshot
/// due to pending collection catalog changes"). MongoDB 5.0 fails a write that
/// overlaps an index build this way; 7.0 mostly answers a catalog-change
/// `WriteConflict` ([`CATALOG_CHANGE_REASON`]) instead. Sent labelled
/// `TransientTransactionError`, and decided by the code, never by the message
/// text.
const SNAPSHOT_UNAVAILABLE_CODE: i32 = 246;

/// The server's `LockTimeout` code: the transaction waited for a lock that
/// another operation held for longer than `maxTransactionLockRequestTimeoutMillis`
/// (5 ms by default). Sent labelled `TransientTransactionError`, and decided by
/// the code, never by the message text.
const LOCK_TIMEOUT_CODE: i32 = 24;

/// The server's `TransactionTooLargeForCache` code: WiredTiger rolled the
/// transaction back because its own write set will not fit in the cache
/// ("transaction is too large and will not fit in the storage engine cache",
/// WiredTiger `-31800`). Sent with no `TransientTransactionError` label. mongod
/// sends it instead of 365/112 only when the transaction holds more than
/// `transactionTooLargeForCacheThreshold` (0.75) of the cache's dirty bytes. A
/// replay cannot help: the same writes meet the same cache (#1837). It can
/// arrive on `commitTransaction` too: the commit writes the transaction's oplog
/// entry, which can push a write set just under the ceiling over it (#1991).
const TRANSACTION_TOO_LARGE_FOR_CACHE_CODE: i32 = 388;

/// Pause before the single retry of an unconditional delete that hit a write
/// conflict: long enough for the winner's transaction to commit, so the retry
/// does not just collide with it again.
const WRITE_CONFLICT_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(25);

/// Persisted metadata from a successful attempt. The caller retains the payload
/// across retries and moves it into the returned resource only after commit.
struct ResourceWriteOutcome {
    id: String,
    version_id: String,
    created_at: DateTime<Utc>,
    last_updated: DateTime<Utc>,
    fhir_version: FhirVersion,
}

impl ResourceWriteOutcome {
    fn into_resource(
        self,
        tenant: &TenantContext,
        resource_type: &str,
        resource: Value,
    ) -> StoredResource {
        StoredResource::from_storage(
            resource_type,
            &self.id,
            self.version_id,
            tenant.tenant_id().clone(),
            resource,
            self.created_at,
            self.last_updated,
            None,
            self.fhir_version,
        )
    }
}

/// Why one attempt at a versioned write failed.
enum WriteAttemptError {
    /// The server refused the write because a concurrent writer got there
    /// first (`WriteConflict`, code 112); nothing was written.
    Conflict(MongoError),
    /// Anything else, already in its final form.
    Storage(StorageError),
}

impl WriteAttemptError {
    /// Classifies a driver error raised inside the attempt's session. Only the
    /// `WriteConflict` code says another writer got to the document, and not
    /// when its message names a rollback for eviction ([`is_eviction_rollback`]):
    /// that one is cache pressure, with nobody having won. Nor when it names a
    /// catalog change ([`is_catalog_change_conflict`]). A transaction the
    /// server aborted for any other reason keeps its driver error so
    /// [`replay_aborted_writes`] can decide what to do with it. This is for the
    /// resource document of an update or a delete (its in-session read and its
    /// compare-and-swap), and for a restore's compare-and-swap on the resource
    /// document. A plain `WriteConflict` in the write's search-index step is
    /// marked ([`in_search_index_step`]) and replayed instead (#2269), as are a
    /// create's resource insert, history insert and commit, a restore's
    /// history insert and commit (#2300), and an update's or a delete's
    /// history insert and commit ([`ReplayedStep`], #2342).
    fn driver(context: &str, err: MongoError) -> Self {
        if has_server_code(&err, WRITE_CONFLICT_CODE)
            && !is_eviction_rollback(&err)
            && !is_catalog_change_conflict(&err)
        {
            Self::Conflict(err)
        } else {
            Self::Storage(internal_driver_error(context, err))
        }
    }

    /// [`aborts_failed_write`] for an attempt's error. A lost race
    /// ([`Self::Conflict`]) is aborted too, before the read of
    /// [`MongoBackend::lost_race`] or an unconditional delete's second attempt
    /// (#2307).
    fn aborts_transaction(&self) -> bool {
        match self {
            Self::Conflict(_) => true,
            Self::Storage(err) => aborts_failed_write(err),
        }
    }
}

/// The driver error behind `err` when the server aborted the write's
/// transaction for a reason other than a lost race on the resource: labelled
/// `TransientTransactionError` without the `WriteConflict` code, or with one
/// that names a catalog change ([`is_catalog_change_conflict`]). A chunk
/// migration holding the critical section of one of the write's collections
/// (`StaleConfig`) is the common case. The aborted attempt committed nothing;
/// another attempt must still check the original version precondition. An
/// eviction rollback is not one: see [`rolled_back_for_eviction`].
///
/// A plain `WriteConflict` raised in a marked [`ReplayedStep`] counts as one
/// too: the search-index step (#2269), a create's resource insert, history
/// insert or commit and a restore's history insert or commit (#2300), and an
/// update's or a delete's history insert or commit (#2342). The rows of
/// `search_index` are also written by writers that leave the resource's
/// version alone (the deferred-rows batch, `$reindex`), so that 112 does not say
/// another write won the resource; reporting it as a conflict would answer an
/// `If-Match` update or a versioned delete with a 409 for a resource that did
/// not move. The other steps carry no version a conflict could say was lost: a
/// create has none, and a restore, an update and a delete already hold the
/// resource document by their history insert: their compare-and-swap ran first
/// in the same transaction, so a writer that wanted the document met it there.
/// The replay's own check, in a new session, still catches a real winner
/// (`VersionConflict` or `NotFound` for an update and a delete,
/// `AlreadyExists` for a create, a missing tombstone for a restore).
///
/// The name predates #2269. A 112 in a marked step does come from another
/// writer, but it does not say that writer won the resource. A create or a
/// `PUT` to a new id meets one on its resource insert while another write of
/// the same id is uncommitted, and runs out of attempts when that write stays
/// uncommitted through all of them (#2300). A purge marks every command of its
/// transaction ([`ReplayedStep::Purge`], #2146): it wins nothing a conflict
/// could name, and a rerun that finds the resource already purged answers
/// `NotFound`.
fn aborted_without_conflicting_writer(err: &StorageError) -> Option<&MongoError> {
    let marked_step = replayed_step(err).is_some();
    kept_driver_error(err).filter(|driver| {
        replayable_abort(
            driver.contains_label(mongodb::error::TRANSIENT_TRANSACTION_ERROR),
            driver.contains_label(mongodb::error::UNKNOWN_TRANSACTION_COMMIT_RESULT),
            has_server_code(driver, WRITE_CONFLICT_CODE),
            is_catalog_change_conflict(driver),
            is_eviction_rollback(driver),
            marked_step,
        )
    })
}

/// The decision behind [`aborted_without_conflicting_writer`], taken on the
/// facts it reads off the driver error and the error chain, so it can be pinned
/// without constructing a labelled driver error (the driver offers no public
/// way to attach a label).
///
/// A write is run again when the server aborted its transaction
/// (`transient_label`), the commit's outcome is not unknown
/// (`unknown_commit_result`), the abort is not a cache-pressure rollback
/// (`eviction`), and it was not a lost race on the resource: no
/// `WriteConflict` (`write_conflict`), or one that names a catalog change
/// (`catalog_change`), or one raised in a marked step ([`ReplayedStep`],
/// `marked_step`, #2269, #2300, #2342).
fn replayable_abort(
    transient_label: bool,
    unknown_commit_result: bool,
    write_conflict: bool,
    catalog_change: bool,
    eviction: bool,
    marked_step: bool,
) -> bool {
    transient_label
        && !unknown_commit_result
        && !eviction
        && (!write_conflict || catalog_change || marked_step)
}

/// A single-resource write step whose plain `WriteConflict` (112) does not say
/// that another write won the resource, so [`replay_aborted_writes`] runs the
/// write again and the rerun's own precondition check decides (a create: its
/// existence check; a restore: its tombstone read; an update and a delete: their
/// version check). See [`in_replayed_step`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplayedStep {
    /// `index_resource` / `delete_search_index` (#2269). The rows of
    /// `search_index` are also written by writers that leave the resource's
    /// version alone.
    SearchIndex,
    /// A create's `resources` insert (#2300). Usually only another write of the
    /// same id conflicts, and the rerun's existence check finds it once it has
    /// committed; a server-assigned id has no rival.
    ResourceInsert,
    /// A create's, a restore's, an update's or a delete's `resource_history`
    /// insert (#2300, #2342). The write already holds the resource document,
    /// and the row's unique (tenant, type, id, version) key is written only by
    /// writers that changed that document first.
    HistoryInsert,
    /// A create's, a restore's, an update's or a delete's commit that applied
    /// nothing (#2300, #2342).
    Commit,
    /// Any command of a purge's transaction, its reads and its deletes
    /// (#2146). A purge carries no version a conflict could say was lost and
    /// means the same after the other writer commits, so a conflict on any
    /// document it touches is run again and the rerun's own writes decide:
    /// `NotFound` when they find nothing left to change because the other
    /// writer already purged it.
    Purge,
}

impl ReplayedStep {
    /// The step's name, for the log.
    fn name(self) -> &'static str {
        match self {
            Self::SearchIndex => "search_index",
            Self::ResourceInsert => "resource_insert",
            Self::HistoryInsert => "history_insert",
            Self::Commit => "commit",
            Self::Purge => "purge",
        }
    }
}

/// A driver error raised by a [`ReplayedStep`]. It wraps the driver error and is
/// placed in an error's [`source`](std::error::Error::source) chain by
/// [`in_replayed_step`], so [`kept_driver_error`] still finds the driver error
/// beneath it and the message is unchanged.
#[derive(Debug)]
struct ReplayedStepError {
    step: ReplayedStep,
    driver: MongoError,
}

impl std::fmt::Display for ReplayedStepError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.driver, f)
    }
}

impl std::error::Error for ReplayedStepError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.driver)
    }
}

/// Marks `err`, raised by `step` of a single-resource write, so
/// [`replayed_step`] can tell it from the same driver error raised on the
/// resource document (#2269, #2300). Only an `Internal` error whose source is a
/// driver error is re-boxed; anything else passes through, and the message is
/// never changed.
fn in_replayed_step(step: ReplayedStep, err: StorageError) -> StorageError {
    match err {
        StorageError::Backend(BackendError::Internal {
            backend_name,
            message,
            source: Some(source),
        }) => {
            let source = match source.downcast::<MongoError>() {
                Ok(driver) => Box::new(ReplayedStepError {
                    step,
                    driver: *driver,
                }) as Box<dyn std::error::Error + Send + Sync>,
                Err(source) => source,
            };
            StorageError::Backend(BackendError::Internal {
                backend_name,
                message,
                source: Some(source),
            })
        }
        other => other,
    }
}

/// Marks `err`, raised by a single-resource write's search-index step, so
/// [`replayed_step`] can tell it from the same driver error raised on the
/// resource document (#2269); see [`in_replayed_step`].
fn in_search_index_step(err: StorageError) -> StorageError {
    in_replayed_step(ReplayedStep::SearchIndex, err)
}

/// The [`ReplayedStep`] `err` was marked with by [`in_replayed_step`], if any.
fn replayed_step(err: &StorageError) -> Option<ReplayedStep> {
    let mut source = std::error::Error::source(err);
    while let Some(cause) = source {
        if let Some(marked) = cause.downcast_ref::<ReplayedStepError>() {
            return Some(marked.step);
        }
        source = cause.source();
    }
    None
}

/// The driver error behind `err` when WiredTiger rolled the write's
/// transaction back under cache pressure ([`is_eviction_rollback`]): a labelled
/// 112 naming the eviction, or a 365. Nothing committed and no writer won, so
/// it is not a `VersionConflict`; it is not run again either, because the same
/// write meets the same cache, the reason a lone Bundle's eviction is not
/// replayed (#1895). It ends as `Unavailable`, a retryable 503.
fn rolled_back_for_eviction(err: &StorageError) -> Option<&MongoError> {
    kept_driver_error(err).filter(|driver| is_eviction_rollback(driver))
}

/// Runs one single-resource write again, up to
/// [`super::retry::WRITE_ABORT_RETRY`], while
/// the server aborts its transaction for a reason other than a lost race
/// ([`aborted_without_conflicting_writer`]); a plain `WriteConflict` in a
/// [`ReplayedStep`] is one (#2269, #2300, #2342). Every attempt starts its own
/// session, so it begins from its first read. A failed attempt's transaction
/// is aborted, and the abort awaited, before the next attempt starts
/// ([`abort_failed_write`], #2307), except after a failure with no usable
/// server and after the commit was sent ([`aborts_failed_write`]). A write
/// that keeps being aborted ends as `Unavailable`, which the REST layer
/// answers with a retryable 503, as does an eviction rollback
/// ([`rolled_back_for_eviction`]) without a second attempt. Any other error
/// ends the write at once. So does a failure with no usable server
/// ([`no_usable_server`]): such a write is not run again, whether or not it
/// skipped the `hello` check, because another attempt would wait the same
/// server-selection timeout and push the answer past the REST request timeout;
/// its caller answers it as `Unavailable`
/// ([`MongoBackend::unavailable_write_error`], #2308).
///
/// An abort that only time ends gets more attempts (#2267): a `WriteConflict`
/// that names a catalog change, `SnapshotUnavailable` or `LockTimeout`
/// ([`is_catalog_or_lock_abort`]), which the database's own index builds can
/// cause by changing the catalog of a collection the write touches (that a
/// given `LockTimeout` comes from a build is inferred). After the fourth
/// attempt such a write goes on, up to
/// [`super::retry::CATALOG_OR_LOCK_ABORT_RETRY`], with half-jittered pauses,
/// and starts no further attempt that could end past
/// [`super::retry::CATALOG_OR_LOCK_ABORT_BUDGET`] (12 s) or past the write's
/// deadline (`single_write_deadline`, so `HFS_REQUEST_TIMEOUT` still comes
/// first). The first four attempts and their pauses are the same for every
/// abort. Every other abort keeps exactly four attempts, in particular a plain
/// `WriteConflict` of a [`ReplayedStep`] (#2300), which must not get slower, and
/// `StaleConfig`. A lost race, an eviction rollback and a commit of unknown
/// outcome are decided before any of this and are not run again.
///
/// The 503 after the last attempt names the write and how many times it was
/// aborted, not why: a create or a `PUT` to a new id also runs out of attempts
/// when another write of the same id stays uncommitted through all of them
/// (#2300). The eviction 503 names the write and its cause. The driver error,
/// its code, the step of an aborted attempt and the time the write took go to
/// the log only.
async fn replay_aborted_writes<T, F, Fut>(what: &str, mut attempt: F) -> StorageResult<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = StorageResult<T>>,
{
    let started = tokio::time::Instant::now();
    // The time left until the write's deadline, counted from `started` like the
    // elapsed time below. Only the attempts past the fourth of a catalog-change
    // or lock-timeout abort look at it (`next_write_replay_delay`).
    let deadline =
        commit_deadline::single_write_deadline_at().map(|at| at.saturating_duration_since(started));
    let mut attempts = 1;
    loop {
        let attempt_started = tokio::time::Instant::now();
        let err = match attempt().await {
            Err(err) if no_usable_server(&err).is_some() => return Err(err),
            Err(err) if aborted_without_conflicting_writer(&err).is_some() => err,
            Err(err) if rolled_back_for_eviction(&err).is_some() => {
                tracing::warn!(
                    error_code = rolled_back_for_eviction(&err).and_then(driver_error_code),
                    "mongodb rolled the {what} transaction back for eviction under cache pressure; not running it again: {err}"
                );
                return Err(eviction_unavailable(what));
            }
            outcome => return outcome,
        };
        let elapsed = started.elapsed();
        let Some(backoff) = next_write_replay_delay(
            aborted_without_conflicting_writer(&err).is_some_and(is_catalog_or_lock_abort),
            attempts,
            elapsed,
            attempt_started.elapsed(),
            deadline,
            jitter_fraction(),
        ) else {
            tracing::warn!(
                attempts,
                elapsed_ms = elapsed.as_millis() as u64,
                error_code = aborted_without_conflicting_writer(&err).and_then(driver_error_code),
                step = replayed_step(&err).map(ReplayedStep::name),
                "mongodb aborted the {what} transaction {attempts} times; giving up: {err}"
            );
            return Err(write_unavailable(format!(
                "The {what} was aborted by the database {attempts} times; retry the request"
            )));
        };
        tracing::warn!(
            attempt = attempts,
            error_code = aborted_without_conflicting_writer(&err).and_then(driver_error_code),
            step = replayed_step(&err).map(ReplayedStep::name),
            backoff_ms = backoff.as_millis() as u64,
            elapsed_ms = elapsed.as_millis() as u64,
            "mongodb aborted the {what} transaction; running it again: {err}"
        );
        tokio::time::sleep(backoff).await;
        attempts += 1;
    }
}

/// `Unavailable` (a retryable 503) for a single-resource write that did not
/// commit; see [`replay_aborted_writes`].
fn write_unavailable(message: String) -> StorageError {
    StorageError::Backend(BackendError::Unavailable {
        backend_name: "mongodb".to_string(),
        message,
    })
}

/// The answer of a write (`what`) whose transaction the database rolled back
/// under cache pressure: [`replay_aborted_writes`] gives it without a second
/// attempt. A purge never answers it: the purge's own attempt hands such a
/// rollback back before the replay sees it, and the purge goes on without a
/// transaction (#2146).
fn eviction_unavailable(what: &str) -> StorageError {
    write_unavailable(format!(
        "The {what} was rolled back by the database under cache pressure; retry the request"
    ))
}

/// Whether the failed single-resource write attempt that raised `err` has its
/// open transaction aborted before anything runs next ([`abort_failed_write`],
/// #2307). Every failure is, except:
///
/// - one with no usable server ([`no_usable_server`]): the abort would select
///   a server again and wait out a second server-selection timeout, as on the
///   Bundle path ([`abort_failed_attempt`], #2308). Such a write is not
///   replayed and the dropped session aborts in the background (mongodb 3.7
///   `client/session.rs`, `impl Drop for ClientSession`);
/// - one raised by the commit ([`ReplayedStep::Commit`], or
///   [`TransactionError::CommitOutcomeUnknown`] after the settling read): the
///   driver marks the transaction committed before it sends `commitTransaction`
///   and refuses `abortTransaction` after that (`client/session/action.rs`).
fn aborts_failed_write(err: &StorageError) -> bool {
    no_usable_server(err).is_none()
        && replayed_step(err) != Some(ReplayedStep::Commit)
        && !matches!(
            err,
            StorageError::Transaction(TransactionError::CommitOutcomeUnknown { .. })
        )
}

/// Passes a single-resource write attempt's result through, after aborting the
/// attempt's transaction when it failed and `aborts` says to ([`aborts_failed_write`]).
/// Whatever runs next starts only once the abort was answered or failed, so,
/// unless the abort itself failed, after the server has ended the failed
/// transaction and released the documents it wrote: the replay
/// ([`replay_aborted_writes`]), an unconditional delete's second attempt, the
/// `create_or_update` re-read after a lost compare-and-swap, and
/// [`MongoBackend::lost_race`]'s read. Before, only `Drop` aborted it, in the
/// background, and the next attempt got past the failed one's writes only if
/// that abort had finished or the pool (most recently returned first,
/// `client/session/pool.rs`) handed it the failed server session. A network
/// error marks that session dirty, so the pool drops it.
///
/// A success, an error that is not aborted, and a write without a transaction
/// (`None`) leave `session` to the caller.
async fn abort_failed_write<T, E>(
    session: &mut Option<ClientSession>,
    attempt: Result<T, E>,
    aborts: impl FnOnce(&E) -> bool,
) -> Result<T, E> {
    if let Err(err) = &attempt
        && aborts(err)
    {
        abort_attempt_transaction(session).await;
    }
    attempt
}

/// Aborts the open transaction of the session in `session` and waits for the
/// abort. The result is ignored: the driver ignores the server's error itself.
/// The abort runs in its own task, which is joined, so a caller that stops
/// waiting (the REST request timeout) does not cancel it in flight: the driver
/// marks the transaction aborted before it sends the command, so a cancelled
/// abort would leave the dropped session nothing to abort and the server
/// transaction would hold the write's documents until
/// `transactionLifetimeLimitSeconds` (inferred).
async fn abort_attempt_transaction(session: &mut Option<ClientSession>) {
    let Some(mut failed) = session.take() else {
        return;
    };
    let abort = tokio::spawn(async move {
        let _ = failed.abort_transaction().await;
    });
    let _ = abort.await;
}

/// The session of a single-resource write attempt that failed and was not
/// aborted ([`aborts_failed_write`]), kept for the write's next attempt.
///
/// Of those, only a failure raised by the commit is run again (one with no
/// usable server is not, [`replay_aborted_writes`]). The driver refuses
/// `abortTransaction` once it has sent `commitTransaction`, so if the server
/// left that transaction open (a commit a `failCommand` failpoint refused
/// without running it), only the next transaction on the same server session
/// ends it. [`MongoBackend::begin_single_write_session`] starts the next
/// attempt's transaction on the kept session, so the replay ends it with its
/// first command instead of meeting its writes with `WriteConflict` until
/// `transactionLifetimeLimitSeconds`. Before, a dropped session went back to
/// the driver's pool from a spawned task, and the replay found the same server
/// session only when that task had run first and nothing else had taken a
/// session in between (mongodb 3.7 `client/session.rs`, `impl Drop for
/// ClientSession`; `client/session/pool.rs`). On a loaded CI host
/// `write_abort_retry::an_update_aborted_at_commit_is_run_again` and
/// `a_create_that_hit_a_write_conflict_at_its_commit_is_run_again` lost that
/// race and gave up after four attempts.
///
/// A write that is not run again drops the kept session when it returns, as
/// it dropped the attempt's session before.
#[derive(Default)]
struct RefusedCommitSession(std::sync::Mutex<Option<ClientSession>>);

impl RefusedCommitSession {
    /// The kept session, for the next attempt; `None` before the first.
    fn take(&self) -> Option<ClientSession> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    /// Keeps what is left in a failed attempt's `session`: nothing after an
    /// abort ([`abort_failed_write`] takes the session), the session after a
    /// failure that was not aborted.
    fn keep_after<T, E>(&self, attempt: &Result<T, E>, session: &mut Option<ClientSession>) {
        if attempt.is_err() {
            *self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = session.take();
        }
    }
}

impl<E: Into<StorageError>> From<E> for WriteAttemptError {
    fn from(err: E) -> Self {
        Self::Storage(err.into())
    }
}

/// True when the server refused (and rolled back) a write because another
/// operation got to the document first.
///
/// Inside a multi-document transaction MongoDB does not queue behind a
/// conflicting writer the way PostgreSQL queues behind a row lock: the loser's
/// write fails at once with `WriteConflict` (112), labelled
/// `TransientTransactionError`, and its transaction is aborted. The label on
/// its own means the transaction did not and will not commit and running it
/// again is safe, which is what the bundle replay needs, so both are
/// classified here. It does not by itself mean another writer won: a chunk
/// migration's `StaleConfig` carries the label too, and the single-resource
/// writes decide a lost race by the code alone ([`WriteAttemptError::driver`]).
/// `UnknownTransactionCommitResult` is deliberately not: there the write may
/// have landed.
///
/// This used to reach the client as `BackendError::Internal` -> 500 (#1405):
/// "the server failed", for what is "you lost a race, read and retry".
pub(super) fn is_write_conflict(err: &MongoError) -> bool {
    err.contains_label(mongodb::error::TRANSIENT_TRANSACTION_ERROR)
        || has_server_code(err, WRITE_CONFLICT_CODE)
}

/// True when the server rolled a transaction back with `TemporarilyUnavailable`
/// (365), whatever labels came with it (#1700). Not part of [`is_write_conflict`]:
/// that one also drives the single-resource write paths, which this does not
/// change.
fn is_temporarily_unavailable(err: &MongoError) -> bool {
    has_server_code(err, TEMPORARILY_UNAVAILABLE_CODE)
}

/// True when `err` is a server failure with `code`, as a failed command or as a
/// per-write error.
fn has_server_code(err: &MongoError, code: i32) -> bool {
    server_error_message(err, code).is_some()
}

/// The server's message when `err` is a server failure with `code`, as a failed
/// command, a per-write error, or the first matching per-document error of an
/// `insert_many`.
fn server_error_message(err: &MongoError, code: i32) -> Option<&str> {
    match err.kind.as_ref() {
        MongoErrorKind::Command(command) if command.code == code => Some(&command.message),
        MongoErrorKind::Write(mongodb::error::WriteFailure::WriteError(write))
            if write.code == code =>
        {
            Some(&write.message)
        }
        MongoErrorKind::InsertMany(insert) => insert
            .write_errors
            .as_ref()?
            .iter()
            .find(|error| error.code == code)
            .map(|error| error.message.as_str()),
        _ => None,
    }
}

/// True when WiredTiger rolled the transaction back under cache pressure
/// ([`EVICTION_ROLLBACK_REASON`], [`CACHE_OVERFLOW_ROLLBACK_REASON`],
/// [`CACHE_CAPACITY_OVERFLOW_REASON`], or [`OLDEST_PINNED_TX_REASON`]): code
/// 365 whatever its message, or a `WriteConflict` whose message names one of
/// those reasons. A plain `WriteConflict` (a lost race) is not one.
///
/// Inside a multi-document transaction mongod reports the rollback as a
/// labelled 112 carrying the reason; at commit it arrives as an unlabelled 365.
/// `TransactionTooLargeForCache` (388) is decided before this one.
fn is_eviction_rollback(err: &MongoError) -> bool {
    is_temporarily_unavailable(err)
        || server_error_message(err, WRITE_CONFLICT_CODE).is_some_and(|message| {
            message.contains(EVICTION_ROLLBACK_REASON)
                || message.contains(CACHE_OVERFLOW_ROLLBACK_REASON)
                || message.contains(CACHE_CAPACITY_OVERFLOW_REASON)
                || message.contains(OLDEST_PINNED_TX_REASON)
        })
}

/// True when `err` is a `WriteConflict` whose transaction's snapshot predates
/// a catalog change on the collection ([`CATALOG_CHANGE_REASON`]), not a write
/// that lost a race to another writer.
fn is_catalog_change_conflict(err: &MongoError) -> bool {
    server_error_message(err, WRITE_CONFLICT_CODE)
        .is_some_and(|message| message.contains(CATALOG_CHANGE_REASON))
}

/// True when `err` is an abort that only time ends: a `WriteConflict` that
/// names a catalog change ([`is_catalog_change_conflict`]),
/// `SnapshotUnavailable` ([`SNAPSHOT_UNAVAILABLE_CODE`]) or `LockTimeout`
/// ([`LOCK_TIMEOUT_CODE`]). Each says the transaction met catalog or lock
/// state that a later attempt may not meet, and none says another writer won
/// anything. A plain `WriteConflict`, which another write of the same id that
/// stays uncommitted raises (#2300), and `StaleConfig` are not one.
///
/// It decides only how long a write that [`aborted_without_conflicting_writer`]
/// already judged replayable keeps trying
/// ([`CATALOG_OR_LOCK_ABORT_RETRY`](super::retry::CATALOG_OR_LOCK_ABORT_RETRY),
/// #2267); it does not decide whether the write is replayed at all. That a
/// `LockTimeout` comes from the database's own index build is inferred, not
/// established, for a lock timeout names no holder; a wait is what ends any of
/// them.
fn is_catalog_or_lock_abort(err: &MongoError) -> bool {
    is_catalog_change_conflict(err)
        || has_server_code(err, SNAPSHOT_UNAVAILABLE_CODE)
        || has_server_code(err, LOCK_TIMEOUT_CODE)
}

/// True when `err` is `TransactionTooLargeForCache` (388): as a failed command
/// (an entry's write, or `commitTransaction` itself, #1991), a per-write error,
/// or any per-document error of an `insert_many`, the shape
/// the search-index insert reports it in (#1837). Decided by the code, never by
/// the message text.
fn is_too_large_for_cache(err: &MongoError) -> bool {
    has_server_code(err, TRANSACTION_TOO_LARGE_FOR_CACHE_CODE)
}

/// True when `err` kept a driver error that says the cache could not hold the
/// transaction's writes: `TransactionTooLargeForCache` ([`is_too_large_for_cache`])
/// or a rollback under cache pressure ([`is_eviction_rollback`]: code 365, or a
/// labelled `WriteConflict` that names the eviction or the cache overflow).
/// These are the two classes the Bundle path refuses to replay (#1837, #1895):
/// the same writes meet the same cache.
///
/// The deferred search rows' batch transaction (`deferred_index.rs`) answers
/// this with a smaller transaction instead of a replay of the same one, and
/// leaves a single resource that fails like this to fail alone (#2031). It
/// walks the error's source chain, so it sees the driver error only where the
/// failing site kept it ([`internal_driver_error`]), as every write of that
/// batch does.
pub(super) fn is_cache_overflow_failure(err: &StorageError) -> bool {
    kept_driver_error(err)
        .is_some_and(|driver| is_too_large_for_cache(driver) || is_eviction_rollback(driver))
}

/// True when `err` kept a `TransactionTooLargeForCache` (388), the one class of
/// [`is_cache_overflow_failure`] that is about the transaction's own write set
/// rather than the cache's load at that moment: WiredTiger rolled the
/// transaction back because it holds most of the dirty cache by itself, so the
/// same writes fail the same way (#1837). An eviction rollback (365, or a
/// labelled 112) is the cache's load, which another writer's work can change.
///
/// The deferred rows' batch (#2031) refuses to replay a lone resource that
/// fails with this, and replays one that fails with the other class.
pub(super) fn is_too_large_for_cache_failure(err: &StorageError) -> bool {
    kept_driver_error(err).is_some_and(is_too_large_for_cache)
}

/// The driver error `err` kept as its [`source`](std::error::Error::source), the
/// first one found walking the chain. `None` when the failing site stringified
/// it ([`internal_error`]) or never had one.
fn kept_driver_error(err: &StorageError) -> Option<&MongoError> {
    let mut source = std::error::Error::source(err);
    while let Some(cause) = source {
        if let Some(driver) = cause.downcast_ref::<MongoError>() {
            return Some(driver);
        }
        source = cause.source();
    }
    None
}

/// The driver error behind `err` when it is one the server labelled as a
/// transient transaction abort — the transaction did not and will not commit,
/// and running it again from the start is safe (#1586).
///
/// Walks the [`source`](std::error::Error::source) chain, so it finds the
/// driver error only where the failing site kept it ([`internal_driver_error`],
/// `classify_mongodb_error`); a site that stringified it reads as an ordinary
/// failure. Decided by [`is_write_conflict`], which checks the label first and
/// deliberately excludes `UnknownTransactionCommitResult`, or by an unlabelled
/// code 365 ([`is_temporarily_unavailable`], #1700).
///
/// Not [`WriteAttemptError`]: its blanket `From` takes any typed error as final,
/// which is exactly what hid the label.
fn transient_transaction_abort(err: &StorageError) -> Option<&MongoError> {
    kept_driver_error(err)
        .filter(|driver| is_write_conflict(driver) || is_temporarily_unavailable(driver))
}

/// Why an error raised by a bundle entry or by the ledger write counts as a
/// transient abort.
#[derive(Debug)]
struct TransientEntryAbort {
    /// The server's error code, when a driver error that carries one was kept.
    code: Option<i32>,
    /// True when the abort was a cache-pressure rollback
    /// ([`is_eviction_rollback`]); false for a transport failure.
    eviction: bool,
    /// Raw detail for the retry log. Never shown to a client.
    reason: String,
}

/// Whether the error a bundle entry (or the ledger write, #2037) raised means
/// the server aborted the bundle transaction for a transient reason, so the
/// bundle may be run again (#1586). `at` says which of the two it was: it words
/// the reason (`Entry processing failed: ` or `Deferred search index ledger
/// write failed: `), and nothing else.
///
/// The classifier the bundle loop uses; two shapes qualify:
///
/// - a driver error the failing site kept and the server labelled
///   ([`transient_transaction_abort`]);
/// - [`BackendError::Unavailable`]. The session-scoped search paths reached by
///   an `ifNoneExist` probe (`or_query_error`, so `classify_mongodb_error`)
///   turn a transport failure — an `Io` error, a cleared connection pool, a
///   failed server selection — into `Unavailable` and drop the driver error
///   with its labels, so the first shape cannot see it. Since #2334
///   `classify_mongodb_error` also turns a command the server refused with a
///   state-change or retryable-read code ([`is_transient_read_server_error`])
///   into `Unavailable`. An entry runs before the commit, and the attempt
///   aborts the transaction before any replay, so none of its writes can have
///   committed. Such an abort has `code: None`: the server code is in the
///   `warn` line `mongodb_unavailable` wrote when it classified the error. A
///   failed commit never comes here: `CommitAttempts::after_failure` reads the
///   driver error and its labels, and an unknown outcome is re-sent, never
///   replayed.
///
/// Local to the bundle loop on purpose: `classify_mongodb_error` and
/// `BackendError` keep the shape the rest of the backend and the REST layer
/// rely on. A `Timeout` is not here; it is the server stopping work at its own
/// deadline, which a replay would only meet again.
fn transient_abort(err: &StorageError, at: FailedAt) -> Option<TransientEntryAbort> {
    let failed = at.failed_unnumbered();
    if let Some(driver) = transient_transaction_abort(err) {
        return Some(TransientEntryAbort {
            code: driver_error_code(driver),
            eviction: is_eviction_rollback(driver),
            reason: format!("{failed}: {err}"),
        });
    }
    // `Unavailable`'s `Display` is `backend unavailable: {backend_name}: {message}`;
    // the reason takes the message alone, which names the failure without the
    // driver text (that went to the `warn` log, #2303).
    if let StorageError::Backend(BackendError::Unavailable { message, .. }) = err {
        return Some(TransientEntryAbort {
            code: None,
            eviction: false,
            reason: format!("{failed}: {message}"),
        });
    }
    None
}

/// The [`TransactionError::TooLargeForCache`] for a `TransactionTooLargeForCache`
/// (388), wherever the Bundle met it: an entry's write ([`entry_attempt_error`]),
/// the deferred-search-index ledger ([`ledger_attempt_error`], #1975) or the
/// commit ([`CommitAttempts::after_failure`], #1991). They are one cause: the
/// Bundle's own write set does not fit WiredTiger's cache, so neither a replay
/// nor a re-sent commit can help (#1837). A lone Bundle's eviction rollback is
/// another cause and is built in [`lone_eviction_failure`] (#1895).
///
/// `entries` is the Bundle's entry count. `reason` is the raw driver detail
/// behind a prefix that says where it happened (`Entry N processing failed: `,
/// `Deferred search index ledger write failed: ` or `Commit failed: `, see
/// [`FailedAt::failed`]). It is for the log only.
///
/// It carries [`TooLargeForCacheCause::WriteSetTooLarge`];
/// [`lone_eviction_failure`] carries [`TooLargeForCacheCause::LoneEviction`]
/// (#1993).
fn write_set_too_large_for_cache(entries: usize, reason: String) -> TransactionError {
    TransactionError::TooLargeForCache {
        cause: TooLargeForCacheCause::WriteSetTooLarge,
        entries,
        reason,
    }
}

/// The verdicts a bundle entry's write and the ledger's write share, given the
/// error `err` raised at `at` in a transaction of `entries` entries (#1586,
/// #1837, #2037). `None` is "anything else", which the two callers answer
/// differently ([`entry_attempt_error`], [`ledger_attempt_error`]). `at` words
/// the log-only reasons and is carried into the transient verdicts; it is an
/// entry or the ledger, since the commit classifies its own failures
/// ([`CommitAttempts::after_failure`]).
///
/// - A refused transaction (`IllegalOperation`, 20, [`transactions_refused`]) comes
///   before everything: it is [`BundleAttemptError::TransactionsRefused`], not an
///   entry's fault and not replayed (#2308).
/// - A failure with no usable server ([`no_usable_server`]) is
///   [`BundleAttemptError::NoUsableServer`], also not replayed (#2308): the
///   driver labels it a transient abort, but every replay would wait out the
///   server-selection timeout again.
/// - `TransactionTooLargeForCache` (388) comes next, whatever labels ride on
///   it: the Bundle's own write set does not fit WiredTiger's cache, so it is
///   [`TransactionError::TooLargeForCache`] and is never replayed, because every
///   replay would meet the same cache. No entry is blamed for it.
/// - A transient abort ([`transient_abort`]) is handed back for a replay.
///   It carries whether it was an eviction rollback; whether to replay is the
///   loop's call (#1895).
fn shared_attempt_error(
    at: FailedAt,
    entries: usize,
    err: &StorageError,
) -> Option<BundleAttemptError> {
    if transactions_refused(err).is_some() {
        return Some(BundleAttemptError::TransactionsRefused {
            at,
            reason: format!("{}: {err}", at.failed()),
        });
    }
    if no_usable_server(err).is_some() {
        return Some(BundleAttemptError::NoUsableServer {
            at,
            reason: format!("{}: {err}", at.failed()),
        });
    }
    if kept_driver_error(err).is_some_and(is_too_large_for_cache) {
        return Some(BundleAttemptError::Failed(write_set_too_large_for_cache(
            entries,
            format!("{}: {err}", at.failed()),
        )));
    }
    transient_abort(err, at).map(|abort| BundleAttemptError::TransientAbort {
        at,
        code: abort.code,
        eviction: abort.eviction,
        reason: abort.reason,
    })
}

/// Why a bundle attempt failed, given the error entry `index` raised in a
/// transaction of `entries` entries (#1586, #1837).
///
/// The verdicts are [`shared_attempt_error`]'s, at [`FailedAt::Entry`]. Anything
/// else is a [`TransactionError::BundleError`] at the entry.
fn entry_attempt_error(index: usize, entries: usize, err: &StorageError) -> BundleAttemptError {
    shared_attempt_error(FailedAt::Entry(index), entries, err).unwrap_or_else(|| {
        BundleAttemptError::Failed(TransactionError::BundleError {
            index,
            message: format!("{}: {err}", FailedAt::Entry(index).failed_unnumbered()),
        })
    })
}

/// Aborts the attempt's transaction and hands `error` back, except after a
/// failure with no usable server ([`BundleAttemptError::NoUsableServer`]),
/// where it hands `error` back at once (#2308).
///
/// The driver moves a transaction from starting to in-progress once its first
/// operation returns, whatever the result, a server-selection failure included
/// (mongodb 3.7 `client/executor.rs`). An in-progress transaction's
/// `abortTransaction` runs as a full operation (`client/session/action.rs`), so
/// it selects a server and waits out the server-selection timeout a second time:
/// measured 2.0-2.2 s for a Bundle against a 1000 ms timeout, so twice the
/// default 15 s would reach the REST request timeout (inferred). The Bundle loop
/// ends the Bundle at once on `NoUsableServer` and drops the session;
/// `ClientSession`'s `Drop` spawns the abort in the background
/// (`client/session.rs`, `impl Drop for ClientSession`), as on the single-write
/// path.
async fn abort_failed_attempt(
    session: &mut ClientSession,
    error: BundleAttemptError,
) -> BundleAttemptError {
    if !matches!(error, BundleAttemptError::NoUsableServer { .. }) {
        let _ = session.abort_transaction().await;
    }
    error
}

/// Why a bundle attempt failed when its deferred-search-index ledger could not
/// be written, given a transaction of `entries` entries (#1975).
///
/// The ledger belongs to no entry, so no entry is blamed for it: every log-only
/// reason it produces says `Deferred search index ledger write failed: `, never
/// `Entry N ...` and never the commit (#2037). The verdicts are
/// [`shared_attempt_error`]'s, at [`FailedAt::Ledger`]: a cache failure (388) is
/// [`TransactionError::TooLargeForCache`] and a transient abort is handed back
/// as [`entry_attempt_error`] does, so the bundle loop's rules for a replay and
/// for a lone eviction (#1895) apply to it unchanged. Anything else rolled the
/// Bundle back on the server's side, a [`TransactionError::RolledBack`] (HTTP
/// 500). A [`TransactionError::BundleError`] would answer 400 about an entry the
/// client never sent.
fn ledger_attempt_error(entries: usize, err: &StorageError) -> BundleAttemptError {
    shared_attempt_error(FailedAt::Ledger, entries, err).unwrap_or_else(|| {
        BundleAttemptError::Failed(TransactionError::RolledBack {
            reason: format!("Failed to write the deferred search index ledger: {err}"),
        })
    })
}

/// #1895: the error a transient abort ends the Bundle with instead of a replay,
/// or `None` to replay.
///
/// A Bundle that held the whole admission room ran alone: no other Bundle of
/// this backend was open. Its cache-pressure rollback is mostly its own write set
/// meeting the cache, and a replay is rolled back again at about the same entry
/// (benchmark: 49 of 50 such replays failed again while holding the whole
/// room). So it ends as the outcome 388 already has (#1837), with
/// [`TooLargeForCacheCause::LoneEviction`]: the room bounds only this backend's
/// transaction Bundles and other writes share the cache, so the client is not
/// told that a resubmit must fail (#1993). A Bundle that shared the room, or a
/// plain `WriteConflict`, is replayed as before.
///
/// `at` is where the abort arrived, and the reason's prefix names it: `Entry N`,
/// `Deferred search index ledger write` or `Commit`, then ` rolled back for
/// eviction while the Bundle ran alone; not replayed: ` (#2037). The ledger is
/// written before the commit, so a rollback there is not the commit's.
fn lone_eviction_failure(
    holds_whole_room: bool,
    eviction: bool,
    entries: usize,
    at: FailedAt,
    reason: &str,
) -> Option<TransactionError> {
    (holds_whole_room && eviction).then(|| TransactionError::TooLargeForCache {
        cause: TooLargeForCacheCause::LoneEviction,
        entries,
        reason: match at {
            FailedAt::Entry(index) => format!(
                "Entry {index} rolled back for eviction while the Bundle ran alone; \
                 not replayed: {reason}"
            ),
            FailedAt::Ledger => format!(
                "Deferred search index ledger write rolled back for eviction while the \
                 Bundle ran alone; not replayed: {reason}"
            ),
            FailedAt::Commit => format!(
                "Commit rolled back for eviction while the Bundle ran alone; \
                 not replayed: {reason}"
            ),
        },
    })
}

/// What a failed `commitTransaction` means for the bundle (#1586).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommitFailure {
    /// The server aborted the transaction at commit: nothing committed, so the
    /// bundle may be run again from its original entries.
    TransientAbort,
    /// The commit was sent and its outcome is unknown — it may have applied.
    /// Sending the commit again is safe; running the entries again is not.
    UnknownResult,
    /// An earlier commit's outcome was unknown and this one failed some other
    /// way. The earlier one may still have applied, so the outcome stays
    /// unknown: no replay, and no claim that anything was rolled back.
    StillUnknown,
    /// The commit failed in a way that leaves nothing applied.
    RolledBack,
    /// The server refused the commit with `TransactionTooLargeForCache` (388):
    /// WiredTiger rolled the transaction back because its own write set, with
    /// the oplog entry the commit writes, does not fit the cache. Nothing
    /// committed, and neither a replay nor a re-sent commit can fit it (#1991).
    TooLargeForCache,
}

/// The decision behind [`classify_commit_failure`], taken on the facts it reads
/// off the driver error, so it can be pinned without constructing a labelled
/// driver error (the driver offers no public way to attach a label).
///
/// A write-concern error is decided before any label: the server reports it
/// *after* applying the commit, so the commit applied whatever the error's code
/// and labels say. The driver labels only codes `{50, 64, 91}` (and the
/// retryable-write codes) `UnknownTransactionCommitResult`; any other code,
/// such as `UnknownReplWriteConcern` (79), arrives unlabelled and would
/// otherwise be read as "nothing was applied".
///
/// A transient-abort label is honoured only while no earlier commit is
/// unknown: after one, a replay could apply the bundle a second time.
///
/// An unlabelled `TemporarilyUnavailable` (365) rolled the commit back for cache
/// pressure and counts as a transient abort too (#1700). It is the weakest
/// signal: an explicit `UnknownTransactionCommitResult` label outranks it.
fn classify_commit_signals(
    transient_label: bool,
    unknown_result_label: bool,
    temporarily_unavailable: bool,
    write_concern_failed: bool,
    earlier_unknown: bool,
) -> CommitFailure {
    let transient = transient_label || (temporarily_unavailable && !unknown_result_label);
    if write_concern_failed {
        CommitFailure::UnknownResult
    } else if transient {
        if earlier_unknown {
            CommitFailure::StillUnknown
        } else {
            CommitFailure::TransientAbort
        }
    } else if unknown_result_label {
        CommitFailure::UnknownResult
    } else if earlier_unknown {
        CommitFailure::StillUnknown
    } else {
        CommitFailure::RolledBack
    }
}

/// The verdict for a commit refused with `TransactionTooLargeForCache` (388),
/// given the one [`classify_commit_signals`] reached on its other signals
/// (#1991).
///
/// 388 decides only a verdict that already says nothing was applied: a plain
/// [`CommitFailure::RolledBack`], or a [`CommitFailure::TransientAbort`] when a
/// `TransientTransactionError` label rides on it. Both become
/// [`CommitFailure::TooLargeForCache`], as 388 outranks that label on an entry
/// write ([`entry_attempt_error`]). It never overrides a verdict that says the
/// commit may have applied: with a write-concern error or an
/// `UnknownTransactionCommitResult` label the commit is re-sent as before, and
/// after an earlier unknown commit the outcome stays unknown. The driver adds
/// that label only to network and server-selection errors, retryable-write
/// errors and codes 50, 64 and 91, never to 388, so the server's own 388
/// always takes the first branch.
fn too_large_for_cache_at_commit(verdict: CommitFailure) -> CommitFailure {
    match verdict {
        CommitFailure::RolledBack
        | CommitFailure::TransientAbort
        | CommitFailure::TooLargeForCache => CommitFailure::TooLargeForCache,
        CommitFailure::UnknownResult | CommitFailure::StillUnknown => verdict,
    }
}

/// Classifies a failed commit; `earlier_unknown` says a previous commit of the
/// same transaction already failed with an unknown result.
///
/// A commit refused with 388 is settled by [`too_large_for_cache_at_commit`]
/// (#1991). The commit's error is the driver's own, so [`is_too_large_for_cache`]
/// reads it directly, with no [`kept_driver_error`] walk.
fn classify_commit_failure(err: &MongoError, earlier_unknown: bool) -> CommitFailure {
    let verdict = classify_commit_signals(
        err.contains_label(TRANSIENT_TRANSACTION_ERROR),
        err.contains_label(UNKNOWN_TRANSACTION_COMMIT_RESULT),
        is_temporarily_unavailable(err),
        matches!(
            err.kind.as_ref(),
            MongoErrorKind::Write(mongodb::error::WriteFailure::WriteConcernError(_))
        ),
        earlier_unknown,
    );
    if is_too_large_for_cache(err) {
        too_large_for_cache_at_commit(verdict)
    } else {
        verdict
    }
}

/// What to do after a commit failed.
enum CommitStep {
    /// Send the commit again; the entries are not re-run.
    RetryCommit,
    /// Give up with this result.
    Stop(BundleAttemptError),
}

/// One bundle attempt's commit and its commit-only retries.
struct CommitAttempts {
    /// Commits sent so far, the one that just failed included.
    sent: u32,
    /// True once any commit failed with an unknown result.
    outcome_unknown: bool,
    /// The Bundle's entry count, which a commit refused with 388 reports (#1991).
    entries: usize,
    /// How long the commits took and how much time is left, so that a re-send
    /// that cannot end before the Bundle's deadline is not sent (#2320).
    window: ResendWindow,
}

impl CommitAttempts {
    fn new(entries: usize) -> Self {
        Self {
            sent: 1,
            outcome_unknown: false,
            entries,
            window: ResendWindow::unbounded(),
        }
    }

    /// Stops the commit re-sends at the deadline `window` carries (#2320).
    fn with_resend_window(mut self, window: ResendWindow) -> Self {
        self.window = window;
        self
    }

    /// Records how long the commit just sent took.
    fn record_commit(&mut self, took: std::time::Duration) {
        self.window.record_commit(took);
    }

    /// Decides what follows `err`, the failure of the commit just sent.
    ///
    /// The commit is re-sent while its outcome is unknown, up to
    /// [`BUNDLE_COMMIT_RETRIES`] times, and only while a re-send can end before
    /// the Bundle's deadline (#2320): another as slow as the slowest commit so
    /// far must fit in the time left, or the answer is
    /// [`TransactionError::CommitOutcomeUnknown`] with the attempts made. Once
    /// any commit has had an unknown result the answer can only be a retry of
    /// the commit or [`TransactionError::CommitOutcomeUnknown`]: not a replay of
    /// the entries, and not `RolledBack`, which would tell the client nothing
    /// was applied when the earlier commit may have applied it.
    ///
    /// A commit refused with `TransactionTooLargeForCache` (388) stops at once as
    /// [`TransactionError::TooLargeForCache`] with the Bundle's entry count: the
    /// commit is not re-sent and, being `Failed`, the Bundle is not replayed
    /// (#1991). This holds only while nothing says the commit may have applied
    /// ([`too_large_for_cache_at_commit`]).
    fn after_failure(&mut self, err: &MongoError) -> CommitStep {
        // A refused transaction (#2308) stops the Bundle as such, unless an
        // earlier commit may have applied: that one stays unknown. A commit's
        // selection failure is labelled `UnknownTransactionCommitResult`, so
        // `no_usable_server` does not apply here and it keeps its handling below.
        if !self.outcome_unknown && refuses_transactions(err) {
            return CommitStep::Stop(BundleAttemptError::TransactionsRefused {
                at: FailedAt::Commit,
                reason: format!("Commit failed: {err}"),
            });
        }
        match classify_commit_failure(err, self.outcome_unknown) {
            CommitFailure::TransientAbort => CommitStep::Stop(BundleAttemptError::TransientAbort {
                at: FailedAt::Commit,
                code: driver_error_code(err),
                eviction: is_eviction_rollback(err),
                reason: format!("Commit failed: {err}"),
            }),
            CommitFailure::UnknownResult => {
                self.outcome_unknown = true;
                if self.sent > BUNDLE_COMMIT_RETRIES {
                    CommitStep::Stop(BundleAttemptError::Failed(
                        TransactionError::CommitOutcomeUnknown {
                            reason: format!("Commit failed after {} attempts: {err}", self.sent),
                        },
                    ))
                } else if !self.window.another_fits() {
                    tracing::warn!(
                        commit_attempt = self.sent,
                        error_code = driver_error_code(err),
                        slowest_commit_ms = self.window.slowest().as_millis() as u64,
                        time_left_ms = self.window.time_left().map(|left| left.as_millis() as u64),
                        "transaction bundle commit outcome unknown; not retrying the commit: \
                         the Bundle's deadline leaves no time for another: {err}"
                    );
                    CommitStep::Stop(BundleAttemptError::Failed(
                        TransactionError::CommitOutcomeUnknown {
                            reason: format!(
                                "Commit failed after {} attempts, with no time left for another \
                                 before the deadline: {err}",
                                self.sent
                            ),
                        },
                    ))
                } else {
                    tracing::warn!(
                        commit_attempt = self.sent,
                        error_code = driver_error_code(err),
                        "transaction bundle commit outcome unknown; retrying the commit: {err}"
                    );
                    self.sent += 1;
                    CommitStep::RetryCommit
                }
            }
            CommitFailure::StillUnknown => CommitStep::Stop(BundleAttemptError::Failed(
                TransactionError::CommitOutcomeUnknown {
                    reason: format!(
                        "Commit failed after {} attempts, an earlier one with an unknown \
                         result: {err}",
                        self.sent
                    ),
                },
            )),
            CommitFailure::RolledBack => {
                CommitStep::Stop(BundleAttemptError::Failed(TransactionError::RolledBack {
                    reason: format!("Commit failed: {err}"),
                }))
            }
            CommitFailure::TooLargeForCache => CommitStep::Stop(BundleAttemptError::Failed(
                write_set_too_large_for_cache(self.entries, format!("Commit failed: {err}")),
            )),
        }
    }
}

/// Commit re-sends a single-resource write makes on top of its first commit
/// while the commit's outcome is unknown (#2270): the Bundle path's budget
/// ([`BUNDLE_COMMIT_RETRIES`]). Only the commit is re-sent; the write's
/// operations are never run again, because they may already be applied.
const SINGLE_WRITE_COMMIT_RETRIES: u32 = BUNDLE_COMMIT_RETRIES;

/// What to do after a single-resource write's commit failed (#2270).
#[derive(Debug, PartialEq, Eq)]
enum SingleWriteCommitStep {
    /// The outcome is unknown and the budget is not spent: send the commit
    /// again. The write's operations are not re-run.
    Resend,
    /// The failure says the commit applied nothing: hand the driver error back
    /// to the write's own classification (a replay, a conflict, `Unavailable`).
    NotApplied,
    /// The commit may have applied and cannot be confirmed. The write is neither
    /// replayed nor reported as failed.
    OutcomeUnknown {
        /// Raw driver detail. Log-only.
        reason: String,
    },
}

/// One single-resource write's commit and its commit-only re-sends (#2270). The
/// decision is [`classify_commit_failure`], shared with the Bundle path's
/// [`CommitAttempts`]; this type only counts commits and has no Bundle
/// vocabulary (entries, a "transaction bundle" log line).
struct SingleWriteCommitAttempts {
    /// Commits sent so far, the one that just failed included.
    sent: u32,
    /// True once any commit failed with an unknown result.
    outcome_unknown: bool,
    /// How long the commits took and how much time is left, so that a re-send
    /// that would crowd out the settling read is not sent (#2320).
    window: ResendWindow,
}

impl SingleWriteCommitAttempts {
    fn new() -> Self {
        Self {
            sent: 1,
            outcome_unknown: false,
            window: ResendWindow::unbounded(),
        }
    }

    /// Stops the commit re-sends at the deadline `window` carries (#2320).
    fn with_resend_window(mut self, window: ResendWindow) -> Self {
        self.window = window;
        self
    }

    /// Records how long the commit just sent took.
    fn record_commit(&mut self, took: std::time::Duration) {
        self.window.record_commit(took);
    }

    /// Decides what follows `err`, the failure of the commit of `what` just
    /// sent.
    ///
    /// The commit is re-sent while its outcome is unknown, up to
    /// [`SINGLE_WRITE_COMMIT_RETRIES`] times, and only while a re-send and the
    /// settling read that follows the re-sends can end before the write's
    /// deadline (#2320): another commit as slow as the slowest so far, plus the
    /// read's bound, must fit in the time left, or the answer is
    /// [`SingleWriteCommitStep::OutcomeUnknown`] with the attempts made. Once any
    /// commit has had an unknown result the answer can only be a re-sent commit
    /// or [`SingleWriteCommitStep::OutcomeUnknown`]: never a replay of the
    /// write, and never a verdict that nothing was applied, which an earlier
    /// commit may contradict.
    fn after_failure(&mut self, what: &str, err: &MongoError) -> SingleWriteCommitStep {
        match classify_commit_failure(err, self.outcome_unknown) {
            CommitFailure::UnknownResult => {
                self.outcome_unknown = true;
                if self.sent > SINGLE_WRITE_COMMIT_RETRIES {
                    SingleWriteCommitStep::OutcomeUnknown {
                        reason: format!(
                            "The {what} commit failed after {} attempts: {err}",
                            self.sent
                        ),
                    }
                } else if !self.window.another_fits() {
                    tracing::warn!(
                        commit_attempt = self.sent,
                        error_code = driver_error_code(err),
                        slowest_commit_ms = self.window.slowest().as_millis() as u64,
                        time_left_ms = self.window.time_left().map(|left| left.as_millis() as u64),
                        "mongodb {what} commit outcome unknown; not re-sending the commit: \
                         the write's deadline leaves no time for another: {err}"
                    );
                    SingleWriteCommitStep::OutcomeUnknown {
                        reason: format!(
                            "The {what} commit failed after {} attempts, with no time left for \
                             another before the deadline: {err}",
                            self.sent
                        ),
                    }
                } else {
                    tracing::warn!(
                        commit_attempt = self.sent,
                        error_code = driver_error_code(err),
                        "mongodb {what} commit outcome unknown; re-sending the commit: {err}"
                    );
                    self.sent += 1;
                    SingleWriteCommitStep::Resend
                }
            }
            CommitFailure::StillUnknown => SingleWriteCommitStep::OutcomeUnknown {
                reason: format!(
                    "The {what} commit failed after {} attempts, an earlier one with an unknown \
                     result: {err}",
                    self.sent
                ),
            },
            // These verdicts occur only while no earlier commit was unknown
            // ([`classify_commit_signals`]); the first commit's failure is
            // classified by the write's own rules, as before (#2270).
            CommitFailure::TransientAbort
            | CommitFailure::RolledBack
            | CommitFailure::TooLargeForCache => SingleWriteCommitStep::NotApplied,
        }
    }
}

/// Why a single-resource write's commit did not succeed (#2270).
enum SingleWriteCommitError {
    /// The failure applied nothing; the driver error is intact for the write's
    /// own classification.
    NotApplied(MongoError),
    /// The commit may have applied and could not be confirmed after its
    /// re-sends: a [`TransactionError::CommitOutcomeUnknown`], already in its
    /// final form. It carries no driver error, so [`replay_aborted_writes`]
    /// cannot run the write again.
    OutcomeUnknown(StorageError),
}

pub(super) fn ensure_resource_identity(resource_type: &str, id: &str, resource: &mut Value) {
    if let Some(obj) = resource.as_object_mut() {
        obj.insert(
            "resourceType".to_string(),
            Value::String(resource_type.to_string()),
        );
        obj.insert("id".to_string(), Value::String(id.to_string()));
    }
}

pub(super) fn value_to_document(value: &Value) -> StorageResult<Document> {
    let bson = bson::to_bson(value)
        .map_err(|e| serialization_error(format!("Failed to serialize resource: {}", e)))?;
    match bson {
        Bson::Document(doc) => Ok(doc),
        _ => Err(serialization_error(
            "Resource payload must serialize to a BSON document".to_string(),
        )),
    }
}

pub(super) fn document_to_value(doc: &Document) -> StorageResult<Value> {
    bson::from_bson::<Value>(Bson::Document(doc.clone()))
        .map_err(|e| serialization_error(format!("Failed to deserialize resource: {}", e)))
}

pub(super) fn bson_to_chrono(dt: &BsonDateTime) -> DateTime<Utc> {
    DateTime::<Utc>::from_timestamp_millis(dt.timestamp_millis()).unwrap_or_else(Utc::now)
}

pub(super) fn chrono_to_bson(dt: DateTime<Utc>) -> BsonDateTime {
    BsonDateTime::from_millis(dt.timestamp_millis())
}

/// The instant a stored date is indexed at, or `None` when it cannot be read
/// and the caller should skip the index entry.
///
/// The value is read with the search side's own `FhirDateValue` first, so
/// whatever that grammar accepts is indexed at exactly the first instant of the
/// range a search for the same text covers. That is what indexes a stored
/// `…T09:20` — minutes without seconds, which RFC 3339 does not allow and which
/// used to be skipped here although `date=…T09:20` is a valid search (#1315) —
/// and what puts a `:60` leap second on the next second, where the search side
/// looks for it.
///
/// Only the text as stored counts: the search-side repairs (trimming, and a
/// space read as a form-decoded `+`) do not apply to a resource, where a space
/// is simply not part of a date. Anything the strict grammar does not take
/// verbatim falls through to the lenient reading below, which is unchanged.
fn normalize_date_for_mongo(value: &str) -> Option<DateTime<Utc>> {
    if let Ok(parsed) = crate::search::FhirDateValue::parse(value) {
        if parsed.canonical() == value {
            return Some(parsed.start);
        }
    }
    normalize_date_for_mongo_lenient(value)
}

/// The reading [`normalize_date_for_mongo`] falls back to: complete the value
/// and take whatever chrono's RFC 3339 parser makes of it. Wider than the FHIR
/// grammar on purpose — it is what keeps an out-of-grammar value (`+14:30`, an
/// instant past the year 9999) indexed rather than dropped.
fn normalize_date_for_mongo_lenient(value: &str) -> Option<DateTime<Utc>> {
    let normalized = if value.contains('T') {
        if value.contains('Z') || value.contains('+') || value.matches('-').count() > 2 {
            value.to_string()
        } else {
            format!("{}+00:00", value)
        }
    } else if value.len() == 10 {
        format!("{}T00:00:00+00:00", value)
    } else if value.len() == 7 {
        format!("{}-01T00:00:00+00:00", value)
    } else if value.len() == 4 {
        format!("{}-01-01T00:00:00+00:00", value)
    } else {
        value.to_string()
    };

    DateTime::parse_from_rfc3339(&normalized)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

pub(super) fn next_version(version: &str) -> StorageResult<String> {
    let parsed = version
        .parse::<u64>()
        .map_err(|e| serialization_error(format!("Invalid version value '{}': {}", version, e)))?;
    Ok((parsed + 1).to_string())
}

fn extract_deleted_at(doc: &Document) -> Option<DateTime<Utc>> {
    match doc.get("deleted_at") {
        Some(Bson::DateTime(dt)) => Some(bson_to_chrono(dt)),
        _ => None,
    }
}

pub(super) fn extract_created_at(doc: &Document, fallback: DateTime<Utc>) -> DateTime<Utc> {
    doc.get_datetime("created_at")
        .map(bson_to_chrono)
        .unwrap_or(fallback)
}

fn extract_last_updated(doc: &Document, fallback: DateTime<Utc>) -> DateTime<Utc> {
    doc.get_datetime("last_updated")
        .map(bson_to_chrono)
        .unwrap_or(fallback)
}

pub(super) fn extract_fhir_version(doc: &Document, fallback: FhirVersion) -> FhirVersion {
    doc.get_str("fhir_version")
        .ok()
        .and_then(FhirVersion::from_storage)
        .unwrap_or(fallback)
}

fn parse_version_id(version_id: &str) -> i64 {
    version_id.parse::<i64>().unwrap_or(0)
}

/// The sort key of a version in instance history (#2392): its number
/// ([`parse_version_id`], so a non-numeric id counts as 0, and `07` and `7` are
/// both 7), then the stored id. A page lists versions by this key descending,
/// newest first, and starts strictly below its cursor's key. Distinct ids have
/// distinct keys, so the order is total and a walk visits every version once.
/// It is `list_versions`' order reversed. Canonical ids, the only ones HFS
/// writes, have distinct numbers, so for them it is the number order alone.
fn instance_history_key(version_id: &str) -> (i64, &str) {
    (parse_version_id(version_id), version_id)
}

fn history_method_for(version_id: &str, is_deleted: bool) -> HistoryMethod {
    if is_deleted {
        HistoryMethod::Delete
    } else if version_id == "1" {
        HistoryMethod::Post
    } else {
        HistoryMethod::Put
    }
}

fn apply_history_params_filter(filter: &mut Document, params: &HistoryParams) {
    if !params.include_deleted {
        filter.insert("is_deleted", false);
    }

    let mut last_updated = Document::new();
    if let Some(since) = params.since {
        last_updated.insert("$gte", chrono_to_bson(since));
    }
    if let Some(before) = params.before {
        last_updated.insert("$lt", chrono_to_bson(before));
    }

    if !last_updated.is_empty() {
        filter.insert("last_updated", Bson::Document(last_updated));
    }
}

async fn collect_documents(mut cursor: Cursor<Document>) -> StorageResult<Vec<Document>> {
    let mut docs = Vec::new();
    while cursor
        .advance()
        .await
        .or_query_error("Failed to advance MongoDB cursor")?
    {
        let doc = cursor.deserialize_current().map_err(|e| {
            internal_error(format!("Failed to deserialize MongoDB document: {}", e))
        })?;
        docs.push(doc);
    }
    Ok(docs)
}

pub(super) async fn collect_session_documents(
    mut cursor: SessionCursor<Document>,
    session: &mut ClientSession,
) -> StorageResult<Vec<Document>> {
    let mut docs = Vec::new();
    while cursor
        .advance(session)
        .await
        .map_err(|e| internal_driver_error("Failed to advance MongoDB session cursor", e))?
    {
        let doc = cursor.deserialize_current().map_err(|e| {
            internal_error(format!(
                "Failed to deserialize MongoDB session document: {}",
                e
            ))
        })?;
        docs.push(doc);
    }
    Ok(docs)
}

/// The version id an instance-history cursor points at (#2392). `None` without a
/// cursor (or with offset pagination) means the first page. A cursor must be one
/// `history_instance` issued: exactly `[String(version_id)]`, with `id` as its
/// `resource_id`. Any other shape, or another instance's cursor, is
/// `InvalidCursor` (a `400`), as on PostgreSQL and SQLite (#2402), never page 1
/// again. Unlike there, every string is a position: raw rows can hold ids that
/// are not canonical numbers (`07`, `c`), and [`instance_history_key`] orders
/// every string. The cursor's direction is not read.
fn instance_history_cursor_version<'a>(
    params: &'a HistoryParams,
    id: &str,
) -> StorageResult<Option<&'a str>> {
    let Some(cursor) = params.pagination.cursor_value() else {
        return Ok(None);
    };
    match cursor.sort_values() {
        [CursorValue::String(version_id)] if cursor.resource_id() == id => {
            Ok(Some(version_id.as_str()))
        }
        _ => Err(StorageError::Search(SearchError::InvalidCursor {
            cursor: cursor.encode(),
        })),
    }
}

fn parse_cursor_timestamp(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

fn parse_type_history_cursor(params: &HistoryParams) -> Option<(DateTime<Utc>, String)> {
    let cursor = params.pagination.cursor_value()?;
    let sort_values = cursor.sort_values();
    if sort_values.len() < 2 {
        return None;
    }

    let timestamp = match sort_values.first()? {
        CursorValue::String(value) => parse_cursor_timestamp(value)?,
        _ => return None,
    };

    let id = match sort_values.get(1)? {
        CursorValue::String(value) => value.clone(),
        _ => return None,
    };

    Some((timestamp, id))
}

fn parse_system_history_cursor(params: &HistoryParams) -> Option<(DateTime<Utc>, String, String)> {
    let cursor = params.pagination.cursor_value()?;
    let sort_values = cursor.sort_values();
    if sort_values.len() < 3 {
        return None;
    }

    let timestamp = match sort_values.first()? {
        CursorValue::String(value) => parse_cursor_timestamp(value)?,
        _ => return None,
    };

    let resource_type = match sort_values.get(1)? {
        CursorValue::String(value) => value.clone(),
        _ => return None,
    };

    let id = match sort_values.get(2)? {
        CursorValue::String(value) => value.clone(),
        _ => return None,
    };

    Some((timestamp, resource_type, id))
}

/// Server-side keyset predicate for a `history_type` cursor page: matches the
/// same `last_updated < ts OR (last_updated == ts AND id < cursor_id)` shape
/// already used by the Rust-side comparison here and by the SQLite/Postgres
/// backends, but as a MongoDB `$or` so the index — not a full scan — can
/// serve it. `None` when there is no cursor (first page), an absent/malformed
/// cursor, or offset-mode pagination — in every such case the caller adds no
/// `$or` and the query is simply the first page.
fn type_history_cursor_or(params: &HistoryParams) -> Option<Vec<Document>> {
    let (ts, id) = parse_type_history_cursor(params)?;
    let bson_ts = chrono_to_bson(ts);
    Some(vec![
        doc! { "last_updated": { "$lt": bson_ts } },
        doc! { "last_updated": bson_ts, "id": { "$lt": id } },
    ])
}

/// Same as [`type_history_cursor_or`] but for `history_system`'s 3-key sort
/// (`last_updated`, `resource_type`, `id`).
fn system_history_cursor_or(params: &HistoryParams) -> Option<Vec<Document>> {
    let (ts, resource_type, id) = parse_system_history_cursor(params)?;
    let bson_ts = chrono_to_bson(ts);
    Some(vec![
        doc! { "last_updated": { "$lt": bson_ts } },
        doc! { "last_updated": bson_ts, "resource_type": { "$lt": &resource_type } },
        doc! {
            "last_updated": bson_ts,
            "resource_type": &resource_type,
            "id": { "$lt": id },
        },
    ])
}

/// Sort matching `idx_history_type_updated`'s key order after its two
/// equality-filtered prefix fields (`tenant_id`, `resource_type`).
fn type_history_sort() -> Document {
    doc! { "last_updated": -1_i32, "id": -1_i32 }
}

/// Sort matching `idx_history_system_updated`'s key order after its
/// equality-filtered prefix field (`tenant_id`).
fn system_history_sort() -> Document {
    doc! { "last_updated": -1_i32, "resource_type": -1_i32, "id": -1_i32 }
}

/// Documents to fetch for a history page: `count + 1` so the caller can
/// detect `has_next` by truncating back to `count`. Never 0 — MongoDB reads
/// `limit(0)` as "unlimited", which would silently undo the bound.
fn history_fetch_limit(count: u32) -> i64 {
    i64::from(count.saturating_add(1))
}

/// Most versions one document fetch of an instance-history page names in its
/// `version_id: { $in: [...] }` list (#2375). It bounds the size of one command
/// and the server work of one fetch. It is above REST's default largest page
/// (`HFS_MAX_PAGE_SIZE` defaults to 1,000) plus one, so with the default the
/// first fetch of a REST page is never split. A larger configured page size is
/// fetched in batches of at most this many versions and returns the same page.
const INSTANCE_HISTORY_MAX_BATCH: usize = 1_024;

/// Projection of the version-id read of instance history (#2375): `_id` is
/// dropped and only `version_id` is asked for, so the read is covered by
/// `idx_history_identity` (`{ tenant_id, resource_type, id, version_id }`) and
/// examines no document.
fn instance_history_version_projection() -> Document {
    doc! { "_id": 0, "version_id": 1 }
}

/// The versions an instance-history page can come from, newest first (#2375,
/// #2392): each stored `version_id` with its number (`parse_version_id`, so a
/// non-numeric id counts as 0), the ones strictly below the cursor's key, ordered
/// by [`instance_history_key`] descending (the page order) and without duplicate
/// ids. The key depends only on the version id, so applying the cursor to the ids
/// is the same as applying it to the rows.
fn instance_history_candidates(
    version_ids: Vec<String>,
    cursor_version: Option<&str>,
) -> Vec<(i64, String)> {
    let mut candidates: Vec<(i64, String)> = version_ids
        .into_iter()
        .map(|version_id| (parse_version_id(&version_id), version_id))
        .collect();
    if let Some(cursor_version) = cursor_version {
        let boundary = instance_history_key(cursor_version);
        candidates.retain(|(number, version_id)| (*number, version_id.as_str()) < boundary);
    }
    candidates.sort_by(|a, b| (b.0, b.1.as_str()).cmp(&(a.0, a.1.as_str())));
    candidates.dedup_by(|a, b| a.1 == b.1);
    candidates
}

/// End (exclusive) of the batch of about `len` candidates that starts at `start`
/// (#2375). A run of candidates with the same number is never split. Since #2392
/// the candidates are already in the page order (number, then id), so any prefix
/// would do; the run is still taken whole, so #2392 leaves the batching
/// unchanged. Only non-canonical ids (`07` and `7`, or any non-numeric id) share
/// a number.
fn instance_history_batch_end(candidates: &[(i64, String)], start: usize, len: usize) -> usize {
    let mut end = start.saturating_add(len.max(1)).min(candidates.len());
    while end > start && end < candidates.len() && candidates[end].0 == candidates[end - 1].0 {
        end += 1;
    }
    end
}

/// Size of the next batch of candidates to fetch (#2375): `needed` more rows are
/// wanted, and the last batch of `last_len` candidates matched `last_matched`
/// of them. A batch that matched nothing doubles, so a filter that drops a long
/// run (a `before` window at the old end) costs a logarithmic number of fetches;
/// otherwise the batch is sized by the match rate, so a few deleted versions
/// cost a few more documents, not another page. Never below `needed`, never
/// above [`INSTANCE_HISTORY_MAX_BATCH`], never 0.
fn next_instance_history_batch(needed: usize, last_len: usize, last_matched: usize) -> usize {
    let grown = if last_matched == 0 {
        last_len.saturating_mul(2)
    } else {
        needed.saturating_mul(last_len).div_ceil(last_matched)
    };
    grown.max(needed).clamp(1, INSTANCE_HISTORY_MAX_BATCH)
}

/// The filter of one document fetch of an instance-history page (#2375): the
/// resource's identity, the batch's version ids and the history filters
/// (`include_deleted`, `since`, `before`) exactly as `apply_history_params_filter`
/// builds them.
fn instance_history_batch_filter(
    identity: &Document,
    batch: &[(i64, String)],
    params: &HistoryParams,
) -> Document {
    let mut filter = identity.clone();
    let version_ids: Vec<&str> = batch
        .iter()
        .map(|(_, version_id)| version_id.as_str())
        .collect();
    filter.insert("version_id", doc! { "$in": version_ids });
    apply_history_params_filter(&mut filter, params);
    filter
}

/// The order of an instance-history page (#2375, #2392): [`instance_history_key`]
/// descending, the same as the candidates and the cursor boundary. Before #2392 a
/// tie on the number was broken by `last_updated`. `idx_history_identity` is
/// unique, so no two rows of a resource share a key.
fn sort_instance_history_rows(rows: &mut [ParsedHistoryRow]) {
    rows.sort_by(|a, b| {
        instance_history_key(&b.version_id).cmp(&instance_history_key(&a.version_id))
    });
}

#[derive(Debug, Clone)]
struct ParsedHistoryRow {
    resource_type: String,
    id: String,
    version_id: String,
    content: Value,
    last_updated: DateTime<Utc>,
    is_deleted: bool,
    deleted_at: Option<DateTime<Utc>>,
    fhir_version: FhirVersion,
}

impl ParsedHistoryRow {
    fn into_stored_resource(self, tenant: &TenantContext) -> StoredResource {
        StoredResource::from_storage(
            &self.resource_type,
            &self.id,
            &self.version_id,
            tenant.tenant_id().clone(),
            self.content,
            self.last_updated,
            self.last_updated,
            self.deleted_at,
            self.fhir_version,
        )
    }

    fn into_history_entry(self, tenant: &TenantContext) -> HistoryEntry {
        let method = history_method_for(&self.version_id, self.is_deleted);
        let timestamp = self.last_updated;
        let resource = self.into_stored_resource(tenant);

        HistoryEntry {
            resource,
            method,
            timestamp,
        }
    }
}

fn parse_history_row(
    doc: &Document,
    fallback_resource_type: Option<&str>,
    fallback_id: Option<&str>,
) -> StorageResult<ParsedHistoryRow> {
    let resource_type = doc
        .get_str("resource_type")
        .ok()
        .map(str::to_string)
        .or_else(|| fallback_resource_type.map(str::to_string))
        .ok_or_else(|| internal_error("Missing resource_type in history document".to_string()))?;

    let id = doc
        .get_str("id")
        .ok()
        .map(str::to_string)
        .or_else(|| fallback_id.map(str::to_string))
        .ok_or_else(|| internal_error("Missing id in history document".to_string()))?;

    let version_id = doc
        .get_str("version_id")
        .map_err(|e| internal_error(format!("Missing history version_id: {}", e)))?
        .to_string();

    let payload = doc
        .get_document("data")
        .map_err(|e| internal_error(format!("Missing history payload: {}", e)))?;
    let content = document_to_value(payload)?;

    let now = Utc::now();
    let last_updated = extract_last_updated(doc, now);
    let is_deleted = doc.get_bool("is_deleted").unwrap_or(false);
    let deleted_at = extract_deleted_at(doc).or(if is_deleted { Some(last_updated) } else { None });
    let fhir_version = extract_fhir_version(doc, FhirVersion::default_enabled());

    Ok(ParsedHistoryRow {
        resource_type,
        id,
        version_id,
        content,
        last_updated,
        is_deleted,
        deleted_at,
        fhir_version,
    })
}

pub(super) fn document_to_stored_resource(
    doc: &Document,
    tenant: &TenantContext,
    fallback_resource_type: &str,
) -> StorageResult<StoredResource> {
    let resource_type = doc
        .get_str("resource_type")
        .ok()
        .unwrap_or(fallback_resource_type)
        .to_string();

    let id = doc
        .get_str("id")
        .map_err(|e| internal_error(format!("Missing resource id in MongoDB document: {}", e)))?
        .to_string();

    let version_id = doc
        .get_str("version_id")
        .map_err(|e| internal_error(format!("Missing version_id in MongoDB document: {}", e)))?
        .to_string();

    let payload = doc.get_document("data").map_err(|e| {
        internal_error(format!(
            "Missing resource payload in MongoDB document: {}",
            e
        ))
    })?;
    let content = document_to_value(payload)?;

    let now = Utc::now();
    let created_at = extract_created_at(doc, now);
    let last_updated = extract_last_updated(doc, now);
    let deleted_at = extract_deleted_at(doc);
    let fhir_version = extract_fhir_version(doc, FhirVersion::default_enabled());

    Ok(StoredResource::from_storage(
        resource_type,
        id,
        version_id,
        tenant.tenant_id().clone(),
        content,
        created_at,
        last_updated,
        deleted_at,
        fhir_version,
    ))
}

/// The in-process SQL-on-FHIR runner's view of the `resources` collection:
/// every live resource of one type for a tenant, as FHIR JSON with the
/// server's `meta.versionId`/`meta.lastUpdated` merged in (a `since` filter
/// reads the latter). Backs the compartment-filter fallback in
/// [`MongoBackend::sof_runner`](crate::core::ResourceStorage::sof_runner).
struct MongoResourceScan {
    client: std::sync::Arc<tokio::sync::OnceCell<mongodb::Client>>,
    config: super::backend::MongoBackendConfig,
    /// The backend's topology-event handler, registered if this scan builds the
    /// shared client (#2411).
    topology_events: mongodb::event::EventHandler<mongodb::event::sdam::SdamEvent>,
}

#[async_trait]
impl crate::sof::in_process::ResourceScan for MongoResourceScan {
    async fn scan_resources(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
    ) -> Result<crate::sof::in_process::ResourceStream, crate::core::sof_runner::SofError> {
        self.scan_resources_of_version(tenant, resource_type, None)
            .await
    }

    async fn read_resources(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        ids: &[String],
    ) -> Result<Vec<Value>, crate::core::sof_runner::SofError> {
        self.read_resources_of_version(tenant, resource_type, ids, None)
            .await
    }

    async fn scan_resources_of_version(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        version: Option<FhirVersion>,
    ) -> Result<crate::sof::in_process::ResourceStream, crate::core::sof_runner::SofError> {
        use crate::core::sof_runner::SofError;
        use futures::stream;

        let client = self
            .client
            .get_or_try_init(|| {
                super::backend::connect_client(&self.config, Some(self.topology_events.clone()))
            })
            .await
            .map_err(|e| SofError::Storage(e.to_string()))?;

        let mut filter = doc! {
            "tenant_id": tenant.tenant_id().as_str(),
            "resource_type": resource_type,
            "is_deleted": false,
        };
        // A version-restricted run (#2254) scans only resources stored under
        // that version.
        if let Some(version) = version {
            filter.insert("fhir_version", version.as_mime_param());
        }
        let cursor = client
            .database(&self.config.database_name)
            .collection::<Document>(MongoBackend::RESOURCES_COLLECTION)
            .find(filter)
            .batch_size(self.config.sof_cursor_batch_size)
            .await
            .map_err(|e| SofError::Storage(e.to_string()))?;

        let tenant_owned = tenant.clone();
        let resource_type = resource_type.to_string();

        let scan_stream = stream::try_unfold(cursor, move |mut cursor| {
            let tenant_owned = tenant_owned.clone();
            let resource_type = resource_type.clone();
            async move {
                match cursor.advance().await {
                    Err(e) => Err(SofError::Storage(e.to_string())),
                    Ok(false) => Ok(None),
                    Ok(true) => {
                        let doc = cursor
                            .deserialize_current()
                            .map_err(|e| SofError::Storage(e.to_string()))?;
                        let value =
                            document_to_stored_resource(&doc, &tenant_owned, &resource_type)
                                .map(StoredResource::into_content_with_meta)
                                .map_err(|e| SofError::Storage(e.to_string()))?;
                        Ok(Some((value, cursor)))
                    }
                }
            }
        });

        Ok(Box::pin(scan_stream))
    }

    async fn read_resources_of_version(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        ids: &[String],
        version: Option<FhirVersion>,
    ) -> Result<Vec<Value>, crate::core::sof_runner::SofError> {
        self.read_resources_of_version_budgeted(tenant, resource_type, ids, version, None)
            .await
    }

    async fn read_resources_of_version_budgeted(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        ids: &[String],
        version: Option<FhirVersion>,
        budget: Option<std::time::Duration>,
    ) -> Result<Vec<Value>, crate::core::sof_runner::SofError> {
        use crate::core::sof_runner::SofError;
        use crate::sof::mongodb::{is_mongo_timeout_error, remaining_mongo_budget};

        if ids.is_empty() {
            return Ok(Vec::new());
        }

        let deadline = budget.map(|b| std::time::Instant::now() + b);
        let client = self
            .client
            .get_or_try_init(|| {
                super::backend::connect_client(&self.config, Some(self.topology_events.clone()))
            })
            .await
            .map_err(|e| SofError::Storage(e.to_string()))?;

        // One `find` over the same `(tenant_id, resource_type, id)` index the
        // single-resource read uses; soft-deleted ids drop out with the filter.
        let mut filter = doc! {
            "tenant_id": tenant.tenant_id().as_str(),
            "resource_type": resource_type,
            "is_deleted": false,
            "id": { "$in": ids },
        };
        // An id stored under another version (#2254) is omitted like an
        // absent one.
        if let Some(version) = version {
            filter.insert("fhir_version", version.as_mime_param());
        }
        let collection = client
            .database(&self.config.database_name)
            .collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        let mut find_op = collection.find(filter);
        if let Some(rem) = remaining_mongo_budget(deadline, "read_resources")? {
            find_op = find_op.max_time(rem);
        }
        let mut cursor = find_op.await.map_err(|e| {
            if is_mongo_timeout_error(&e) {
                SofError::Timeout(format!("read_resources: {e}"))
            } else {
                SofError::Storage(e.to_string())
            }
        })?;

        let mut out = Vec::with_capacity(ids.len());
        while cursor.advance().await.map_err(|e| {
            if is_mongo_timeout_error(&e) {
                SofError::Timeout(format!("read_resources cursor: {e}"))
            } else {
                SofError::Storage(e.to_string())
            }
        })? {
            let doc = cursor
                .deserialize_current()
                .map_err(|e| SofError::Storage(e.to_string()))?;
            let value = document_to_stored_resource(&doc, tenant, resource_type)
                .map(StoredResource::into_content_with_meta)
                .map_err(|e| SofError::Storage(e.to_string()))?;
            out.push(value);
        }
        Ok(out)
    }

    fn supports_slices(&self) -> bool {
        true
    }

    async fn page_bound(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        after: &str,
        max: usize,
        budget: Option<std::time::Duration>,
    ) -> Result<crate::core::sof_runner::PageBound, crate::core::sof_runner::SofError> {
        use crate::core::sof_runner::SofError;
        use crate::sof::mongodb::mongo_peek_page_bound;

        let client = self
            .client
            .get_or_try_init(|| {
                super::backend::connect_client(&self.config, Some(self.topology_events.clone()))
            })
            .await
            .map_err(|e| SofError::Storage(e.to_string()))?;
        let collection = client
            .database(&self.config.database_name)
            .collection::<Document>(MongoBackend::RESOURCES_COLLECTION);

        mongo_peek_page_bound(
            &collection,
            tenant,
            resource_type,
            after,
            max,
            budget,
            self.config.search_offloaded,
        )
        .await
    }

    async fn scan_range(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        version: Option<FhirVersion>,
        after: &str,
        through: &str,
        budget: Option<std::time::Duration>,
    ) -> Result<crate::sof::in_process::ResourceStream, crate::core::sof_runner::SofError> {
        use crate::core::sof_runner::SofError;
        use crate::sof::mongodb::{
            initial_slice_hint, is_mongo_hint_rejected, is_mongo_timeout_error,
            remaining_mongo_budget,
        };
        use futures::stream;
        use mongodb::options::Hint;

        if after == through || through.is_empty() {
            return Ok(Box::pin(stream::empty()));
        }

        let deadline = budget.map(|b| std::time::Instant::now() + b);
        let client = self
            .client
            .get_or_try_init(|| {
                super::backend::connect_client(&self.config, Some(self.topology_events.clone()))
            })
            .await
            .map_err(|e| SofError::Storage(e.to_string()))?;
        let collection = client
            .database(&self.config.database_name)
            .collection::<Document>(MongoBackend::RESOURCES_COLLECTION);

        let id_bounds = if after.is_empty() {
            doc! { "$lte": through }
        } else {
            doc! { "$gt": after, "$lte": through }
        };
        let mut filter = doc! {
            "tenant_id": tenant.tenant_id().as_str(),
            "resource_type": resource_type,
            "is_deleted": false,
            "id": id_bounds,
        };
        if let Some(version) = version {
            filter.insert("fhir_version", version.as_mime_param());
        }

        let mut hint_name = initial_slice_hint(self.config.search_offloaded);
        let cursor = loop {
            let mut op = collection
                .find(filter.clone())
                .sort(doc! { "id": 1 })
                .batch_size(self.config.sof_cursor_batch_size)
                .hint(Hint::Name(hint_name.to_owned()));
            if let Some(rem) = remaining_mongo_budget(deadline, "scan_range")? {
                op = op.max_time(rem);
            }
            match op.await {
                Ok(c) => break c,
                Err(e)
                    if hint_name == super::schema::RESOURCES_LIVENESS_INDEX
                        && is_mongo_hint_rejected(&e) =>
                {
                    tracing::warn!(
                        error = %e,
                        hint = hint_name,
                        fallback = RESOURCES_IDENTITY_INDEX,
                        "Liveness index missing for scan_range; falling back to identity index"
                    );
                    hint_name = RESOURCES_IDENTITY_INDEX;
                }
                Err(e) if is_mongo_timeout_error(&e) => {
                    return Err(SofError::Timeout(format!("scan_range: {e}")));
                }
                Err(e) => return Err(SofError::Storage(e.to_string())),
            }
        };

        let tenant_owned = tenant.clone();
        let resource_type = resource_type.to_string();

        let scan_stream = stream::try_unfold(cursor, move |mut cursor| {
            let tenant_owned = tenant_owned.clone();
            let resource_type = resource_type.clone();
            async move {
                match cursor.advance().await {
                    Err(e) if is_mongo_timeout_error(&e) => {
                        Err(SofError::Timeout(format!("scan_range cursor: {e}")))
                    }
                    Err(e) => Err(SofError::Storage(e.to_string())),
                    Ok(false) => Ok(None),
                    Ok(true) => {
                        let doc = cursor
                            .deserialize_current()
                            .map_err(|e| SofError::Storage(e.to_string()))?;
                        let value =
                            document_to_stored_resource(&doc, &tenant_owned, &resource_type)
                                .map(StoredResource::into_content_with_meta)
                                .map_err(|e| SofError::Storage(e.to_string()))?;
                        Ok(Some((value, cursor)))
                    }
                }
            }
        });

        Ok(Box::pin(scan_stream))
    }
}

/// What a successful `hello` says about the deployment a write is going to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WriteTopology {
    /// A replica-set member (`setName`) or a mongos (`msg: "isdbgrid"`):
    /// single-resource writes run in a transaction.
    Transactional,
    /// Neither: a standalone mongod, which has no multi-document
    /// transactions.
    Standalone,
}

/// Reads the deployment kind from a `hello` reply.
///
/// A failed `hello` has no reply, so it never reaches this function and is
/// never read as [`WriteTopology::Standalone`] (#2258).
fn write_topology_from_hello(hello: &Document) -> WriteTopology {
    if hello.contains_key("setName") || hello.get_str("msg").is_ok_and(|m| m == "isdbgrid") {
        WriteTopology::Transactional
    } else {
        WriteTopology::Standalone
    }
}

/// Starts the transaction a transaction Bundle runs in.
///
/// The session comes first, as on the single-resource path
/// ([`MongoBackend::begin_single_write_session`]). The topology check (`hello`)
/// is asked only while `backend` holds no transactional answer (#2308): a
/// standalone answer is refused here with
/// [`TransactionError::UnsupportedIsolationLevel`] and not recorded, so the next
/// Bundle asks again, and a transactional one is recorded through
/// [`MongoBackend::note_write_topology`], where the writes after it find it. A
/// transaction that cannot start forgets the kept answer.
///
/// A failed step is classified as the single-resource setup is
/// ([`bundle_setup_error`], #2410): [`TransactionError::Transient`] (`503` with
/// `Retry-After`) for a transient failure or a failed server selection,
/// [`TransactionError::Timeout`] (`504`) for a server deadline and
/// [`TransactionError::RolledBack`] (`500`) otherwise, and none sends driver
/// text. Unlike the single-resource check, the `hello` is not retried. A failed
/// `hello` records and forgets nothing: it runs only while no answer is kept.
/// `start_session` sends no command and cannot fail in mongodb 3.7.
/// `start_transaction` sends none either; it fails client-side or, while the
/// driver has not yet learnt whether the deployment has transactions, at server
/// selection.
async fn begin_required_bundle_transaction_session(
    backend: &MongoBackend,
    db: &mongodb::Database,
) -> Result<ClientSession, TransactionError> {
    let started = std::time::Instant::now();
    let mut session = db.client().start_session().await.map_err(|e| {
        bundle_setup_error(
            "Failed to start a MongoDB session for the transaction bundle",
            e,
            started.elapsed(),
        )
    })?;

    if !backend.write_topology.transactional_answer_kept() {
        let hello = db.run_command(doc! { "hello": 1_i32 }).await.map_err(|e| {
            bundle_setup_error(
                "Failed to check the MongoDB topology before the transaction bundle",
                e,
                started.elapsed(),
            )
        })?;

        let supports_transactions =
            write_topology_from_hello(&hello) == WriteTopology::Transactional;

        if !supports_transactions {
            return Err(TransactionError::UnsupportedIsolationLevel {
                level: "transaction bundles for mongodb require replica-set or sharded topology"
                    .to_string(),
            });
        }
        backend.note_write_topology(WriteTopology::Transactional);
    }

    session.start_transaction().await.map_err(|e| {
        backend.write_topology.forget_transactional_answer();
        bundle_setup_error(
            "Failed to start a MongoDB transaction for the transaction bundle",
            e,
            started.elapsed(),
        )
    })?;

    Ok(session)
}

/// A failed setup step of a single-resource write (the topology check, the
/// session, the transaction) ends the write. It is never a reason to write
/// without a transaction (#2258).
///
/// It is classified like a failed read ([`read_driver_error`]): a transient
/// failure or a failed server selection is a retryable
/// [`BackendError::Unavailable`] (`503` with `Retry-After`) whose message
/// carries no driver text, a server deadline is a timeout, and the rest an
/// internal error that keeps the driver error as its source.
///
/// The error is not a transaction abort: nothing ran yet, so
/// [`replay_aborted_writes`] has nothing to replay.
///
/// A transaction Bundle's setup uses the same rules through
/// [`bundle_setup_error`] (#2410).
fn single_write_setup_error(context: &str, err: MongoError) -> StorageError {
    read_driver_error(context, err)
}

/// A failed setup step of a transaction Bundle (the session, the topology check,
/// the transaction start) is classified by the single-write rules
/// ([`single_write_setup_error`], #2410) and mapped onto [`TransactionError`]:
///
/// - [`BackendError::Unavailable`] (a transient failure or a failed server
///   selection) becomes [`TransactionError::Transient`] after one attempt (`503`
///   with `Retry-After`). `attempts` is 1, as for a Bundle whose first command
///   finds no usable server (#2308), so a fresh and a warm backend answer an
///   outage alike.
/// - A server deadline becomes [`TransactionError::Timeout`] (`504`), with
///   `timeout_ms` the time the setup ran (`elapsed`), because the server's own
///   deadline is not in the error.
/// - Anything else becomes [`TransactionError::RolledBack`] (`500`).
///
/// No answer carries driver text to a client: the `Unavailable` text is the
/// context and the generic retry sentence, a `Timeout` shows only its
/// milliseconds, and REST sends a `RolledBack` reason to the log only. Nothing
/// ran, so nothing is replayed.
fn bundle_setup_error(
    context: &str,
    err: MongoError,
    elapsed: std::time::Duration,
) -> TransactionError {
    match single_write_setup_error(context, err) {
        StorageError::Backend(BackendError::Unavailable { message, .. }) => {
            TransactionError::Transient {
                attempts: 1,
                reason: message,
            }
        }
        StorageError::Backend(BackendError::Timeout { message, .. }) => {
            let timeout_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
            tracing::warn!(
                error = %message,
                timeout_ms,
                "a transaction bundle's setup was stopped at a MongoDB server deadline; no entry ran"
            );
            TransactionError::Timeout { timeout_ms }
        }
        StorageError::Backend(BackendError::Internal { message, .. }) => {
            TransactionError::RolledBack { reason: message }
        }
        other => TransactionError::RolledBack {
            reason: other.to_string(),
        },
    }
}

/// The deployment kind a single-resource `what` (`"create"`, `"update"`, ...)
/// found out with `hello`. A failed `hello` is an error and never the
/// standalone answer (#2258).
///
/// A member started with `--replSet` that has no replica-set configuration yet
/// (not initiated, or removed from its configuration) answers
/// `isreplicaset: true` without `setName`. [`write_topology_from_hello`] reads
/// that as standalone, which is what the Bundle path keeps doing, but here it is
/// known not to be a standalone server, so the write is refused as retryable
/// instead of running without a transaction (#2258).
fn single_write_topology(
    what: &str,
    hello: Result<Document, MongoError>,
) -> StorageResult<WriteTopology> {
    match hello {
        Ok(reply) => {
            let topology = write_topology_from_hello(&reply);
            if topology == WriteTopology::Standalone
                && reply.get_bool("isreplicaset").unwrap_or(false)
            {
                return Err(StorageError::Backend(BackendError::Unavailable {
                    backend_name: "mongodb".to_string(),
                    message: format!(
                        "Failed to check the MongoDB topology before the {what}: the server is a \
                         replica-set member without a replica-set configuration yet; retry the \
                         request"
                    ),
                }));
            }
            Ok(topology)
        }
        Err(err) => Err(single_write_setup_error(
            &format!("Failed to check the MongoDB topology before the {what}"),
            err,
        )),
    }
}

/// The last [`WriteTopology`] a backend's writes saw.
///
/// A transactional answer is kept (#2308): while it is, a single-resource write
/// and a transaction Bundle skip the `hello` that would ask again
/// ([`Self::transactional_answer_kept`]), until a refused transaction, a failed
/// transaction start, a write that found no usable server or a driver topology
/// event (#2411) forgets it ([`Self::forget_transactional_answer`]). A
/// standalone answer is never kept: it is remembered only so that the fallback
/// is logged once per backend and again on each change (#2258), and a write
/// that found one asks again at its next write, so a standalone server
/// restarted as a replica set gets transactional writes at once.
///
/// The driver's topology (SDAM) events forget it as well (#2411): the backend's
/// client reports each server-description change to
/// [`super::topology_events::write_topology_event_handler`], and a server whose
/// type changes to one without transactions (`Standalone`, `RsGhost`) or to
/// `Unknown` (unreachable, or marked unusable after a network or state-change
/// error) forgets a kept answer, so the first write after a replica set comes
/// back as a standalone server asks `hello` instead of being refused. It is the
/// server's type that changes: with `directConnection` the topology type is
/// `Single` for both deployment kinds. The events arrive on the driver's own
/// task, so a write that read the kept answer before one was handled still
/// learns of the change from its refused transaction, its failed transaction
/// start or its missing server.
#[derive(Debug, Default)]
pub(super) struct WriteTopologyMemo(std::sync::atomic::AtomicU8);

impl WriteTopologyMemo {
    // 0 is "no answer yet", or a forgotten transactional one.
    const TRANSACTIONAL: u8 = 1;
    const STANDALONE: u8 = 2;

    /// Whether the last answer was transactional and has not been forgotten:
    /// the `hello` can be skipped. Never true after a standalone answer.
    pub(super) fn transactional_answer_kept(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Relaxed) == Self::TRANSACTIONAL
    }

    /// Forgets a kept transactional answer, so the next write asks `hello`
    /// again. Returns whether there was one. A standalone answer is left as it
    /// is: it was never kept.
    pub(super) fn forget_transactional_answer(&self) -> bool {
        self.0
            .compare_exchange(
                Self::TRANSACTIONAL,
                0,
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
            )
            .is_ok()
    }

    /// Stores `now` and returns the answer it replaced, `None` for the first.
    pub(super) fn record(&self, now: WriteTopology) -> Option<WriteTopology> {
        let encoded = match now {
            WriteTopology::Transactional => Self::TRANSACTIONAL,
            WriteTopology::Standalone => Self::STANDALONE,
        };
        match self.0.swap(encoded, std::sync::atomic::Ordering::Relaxed) {
            Self::TRANSACTIONAL => Some(WriteTopology::Transactional),
            Self::STANDALONE => Some(WriteTopology::Standalone),
            _ => None,
        }
    }
}

/// True when `err` is the server's `IllegalOperation` (20): what a server
/// without transactions answers to a command in one ([`ILLEGAL_OPERATION_CODE`]).
/// Matched by code alone. A false positive costs one `hello` and a retryable
/// `503` instead of a `500` (#2308).
fn refuses_transactions(err: &MongoError) -> bool {
    has_server_code(err, ILLEGAL_OPERATION_CODE)
}

/// The driver error kept by `err` when it is [`refuses_transactions`], wherever
/// the failing site kept it ([`kept_driver_error`]). A commit whose outcome is
/// unknown carries no driver error, so it is never mistaken for a refusal.
fn transactions_refused(err: &StorageError) -> Option<&MongoError> {
    kept_driver_error(err).filter(|driver| refuses_transactions(driver))
}

/// The driver error kept by `err` when it is a server-selection failure: the
/// attempt already waited the whole server-selection timeout for a usable
/// server. A commit whose result is unknown
/// ([`UNKNOWN_TRANSACTION_COMMIT_RESULT`]) is excluded, because it may have
/// applied.
///
/// A write or Bundle that finds this ends at once, whether or not it skipped the
/// check, and is answered after that one timeout: a single write is dropped with
/// its session, and a Bundle attempt is not aborted in the foreground
/// ([`abort_failed_attempt`]), since the abort would select a server again.
///
/// With a kept transactional answer this is how an outage is first seen
/// (#2308): `start_transaction` sends nothing, and the driver labels the first
/// command's selection failure `TransientTransactionError` (mongodb 3.7
/// `client/executor.rs`, `add_labels_and_update_pin`), which
/// [`replay_aborted_writes`] and the Bundle loop would run again, each replay
/// waiting out the same timeout.
fn no_usable_server(err: &StorageError) -> Option<&MongoError> {
    kept_driver_error(err).filter(|driver| {
        matches!(driver.kind.as_ref(), MongoErrorKind::ServerSelection { .. })
            && !driver.contains_label(UNKNOWN_TRANSACTION_COMMIT_RESULT)
    })
}

/// What a change of [`WriteTopology`] is worth a log line for.
#[derive(Debug, PartialEq, Eq)]
enum TopologyLog {
    /// A standalone answer after none or after a transactional one.
    WritesWithoutTransactions,
    /// A transactional answer after a standalone one.
    WritesInTransactionsAgain,
}

/// The log line owed when a write found `now` after `previous`: one on the
/// first standalone answer of a backend and one on each change, never one per
/// write. The transitions are the same as before a transactional answer was
/// kept (#2308); only a transactional answer after a transactional one no
/// longer happens, because the write skips the check.
fn topology_log(previous: Option<WriteTopology>, now: WriteTopology) -> Option<TopologyLog> {
    match (previous, now) {
        (Some(WriteTopology::Standalone), WriteTopology::Standalone) => None,
        (_, WriteTopology::Standalone) => Some(TopologyLog::WritesWithoutTransactions),
        (Some(WriteTopology::Standalone), WriteTopology::Transactional) => {
            Some(TopologyLog::WritesInTransactionsAgain)
        }
        (_, WriteTopology::Transactional) => None,
    }
}

/// The error a create, a restore, an update or a delete answers with when its
/// commit did not succeed ([`MongoBackend::commit_single_write`]); `operation`
/// names the write in the message. An update and a delete wrap it in
/// [`WriteAttemptError::Storage`], so a conflict at their commit is never taken
/// for a lost race (#2342, #2401).
fn replayed_commit_error(operation: &str, e: SingleWriteCommitError) -> StorageError {
    match e {
        // A conflict at the commit names no winner of the resource: a create
        // finds a rival by its rerun's existence check, and a restore, an
        // update and a delete already hold the resource document. So it is
        // marked and replayed, and the rerun's own check decides (#2300,
        // #2342). The mark also keeps the attempt from being aborted: the
        // driver refuses `abortTransaction` once the commit was sent
        // (`aborts_failed_write`, #2307).
        SingleWriteCommitError::NotApplied(e) => in_replayed_step(
            ReplayedStep::Commit,
            internal_driver_error(
                &format!("Failed to commit MongoDB transaction after {operation}"),
                e,
            ),
        ),
        SingleWriteCommitError::OutcomeUnknown(e) => e,
    }
}

/// Commits a single-resource write with the driver's error intact, for the
/// writes that classify a commit-time `WriteConflict`. Its caller is
/// [`MongoBackend::commit_single_write`], which settles an unknown outcome
/// with a read (#2304); the four single-resource writes map the error
/// with [`replayed_commit_error`].
///
/// A commit whose outcome is unknown (`UnknownTransactionCommitResult`, or a
/// write-concern error) is sent again up to [`SINGLE_WRITE_COMMIT_RETRIES`]
/// times, as the Bundle path does (#2270). It is only the commit that is
/// re-sent, never the write's operations: the driver keeps none of them, so a
/// second `commit_transaction` sends a `commitTransaction` command and nothing
/// else. The driver's docs call re-sending the commit safe until the write
/// concern is satisfied or an error without the label is returned, and the
/// transactions specification says a transaction is never committed twice. If
/// the outcome stays unknown the result is
/// [`SingleWriteCommitError::OutcomeUnknown`].
///
/// The re-sends stop at the write's deadline (#2320): `window` carries it and
/// the bound of the settling read that follows, and a re-send is sent only if a
/// commit as slow as the slowest so far still ends in time for that read. The
/// first commit is not bounded.
async fn try_commit_best_effort_multi_write_session(
    session: &mut Option<ClientSession>,
    transaction_active: bool,
    operation: &str,
    window: ResendWindow,
) -> Result<(), SingleWriteCommitError> {
    if !transaction_active {
        return Ok(());
    }
    let Some(active_session) = session.as_mut() else {
        return Ok(());
    };

    let mut attempts = SingleWriteCommitAttempts::new().with_resend_window(window);
    loop {
        let sent_at = tokio::time::Instant::now();
        let committed = active_session.commit_transaction().await;
        attempts.record_commit(sent_at.elapsed());
        let Err(err) = committed else {
            return Ok(());
        };
        match attempts.after_failure(operation, &err) {
            SingleWriteCommitStep::Resend => continue,
            SingleWriteCommitStep::NotApplied => {
                return Err(SingleWriteCommitError::NotApplied(err));
            }
            SingleWriteCommitStep::OutcomeUnknown { reason } => {
                tracing::warn!(
                    "mongodb {operation} commit outcome stayed unknown; not running the write again: {reason}"
                );
                return Err(SingleWriteCommitError::OutcomeUnknown(
                    StorageError::Transaction(TransactionError::CommitOutcomeUnknown { reason }),
                ));
            }
        }
    }
}

#[async_trait]
impl ResourceStorage for MongoBackend {
    fn backend_name(&self) -> &'static str {
        "mongodb"
    }

    async fn readiness_check(&self) -> Result<(), BackendError> {
        <Self as crate::core::Backend>::health_check(self).await?;
        let database = self.get_database().await.map_err(|error| {
            crate::error::mongodb_unavailable_detail(
                "Unable to check the required query indexes",
                None,
                &error,
            )
        })?;
        super::schema::check_required_query_indexes(
            &database,
            self.missing_params_index_ready(),
            self.is_search_offloaded(),
        )
        .await
    }

    fn bulk_write_concurrency(&self) -> usize {
        // Bulk seeding is round-trip bound; the driver pool absorbs parallel
        // writers.
        MONGO_BULK_WRITE_CONCURRENCY
    }

    fn is_cluster_shared(&self) -> bool {
        true
    }

    fn sof_terminology_store(
        &self,
    ) -> Option<std::sync::Arc<dyn crate::core::sof_terminology::SofTerminologyStore>> {
        Some(std::sync::Arc::new(
            super::sof_terminology::MongoTerminologyStore::new(self),
        ))
    }

    fn subscription_authority_store(
        &self,
    ) -> Option<std::sync::Arc<dyn crate::core::subscription_authority::SubscriptionAuthorityStore>>
    {
        Some(std::sync::Arc::new(self.clone()))
    }

    fn sof_runner(&self) -> Option<std::sync::Arc<dyn crate::core::sof_runner::SofRunner>> {
        use crate::sof::in_process::{InProcessSofRunner, ResourceScan};
        use crate::sof::mongodb::MongoInDbRunner;
        // Native in-DB runner: compiles the ViewDefinition to an aggregation
        // pipeline executed against the `resources` collection. Patient/group
        // compartment filters are the one thing the pipeline compiler does not
        // cover, so runs carrying them go to the in-process engine over a scan
        // of the same collection — the runner S3 uses for everything — rather
        // than failing as uncompilable (the SQL Export UI's job-wide filters
        // ended every such job as `failed` on this backend).
        let scan: std::sync::Arc<dyn ResourceScan> = std::sync::Arc::new(MongoResourceScan {
            client: self.client_cell(),
            config: self.config().clone(),
            topology_events: self.topology_event_handler(),
        });
        let fallback =
            InProcessSofRunner::new(scan, self.config().fhir_version, "mongo-in-process");
        Some(std::sync::Arc::new(
            MongoInDbRunner::new(self.client_cell(), self.config().clone())
                .with_topology_events(self.topology_event_handler())
                .with_compartment_fallback(std::sync::Arc::new(fallback)),
        ))
    }

    async fn create(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        resource: Value,
        fhir_version: FhirVersion,
    ) -> StorageResult<StoredResource> {
        let mut resource = resource;
        let supplied_id = resource.get("id").and_then(Value::as_str).map(String::from);
        // Whether this call minted the id: a `POST`, whose id the REST layer
        // strips. No other write can have stored anything under it, which is
        // what lets an attempt in a transaction skip its existence check and
        // its search-index delete ([`Self::create_attempt`]).
        let id_assigned = supplied_id.is_none();
        let id = supplied_id.unwrap_or_else(crate::types::new_resource_id);
        ensure_resource_identity(resource_type, &id, &mut resource);
        let refused_commit = RefusedCommitSession::default();
        let replayed = replay_aborted_writes("create", || async {
            let mut session = refused_commit.take();
            let attempt = self
                .create_attempt(
                    tenant,
                    resource_type,
                    &id,
                    id_assigned,
                    &resource,
                    fhir_version,
                    &mut session,
                )
                .await;
            let attempt = abort_failed_write(&mut session, attempt, aborts_failed_write).await;
            refused_commit.keep_after(&attempt, &mut session);
            attempt
        });
        let outcome =
            commit_deadline::single_write_scope(self.config().single_write_deadline, replayed)
                .await
                .map_err(|err| self.unavailable_write_error("create", err))?;
        Ok(outcome.into_resource(tenant, resource_type, resource))
    }

    async fn create_or_update(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        resource: Value,
        fhir_version: FhirVersion,
    ) -> StorageResult<(StoredResource, bool)> {
        // Every branch is a check-then-act on the `read`, and every write is
        // a compare-and-swap, so a race with another writer (on this or
        // another instance) surfaces as a typed error that is never a
        // legitimate answer from *this* method — it decides existence itself.
        // Re-read and retry a bounded number of times; see the Postgres
        // backend's `create_or_update` for the full reasoning.
        const MAX_CAS_RETRIES: usize = 3;
        let mut attempts = 0;
        let mut resource = resource;
        loop {
            let body = if attempts < MAX_CAS_RETRIES {
                resource.clone()
            } else {
                std::mem::take(&mut resource)
            };

            let result = match self.read(tenant, resource_type, id).await {
                // Update existing (preserves original FHIR version)
                Ok(Some(current)) => self
                    .update(tenant, &current, body)
                    .await
                    .map(|updated| (updated, false)),
                // Create new with specific ID
                Ok(None) => {
                    let mut body = body;
                    if let Some(obj) = body.as_object_mut() {
                        obj.insert("id".to_string(), Value::String(id.to_string()));
                    }
                    self.create(tenant, resource_type, body, fhir_version)
                        .await
                        .map(|created| (created, true))
                }
                // A deleted resource is brought back to life by a subsequent
                // update (FHIR http.html#delete), continuing the existing
                // version chain rather than being rejected with `Gone`.
                Err(StorageError::Resource(ResourceError::Gone { .. })) => self
                    .restore_deleted(tenant, resource_type, id, body)
                    .await
                    .map(|restored| (restored, true)),
                Err(e) => Err(e),
            };

            match result {
                Err(
                    StorageError::Concurrency(ConcurrencyError::VersionConflict { .. })
                    | StorageError::Resource(
                        ResourceError::NotFound { .. } | ResourceError::AlreadyExists { .. },
                    ),
                ) if attempts < MAX_CAS_RETRIES => {
                    attempts += 1;
                    continue;
                }
                other => return other,
            }
        }
    }

    async fn read(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
    ) -> StorageResult<Option<StoredResource>> {
        let db = self.get_database().await?;
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        let tenant_id = tenant.tenant_id().as_str();

        let maybe_doc = resources
            .find_one(doc! {
                "tenant_id": tenant_id,
                "resource_type": resource_type,
                "id": id,
            })
            .await
            .map_err(|e| read_driver_error("Failed to read resource", e))?;

        let Some(doc) = maybe_doc else {
            return Ok(None);
        };

        let is_deleted = doc.get_bool("is_deleted").unwrap_or(false);
        if is_deleted {
            return Err(StorageError::Resource(ResourceError::Gone {
                resource_type: resource_type.to_string(),
                id: id.to_string(),
                deleted_at: extract_deleted_at(&doc),
            }));
        }

        let version_id = doc
            .get_str("version_id")
            .map_err(|e| internal_error(format!("Missing version_id: {}", e)))?
            .to_string();

        let payload = doc
            .get_document("data")
            .map_err(|e| internal_error(format!("Missing resource payload: {}", e)))?;
        let content = document_to_value(payload)?;

        let now = Utc::now();
        let created_at = extract_created_at(&doc, now);
        let last_updated = extract_last_updated(&doc, now);
        let fhir_version = extract_fhir_version(&doc, FhirVersion::default_enabled());

        Ok(Some(StoredResource::from_storage(
            resource_type,
            id,
            version_id,
            tenant.tenant_id().clone(),
            content,
            created_at,
            last_updated,
            None,
            fhir_version,
        )))
    }

    async fn update(
        &self,
        tenant: &TenantContext,
        current: &StoredResource,
        resource: Value,
    ) -> StorageResult<StoredResource> {
        // Tags and security labels the update leaves out are kept (#2562).
        let mut resource = resource;
        merge_update_meta(current.content(), &mut resource);
        self.store_update(tenant, current, resource).await
    }

    async fn update_verbatim(
        &self,
        tenant: &TenantContext,
        current: &StoredResource,
        resource: Value,
    ) -> StorageResult<StoredResource> {
        self.store_update(tenant, current, resource).await
    }

    async fn delete(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
    ) -> StorageResult<()> {
        commit_deadline::single_write_scope(
            self.config().single_write_deadline,
            self.soft_delete(tenant, resource_type, id, None),
        )
        .await
    }

    async fn delete_versioned(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        expected_version: &str,
    ) -> StorageResult<()> {
        commit_deadline::single_write_scope(
            self.config().single_write_deadline,
            self.soft_delete(tenant, resource_type, id, Some(expected_version)),
        )
        .await
    }

    async fn exists(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
    ) -> StorageResult<bool> {
        let db = self.get_database().await?;
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        let tenant_id = tenant.tenant_id().as_str();

        let count = resources
            .count_documents(doc! {
                "tenant_id": tenant_id,
                "resource_type": resource_type,
                "id": id,
                "is_deleted": false,
            })
            .await
            .map_err(|e| read_driver_error("Failed to check resource existence", e))?;

        Ok(count > 0)
    }

    async fn read_batch(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        ids: &[&str],
    ) -> StorageResult<Vec<StoredResource>> {
        let mut resources = Vec::with_capacity(ids.len());

        for id in ids {
            // A missing or soft-deleted (Gone) id is omitted, not fatal — one
            // deleted target must not fail the whole batch (matches the default
            // impl / #1119).
            match self.read(tenant, resource_type, id).await {
                Ok(Some(resource)) => resources.push(resource),
                Ok(None) => {}
                Err(StorageError::Resource(ResourceError::Gone { .. })) => {}
                Err(e) => return Err(e),
            }
        }

        Ok(resources)
    }

    async fn count(
        &self,
        tenant: &TenantContext,
        resource_type: Option<&str>,
    ) -> StorageResult<u64> {
        let db = self.get_database().await?;
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        let tenant_id = tenant.tenant_id().as_str();

        let mut filter = doc! {
            "tenant_id": tenant_id,
            "is_deleted": false,
        };

        if let Some(resource_type) = resource_type {
            filter.insert("resource_type", resource_type);
        }

        resources
            .count_documents(filter)
            .await
            .map_err(|e| reindex_read_error("Failed to count resources", e))
    }

    async fn count_by_day(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        since: DateTime<Utc>,
    ) -> StorageResult<Vec<crate::core::DailyResourceCount>> {
        let db = self.get_database().await?;
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        let tenant_id = tenant.tenant_id().as_str();
        let since_bson = BsonDateTime::from_millis(since.timestamp_millis());

        // Bucket on the server: `$match` narrows to this tenant/type/window
        // (covered by the `(tenant_id, last_updated)` index), then `$group`
        // collapses to one document per UTC calendar day. `$dateToString` with an
        // explicit UTC timezone keeps day boundaries consistent with the SQL
        // backends.
        let pipeline = vec![
            doc! { "$match": {
                "tenant_id": tenant_id,
                "resource_type": resource_type,
                "is_deleted": false,
                "last_updated": { "$gte": since_bson },
            }},
            doc! { "$group": {
                "_id": { "$dateToString": {
                    "format": "%Y-%m-%d",
                    "date": "$last_updated",
                    "timezone": "UTC",
                }},
                "n": { "$sum": 1 },
            }},
            doc! { "$sort": { "_id": 1 } },
        ];

        let mut cursor = resources
            .aggregate(pipeline)
            .await
            .or_query_error("Failed to aggregate count_by_day")?;

        let mut out = Vec::new();
        while cursor
            .advance()
            .await
            .or_query_error("count_by_day cursor advance")?
        {
            let doc = cursor
                .deserialize_current()
                .or_query_error("count_by_day cursor deserialize")?;
            let day_str = doc.get_str("_id").unwrap_or_default();
            // `$sum: 1` yields an int32 unless it overflows into int64.
            let n = doc
                .get_i32("n")
                .map(i64::from)
                .or_else(|_| doc.get_i64("n"))
                .unwrap_or(0);
            if let Ok(day) = chrono::NaiveDate::parse_from_str(day_str, "%Y-%m-%d") {
                out.push(crate::core::DailyResourceCount {
                    day,
                    count: n.max(0) as u64,
                });
            }
        }
        Ok(out)
    }

    async fn count_deltas_by_bucket(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        since: DateTime<Utc>,
        bucket_seconds: i64,
    ) -> StorageResult<Vec<crate::core::ResourceCountDelta>> {
        if bucket_seconds <= 0 {
            return Err(internal_error(
                "count_deltas_by_bucket: bucket_seconds must be positive".to_string(),
            ));
        }
        let db = self.get_database().await?;
        let history = db.collection::<Document>(MongoBackend::RESOURCE_HISTORY_COLLECTION);
        let tenant_id = tenant.tenant_id().as_str();
        let bucket_ms = bucket_seconds * 1000;
        let since_bson = BsonDateTime::from_millis(
            crate::core::bucket_floor(since, bucket_seconds).timestamp_millis(),
        );

        // Bucket on the server: `$match` narrows to this tenant/type/window (an
        // `idx_history_type_updated` range scan), then `$group` floors each
        // version to its epoch-aligned bucket by subtracting the remainder of its
        // epoch-millis modulo the bucket width — the same arithmetic the SQL backends
        // do, so bucket boundaries agree across backends. Delta rule per the trait
        // doc: creation `+1`, delete `-1`, plain update `0`.
        let epoch_ms = doc! { "$toLong": "$last_updated" };
        let pipeline = vec![
            doc! { "$match": {
                "tenant_id": tenant_id,
                "resource_type": resource_type,
                "last_updated": { "$gte": since_bson },
            }},
            doc! { "$group": {
                "_id": { "$subtract": [
                    epoch_ms.clone(),
                    { "$mod": [epoch_ms, bucket_ms] },
                ]},
                "delta": { "$sum": { "$switch": {
                    "branches": [
                        { "case": { "$eq": ["$is_deleted", true] }, "then": -1 },
                        { "case": { "$eq": ["$version_id", "1"] }, "then": 1 },
                    ],
                    "default": 0,
                }}},
            }},
            doc! { "$match": { "delta": { "$ne": 0 } } },
            doc! { "$sort": { "_id": 1 } },
        ];

        let mut cursor = history
            .aggregate(pipeline)
            .await
            .or_query_error("Failed to aggregate count_deltas_by_bucket")?;

        let mut out = Vec::new();
        while cursor
            .advance()
            .await
            .or_query_error("count_deltas cursor advance")?
        {
            let doc = cursor
                .deserialize_current()
                .or_query_error("count_deltas cursor deserialize")?;
            let bucket_ms_start = doc.get_i64("_id").unwrap_or_default();
            // `$sum` yields an int32 for small totals and an int64 once it overflows,
            // so accept either width rather than assuming one.
            let delta = doc
                .get_i64("delta")
                .or_else(|_| doc.get_i32("delta").map(i64::from))
                .unwrap_or_default();
            if let Some(bucket_start) = DateTime::from_timestamp_millis(bucket_ms_start) {
                out.push(crate::core::ResourceCountDelta {
                    bucket_start,
                    delta,
                });
            }
        }
        Ok(out)
    }

    async fn count_deltas_by_type_and_bucket(
        &self,
        tenant: &TenantContext,
        resource_types: &[&str],
        since: DateTime<Utc>,
        bucket_seconds: i64,
    ) -> StorageResult<Vec<(String, crate::core::ResourceCountDelta)>> {
        if resource_types.is_empty() {
            return Ok(Vec::new());
        }
        if bucket_seconds <= 0 {
            return Err(internal_error(
                "count_deltas_by_type_and_bucket: bucket_seconds must be positive".to_string(),
            ));
        }
        let db = self.get_database().await?;
        let history = db.collection::<Document>(MongoBackend::RESOURCE_HISTORY_COLLECTION);
        let tenant_id = tenant.tenant_id().as_str();
        let bucket_ms = bucket_seconds * 1000;
        let since_bson = BsonDateTime::from_millis(
            crate::core::bucket_floor(since, bucket_seconds).timestamp_millis(),
        );
        let mut types: Vec<&str> = resource_types.to_vec();
        types.sort_unstable();
        types.dedup();

        // One aggregation for every requested type (#1078): the same `$match`
        // window, epoch-millis bucket arithmetic and delta rule as
        // `count_deltas_by_bucket`, with `resource_type` narrowed by `$in` and
        // added to the group key, so each type's rows equal its per-type call's.
        // `idx_history_system_updated` (tenant_id, last_updated, resource_type)
        // serves the tenant + time-range scan.
        let epoch_ms = doc! { "$toLong": "$last_updated" };
        let pipeline = vec![
            doc! { "$match": {
                "tenant_id": tenant_id,
                "resource_type": { "$in": types },
                "last_updated": { "$gte": since_bson },
            }},
            doc! { "$group": {
                "_id": {
                    "resource_type": "$resource_type",
                    "bucket": { "$subtract": [
                        epoch_ms.clone(),
                        { "$mod": [epoch_ms, bucket_ms] },
                    ]},
                },
                "delta": { "$sum": { "$switch": {
                    "branches": [
                        { "case": { "$eq": ["$is_deleted", true] }, "then": -1 },
                        { "case": { "$eq": ["$version_id", "1"] }, "then": 1 },
                    ],
                    "default": 0,
                }}},
            }},
            doc! { "$match": { "delta": { "$ne": 0 } } },
            doc! { "$sort": { "_id.resource_type": 1, "_id.bucket": 1 } },
        ];

        let mut cursor = history
            .aggregate(pipeline)
            .await
            .or_query_error("Failed to aggregate count_deltas_by_type_and_bucket")?;

        let mut out = Vec::new();
        while cursor
            .advance()
            .await
            .or_query_error("count_deltas_by_type cursor advance")?
        {
            let doc = cursor
                .deserialize_current()
                .or_query_error("count_deltas_by_type cursor deserialize")?;
            let Ok(key) = doc.get_document("_id") else {
                continue;
            };
            let Ok(resource_type) = key.get_str("resource_type") else {
                continue;
            };
            let bucket_ms_start = key.get_i64("bucket").unwrap_or_default();
            // `$sum` yields an int32 for small totals and an int64 once it overflows,
            // so accept either width rather than assuming one.
            let delta = doc
                .get_i64("delta")
                .or_else(|_| doc.get_i32("delta").map(i64::from))
                .unwrap_or_default();
            if let Some(bucket_start) = DateTime::from_timestamp_millis(bucket_ms_start) {
                out.push((
                    resource_type.to_string(),
                    crate::core::ResourceCountDelta {
                        bucket_start,
                        delta,
                    },
                ));
            }
        }
        Ok(out)
    }

    async fn activity_histogram(
        &self,
        tenant: &TenantContext,
        since: DateTime<Utc>,
    ) -> StorageResult<Vec<crate::core::ActivityCell>> {
        let db = self.get_database().await?;
        let history = db.collection::<Document>(MongoBackend::RESOURCE_HISTORY_COLLECTION);
        let tenant_id = tenant.tenant_id().as_str();
        let since_bson = BsonDateTime::from_millis(since.timestamp_millis());

        // `$dayOfWeek` returns 1=Sunday..7=Saturday and `$hour` 0..23, both in the
        // requested timezone. We subtract 1 from the weekday below to land on the
        // 0=Sunday..6=Saturday convention shared with the SQL backends.
        let pipeline = vec![
            doc! { "$match": {
                "tenant_id": tenant_id,
                "last_updated": { "$gte": since_bson },
            }},
            doc! { "$group": {
                "_id": {
                    "wd": { "$dayOfWeek": { "date": "$last_updated", "timezone": "UTC" } },
                    "hr": { "$hour": { "date": "$last_updated", "timezone": "UTC" } },
                },
                "n": { "$sum": 1 },
            }},
        ];

        let mut cursor = history
            .aggregate(pipeline)
            .await
            .or_query_error("Failed to aggregate activity histogram")?;

        let mut out = Vec::new();
        while cursor
            .advance()
            .await
            .or_query_error("activity cursor advance")?
        {
            let doc = cursor
                .deserialize_current()
                .or_query_error("activity cursor deserialize")?;
            let id = match doc.get_document("_id") {
                Ok(id) => id,
                Err(_) => continue,
            };
            let wd = id.get_i32("wd").unwrap_or(1); // 1=Sunday..7=Saturday
            let hr = id.get_i32("hr").unwrap_or(0);
            let n = doc
                .get_i32("n")
                .map(i64::from)
                .or_else(|_| doc.get_i64("n"))
                .unwrap_or(0);
            out.push(crate::core::ActivityCell {
                weekday: (wd - 1).clamp(0, 6) as u8,
                hour: hr.clamp(0, 23) as u8,
                count: n.max(0) as u64,
            });
        }
        Ok(out)
    }

    async fn count_all_types(&self, tenant: &TenantContext) -> StorageResult<Vec<(String, u64)>> {
        let db = self.get_database().await?;
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        let tenant_id = tenant.tenant_id().as_str();
        let pipeline = vec![
            doc! { "$match": { "tenant_id": tenant_id, "is_deleted": false } },
            doc! { "$group": { "_id": "$resource_type", "n": { "$sum": 1 } } },
        ];
        grouped_string_counts(
            resources,
            pipeline,
            None,
            "Failed to aggregate grouped counts",
        )
        .await
    }

    async fn count_by_types(
        &self,
        tenant: &TenantContext,
        resource_types: &[&str],
    ) -> StorageResult<Vec<(String, u64)>> {
        // Nothing to match; avoid an empty `$in` round-trip.
        if resource_types.is_empty() {
            return Ok(Vec::new());
        }
        let db = self.get_database().await?;
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        let tenant_id = tenant.tenant_id().as_str();
        // Same filters as `count_all_types` plus a `resource_type IN (...)` restriction.
        let pipeline = vec![
            doc! { "$match": {
                "tenant_id": tenant_id,
                "is_deleted": false,
                "resource_type": { "$in": resource_types.to_vec() },
            }},
            doc! { "$group": { "_id": "$resource_type", "n": { "$sum": 1 } } },
        ];
        grouped_string_counts(
            resources,
            pipeline,
            None,
            "Failed to aggregate grouped counts",
        )
        .await
    }

    async fn count_by_tenant(&self) -> StorageResult<Vec<(String, u64)>> {
        // Cross-tenant admin aggregate (see trait docs): no tenant filter, so
        // its cost grows with the whole store. It alone carries a `maxTimeMS`
        // budget (#1828); the server stops it with `MaxTimeMSExpired`, which
        // `or_query_error` classifies as `BackendError::Timeout`. The budget
        // covers server execution only, not selection, pool or socket time.
        // The planner serves it from `idx_resources_live_tenant` as a covered
        // scan of the live keys (#1910); no hint, so a store still building
        // that index falls back to a collection scan under the same budget.
        let db = self.get_database().await?;
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        let pipeline = vec![
            doc! { "$match": { "is_deleted": false } },
            doc! { "$group": { "_id": "$tenant_id", "n": { "$sum": 1 } } },
        ];
        let budget = std::time::Duration::from_millis(self.config().count_by_tenant_max_time_ms);
        grouped_string_counts(
            resources,
            pipeline,
            Some(budget),
            "Failed to count resources by tenant",
        )
        .await
    }

    async fn discover_tenants(
        &self,
        _req: &crate::core::DiscoveryRequest,
    ) -> StorageResult<crate::core::TenantDiscovery> {
        // The grouped count already spans every tenant in one query, so it is
        // complete discovery of live resources; the request budget is moot.
        Ok(crate::core::TenantDiscovery::from_grouped_counts(
            self.count_by_tenant().await?,
            crate::core::CountBasis::LiveResources,
        ))
    }

    async fn tenant_has_resources(&self, tenant: &TenantContext) -> StorageResult<bool> {
        // One `findOne` on a `tenant_id`-leading index, projected to `_id`, in
        // place of the cross-tenant `$group` of `count_by_tenant` (#1912). The
        // filter matches `count`, so a tombstone-only tenant answers `false`.
        let db = self.get_database().await?;
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        let found = resources
            .find_one(doc! {
                "tenant_id": tenant.tenant_id().as_str(),
                "is_deleted": false,
            })
            .projection(doc! { "_id": 1_i32 })
            .await
            .or_query_error("Failed to probe tenant resources")?;
        Ok(found.is_some())
    }

    fn supports_type_counts(&self) -> bool {
        true
    }

    async fn latest_write_marker(
        &self,
        tenant: &TenantContext,
        recent_since: Option<DateTime<Utc>>,
    ) -> StorageResult<Option<crate::core::WriteMarker>> {
        /// Cap on `recent_writes`: a change detector, not a figure (#1078).
        const RECENT_CAP: u64 = 10_000;

        let db = self.get_database().await?;
        let history = db.collection::<Document>(MongoBackend::RESOURCE_HISTORY_COLLECTION);
        let tenant_id = tenant.tenant_id().as_str();

        // Newest timestamp: the first key of `idx_history_system_updated`
        // (`tenant_id: 1, last_updated: -1, ...`) for this tenant. Projecting
        // only `last_updated` (and dropping `_id`) keeps it a covered query —
        // one index key, no document fetch, no in-memory sort.
        let newest = history
            .find_one(doc! { "tenant_id": tenant_id })
            .sort(doc! { "last_updated": -1_i32 })
            .projection(doc! { "_id": 0_i32, "last_updated": 1_i32 })
            .await
            .or_query_error("Failed to query latest write marker")?;
        let latest = newest
            .as_ref()
            .and_then(|doc| doc.get_datetime("last_updated").ok())
            .map(bson_to_chrono);

        // Recent writes: a range over the same index, stopped at the cap.
        let recent_writes = match recent_since {
            Some(since) => Some(
                history
                    .count_documents(doc! {
                        "tenant_id": tenant_id,
                        "last_updated": { "$gte": chrono_to_bson(since) },
                    })
                    .limit(RECENT_CAP)
                    .await
                    .or_query_error("Failed to count recent writes")?,
            ),
            None => None,
        };

        Ok(Some(crate::core::WriteMarker {
            latest,
            recent_writes,
        }))
    }

    fn supports_tenant_registry(&self) -> bool {
        true
    }

    async fn list_tenants(&self) -> StorageResult<Vec<crate::core::TenantRecord>> {
        let db = self.get_database().await?;
        let tenants = db.collection::<Document>(MongoBackend::TENANTS_COLLECTION);
        let mut cursor = tenants
            .find(doc! {})
            .sort(doc! { "created_at": 1, "id": 1 })
            .await
            .or_query_error("query list_tenants")?;
        let mut out = Vec::new();
        while cursor
            .advance()
            .await
            .or_query_error("list_tenants cursor advance")?
        {
            let doc = cursor
                .deserialize_current()
                .map_err(|e| internal_error(format!("list_tenants cursor deserialize: {}", e)))?;
            out.push(tenant_record_from_doc(&doc)?);
        }
        Ok(out)
    }

    async fn get_tenant(&self, id: &str) -> StorageResult<Option<crate::core::TenantRecord>> {
        let db = self.get_database().await?;
        let tenants = db.collection::<Document>(MongoBackend::TENANTS_COLLECTION);
        let doc = tenants
            .find_one(doc! { "id": id })
            .await
            .map_err(|e| read_driver_error("query get_tenant", e))?;
        doc.map(|d| tenant_record_from_doc(&d)).transpose()
    }

    async fn register_tenant(
        &self,
        id: &str,
        display_name: Option<&str>,
    ) -> StorageResult<crate::core::TenantRecord> {
        // Backstop for the canonical tenant-id contract (issue #385). MongoDB
        // matches `tenant_id` as an exact BSON string under the default
        // (case-sensitive) collation, so it has no derivation to protect — this
        // keeps the precondition uniform across every implementation.
        self.ensure_canonical_tenant_id(id)?;
        let db = self.get_database().await?;
        let tenants = db.collection::<Document>(MongoBackend::TENANTS_COLLECTION);
        // RFC 3339 string, matching the SQLite registry's `created_at` format so
        // the admin API is byte-identical across backends.
        let created_at = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        // Plain insert so a duplicate id surfaces as a unique-index error; the
        // admin handler pre-checks existence and returns 409, so reaching here
        // with a duplicate is a race and a 500 is acceptable.
        tenants
            .insert_one(doc! {
                "id": id,
                "display_name": display_name,
                "created_at": &created_at,
            })
            .await
            .map_err(|e| internal_error(format!("register_tenant: {}", e)))?;
        Ok(crate::core::TenantRecord {
            id: id.to_string(),
            display_name: display_name.map(str::to_string),
            created_at,
        })
    }

    async fn deregister_tenant(&self, id: &str) -> StorageResult<bool> {
        crate::tenant::ensure_mutable_tenant(id)?;
        let db = self.get_database().await?;
        let tenants = db.collection::<Document>(MongoBackend::TENANTS_COLLECTION);
        let result = tenants
            .delete_one(doc! { "id": id })
            .await
            .map_err(|e| internal_error(format!("deregister_tenant: {}", e)))?;
        Ok(result.deleted_count > 0)
    }

    async fn purge_tenant_data(&self, id: &str) -> StorageResult<u64> {
        crate::tenant::ensure_mutable_tenant(id)?;
        let db = self.get_database().await?;
        // Count current-version docs first (soft-deleted included, mirroring the
        // SQLite purge) so we can report what was removed.
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        let removed = resources
            .count_documents(doc! { "tenant_id": id })
            .await
            .or_query_error("purge count")?;
        // The order keeps the rows of work that is already running from
        // outliving the purge: the deferred search rows of large transaction
        // Bundles (#1975, #2259), and what a `$bulk-submit` batch or a
        // `$reindex` page writes (#2310).
        //
        // Deferred Bundles. The ledger goes first so no repair pass claims the
        // tenant's documents from here on. That only saves work: a batch that
        // runs anyway finds no marker once `resources` is gone. `resources`
        // goes next, behind the bulk-submit manifests (below): a deferred
        // batch writes its rows in the transaction that clears each
        // resource's marker, with an update that must match every resource it
        // read, so a batch that can still commit holds those documents and this
        // delete waits for its commit, and a batch that read a resource this
        // delete removed aborts on the marker clear and finds nothing on its
        // retry. Once this delete returns no batch can commit a row for the
        // tenant, and the rows and history are deleted last. The delete is
        // hinted to the identity index, whose keys no write changes, so its
        // yielding scan cannot skip a document whose
        // `idx_resources_missing_params` keys a batch moves while it runs. The
        // hint is defensive: which index the planner would pick for an unhinted
        // delete was not measured, no test covers it, and `hint` on `delete`
        // needs MongoDB 4.4 or later. The identity index is already required
        // for readiness.
        //
        // Bulk-submit batches and reindex pages. They write without a
        // transaction, so nothing here waits for them, and one running on
        // another instance cannot be seen from this one. Each ends with a read
        // that proves it may have written: a batch reads its manifest after its
        // last write, and a reindex page reads its resources after its row
        // inserts. A read that finds the document ran before the delete of that
        // document below, so every write before it ran before the deletes of
        // the collections that follow, and those deletes remove it. A read that
        // does not find the document sends the writer to remove exactly what it
        // wrote. For that, the manifests go right after the ledger, before
        // anything else a batch writes, and `resources` goes before the row
        // collections, as it already did for the deferred Bundles.
        db.collection::<Document>(SEARCH_INDEX_PENDING_COLLECTION)
            .delete_many(doc! { "tenant_id": id })
            .await
            .or_query_error("purge delete (search_index_pending)")?;
        db.collection::<Document>(super::bulk_submit::MANIFESTS_COLLECTION)
            .delete_many(doc! { "tenant_id": id })
            .await
            .or_query_error("purge delete (bulk_manifests)")?;
        resources
            .delete_many(doc! { "tenant_id": id })
            .hint(Hint::Name(RESOURCES_IDENTITY_INDEX.to_string()))
            .await
            .or_query_error("purge delete (resources)")?;
        for collection in [
            MongoBackend::SEARCH_INDEX_COLLECTION,
            MongoBackend::SEARCH_INDEX_CONTAINED_COLLECTION,
            MongoBackend::RESOURCE_HISTORY_COLLECTION,
        ] {
            db.collection::<Document>(collection)
                .delete_many(doc! { "tenant_id": id })
                .await
                .or_query_error(&format!("purge delete ({collection})"))?;
        }
        // Provider-side Bulk Submit submissions are tenant-keyed documents (#772).
        db.collection::<Document>(
            crate::backends::mongodb::bulk_provider::BULK_PROVIDER_COLLECTION,
        )
        .delete_many(doc! { "tenant_id": id })
        .await
        .or_query_error("purge delete (bulk_provider_submissions)")?;
        // Bulk Data Submit consumer state, including the prior resource bodies
        // kept in `bulk_submission_changes.previous_content` (#2279). Children
        // first, submissions last. The manifests were deleted above, ahead of
        // `resources`; this second delete takes one a client added while the
        // purge ran.
        for collection in [
            super::bulk_submit::CHANGES_COLLECTION,
            super::bulk_submit::ENTRY_RESULTS_COLLECTION,
            super::bulk_submit::SUBMIT_FILES_COLLECTION,
            super::bulk_submit::MANIFESTS_COLLECTION,
            super::bulk_submit::SUBMISSIONS_COLLECTION,
        ] {
            db.collection::<Document>(collection)
                .delete_many(doc! { "tenant_id": id })
                .await
                .or_query_error(&format!("purge delete ({collection})"))?;
        }
        // The sync-failure ledger keys the tenant inside its compound `_id`.
        // `missing_params_fingerprints` is a tenant-less, content-addressed
        // catalogue shared across tenants, so it is deliberately left alone.
        db.collection::<Document>(super::sync_failures::SYNC_FAILURES_COLLECTION)
            .delete_many(doc! { "_id.tenant_id": id })
            .await
            .or_query_error("purge delete (secondary_sync_failures)")?;
        // The progress of an automatic index rebuild (#4342), whose cursors hold
        // resource ids. A rebuild still running only updates it, never inserts.
        self.discard_reindex_checkpoint(id).await?;
        // SQL query terminology relations are tenant-keyed documents (#2185).
        self.purge_tenant_sof_terminology(id).await?;
        // The recorded authority of the tenant's Subscription writers (#3021).
        self.purge_tenant_subscription_authority(id).await?;
        // The tenant's `tuple_code` completeness markers (`search_layout`).
        self.purge_composite_tuple_markers(&db, id).await?;
        // Per-user settings are keyed by user, not tenant, so the deletes above
        // do not reach them — but a client stores PHI-derived query strings in
        // them, which belong to this tenant (issue #313).
        let settings = SettingsStore::purge_tenant_settings(self, id).await?;
        if settings > 0 {
            tracing::info!(
                tenant = %id,
                documents = settings,
                "purged tenant-scoped content from user settings documents"
            );
        }
        Ok(removed)
    }
}

impl MongoBackend {
    /// Stores `resource` as the next version of `current`, exactly as given.
    ///
    /// The body of both [`ResourceStorage::update`] (which merges `current`'s
    /// tags and security labels in first, #2562) and
    /// [`ResourceStorage::update_verbatim`].
    async fn store_update(
        &self,
        tenant: &TenantContext,
        current: &StoredResource,
        resource: Value,
    ) -> StorageResult<StoredResource> {
        // A lost race is not run again: `update` always carries a precondition
        // (`current`'s version), and a writer that beat us to the document
        // has, or is about to have, moved it on. The honest answer is the one
        // PostgreSQL gives for the same race — `VersionConflict` -> 409 — not
        // a second attempt. A transaction the server aborted for any other
        // reason is run again, checking the original version each time. A
        // `WriteConflict` on its history row or at its commit is not a lost
        // race: the update holds the resource document by then, so it is run
        // again too (#2342).
        let mut resource = resource;
        ensure_resource_identity(current.resource_type(), current.id(), &mut resource);
        let refused_commit = RefusedCommitSession::default();
        let replayed = replay_aborted_writes("update", || async {
            let mut session = refused_commit.take();
            let attempt = self
                .update_attempt(tenant, current, &resource, &mut session)
                .await;
            let attempt =
                abort_failed_write(&mut session, attempt, WriteAttemptError::aborts_transaction)
                    .await;
            refused_commit.keep_after(&attempt, &mut session);
            match attempt {
                Ok(stored) => Ok(stored),
                Err(WriteAttemptError::Storage(e)) => Err(e),
                Err(WriteAttemptError::Conflict(e)) => Err(self
                    .lost_race(
                        tenant,
                        current.resource_type(),
                        current.id(),
                        current.version_id(),
                        &e,
                    )
                    .await),
            }
        });
        let outcome =
            commit_deadline::single_write_scope(self.config().single_write_deadline, replayed)
                .await
                .map_err(|err| self.unavailable_write_error("update", err))?;
        Ok(outcome.into_resource(tenant, current.resource_type(), resource))
    }
}

/// Reads a registry document into a [`TenantRecord`](crate::core::TenantRecord).
fn tenant_record_from_doc(doc: &Document) -> StorageResult<crate::core::TenantRecord> {
    let id = doc
        .get_str("id")
        .map_err(|e| internal_error(format!("tenant record missing id: {}", e)))?
        .to_string();
    let created_at = doc
        .get_str("created_at")
        .map_err(|e| internal_error(format!("tenant record missing created_at: {}", e)))?
        .to_string();
    Ok(crate::core::TenantRecord {
        id,
        display_name: doc.get_str("display_name").ok().map(str::to_string),
        created_at,
    })
}

/// Runs a `$group`-by-string aggregation and collects `(_id, n)` pairs, where
/// `_id` is a string key and `n` a `$sum` count. Shared by `count_all_types`,
/// `count_by_types` and `count_by_tenant`.
///
/// `max_time` is sent as the aggregate's `maxTimeMS` when `Some` and omitted
/// when `None`; each caller chooses, so a budget meant for one count never
/// reaches the others (#1828). `context` prefixes every error, including a
/// cursor advance: `maxTimeMS` also covers the `getMore` batches, so a budget
/// that expires there still names the operation.
async fn grouped_string_counts(
    collection: mongodb::Collection<Document>,
    pipeline: Vec<Document>,
    max_time: Option<std::time::Duration>,
    context: &str,
) -> StorageResult<Vec<(String, u64)>> {
    let mut aggregate = collection.aggregate(pipeline);
    if let Some(max_time) = max_time {
        aggregate = aggregate.max_time(max_time);
    }
    let mut cursor = aggregate.await.or_query_error(context)?;
    let mut out = Vec::new();
    while cursor
        .advance()
        .await
        .or_query_error(&format!("{context}: cursor advance"))?
    {
        let doc = cursor
            .deserialize_current()
            .or_query_error(&format!("{context}: cursor deserialize"))?;
        let key = doc.get_str("_id").unwrap_or_default().to_string();
        if key.is_empty() {
            continue;
        }
        let n = doc
            .get_i32("n")
            .map(i64::from)
            .or_else(|_| doc.get_i64("n"))
            .unwrap_or(0);
        out.push((key, n.max(0) as u64));
    }
    Ok(out)
}

/// One resource's `search_index` contribution, split by destination
/// collection: its own rows go to `search_index`, and rows extracted from its
/// `contained` entries go to `search_index_contained`.
#[derive(Debug, Default)]
pub(super) struct SearchIndexDocuments {
    /// The resource's own rows, for `search_index`.
    pub own: Vec<Document>,
    /// Rows extracted from `contained` entries, for `search_index_contained`.
    pub contained: Vec<Document>,
    /// Known absence outside the FHIR payload; None means extraction was skipped or failed.
    pub missing_params: Option<Vec<String>>,
    pub missing_fp: Option<String>,
}

impl SearchIndexDocuments {
    pub(super) fn resource_document(&self, mut document: Document) -> Document {
        if let Some(names) = &self.missing_params {
            document.insert("missing_params", names.clone());
        }
        if let Some(fp) = &self.missing_fp {
            document.insert("missing_params_fp", fp.clone());
        }
        document
    }

    pub(super) fn resource_update(&self, update: Document) -> Document {
        with_missing_metadata_update(
            update,
            self.missing_params.as_deref(),
            self.missing_fp.as_deref(),
        )
    }

    pub fn is_empty(&self) -> bool {
        self.own.is_empty() && self.contained.is_empty()
    }
}

/// How one resource's search-parameter extraction went (#2002).
pub(super) enum ExtractionReport {
    /// Every parameter extracted.
    Clean,
    /// Some parameters failed; the rest were indexed and the resource is OK.
    FailedParameters(Vec<crate::search::ExtractionFailure>),
    /// The resource could not be extracted at all; it is reported as failed.
    FailedResource(String),
}

/// Unknown extraction removes previous metadata rather than claiming known absence.
pub(super) fn with_missing_metadata_update(
    mut update: Document,
    missing_params: Option<&[String]>,
    missing_fp: Option<&str>,
) -> Document {
    if let Some(names) = missing_params {
        if !update.contains_key("$set") {
            update.insert("$set", doc! {});
        }
        let set = update
            .get_document_mut("$set")
            .expect("resource update has a set document");
        set.insert("missing_params", names.to_vec());
        match missing_fp {
            Some(fp) => {
                set.insert("missing_params_fp", fp);
            }
            None => {
                if !update.contains_key("$unset") {
                    update.insert("$unset", doc! {});
                }
                let unset = update
                    .get_document_mut("$unset")
                    .expect("resource update has an unset document");
                unset.insert("missing_params_fp", "");
            }
        }
    } else {
        if !update.contains_key("$unset") {
            update.insert("$unset", doc! {});
        }
        let unset = update
            .get_document_mut("$unset")
            .expect("resource update has an unset document");
        unset.insert("missing_params", "");
        unset.insert("missing_params_fp", "");
    }
    update
}

impl MongoBackend {
    /// Logs the standalone fallback the first time this backend sees it and
    /// again on each change of answer ([`topology_log`], #2258).
    ///
    /// The lines fire at the same transitions as before a transactional answer
    /// was kept (#2308). A write that skips the check records nothing, and a
    /// forgotten answer ([`WriteTopologyMemo::forget_transactional_answer`]) reads
    /// as none, so a standalone answer after it is logged again. A transaction
    /// Bundle's `hello` can now emit the "replica set again" line too.
    fn note_write_topology(&self, now: WriteTopology) {
        match topology_log(self.write_topology.record(now), now) {
            Some(TopologyLog::WritesWithoutTransactions) => tracing::warn!(
                "mongodb answered `hello` as a standalone server: single-resource writes run \
                 without a transaction, so `resources` and `resource_history` are written by \
                 separate commands and a failure between them can leave a version without its \
                 history row; run a replica set (one member is enough) for atomic writes"
            ),
            Some(TopologyLog::WritesInTransactionsAgain) => tracing::info!(
                "mongodb now answers `hello` as a replica set or mongos: single-resource \
                 writes run in a transaction again"
            ),
            None => {}
        }
    }

    /// Starts the transaction a single-resource write (`what`: `"create"`,
    /// `"update"`, `"delete"` or `"restore"`) runs in.
    ///
    /// The order is the one of [`begin_required_bundle_transaction_session`]:
    /// the session, then the topology check (`hello`), then the transaction.
    /// The check is asked until a transactional answer is kept (#2308): a
    /// backend's first write asks, and once the server has answered as a
    /// replica-set member or a mongos, later writes skip it. A standalone answer
    /// is never kept, so a standalone server is asked before every write. Only a
    /// successful answer with neither `setName` nor `msg: "isdbgrid"` is a
    /// standalone server, and only that runs the write without a transaction
    /// (`(None, false)`, the session is dropped; logged by
    /// [`Self::note_write_topology`]). On a deployment with transactions a
    /// failure of the session, of the check or of the transaction start is an
    /// error: a transient one is retried (the check only, briefly) and then
    /// answered as retryable, never a write without a transaction (#2258).
    ///
    /// A kept answer only ever leads to a write in a transaction. A server the
    /// driver reports as unreachable or as a standalone server forgets the kept
    /// answer first (#2411), so a write that starts after that asks. If the
    /// server has lost its transactions since, the write's first transactional
    /// command is refused (see [`Self::unavailable_write_error`]), and a
    /// transaction that cannot start forgets the kept answer here. An outage is
    /// seen at the write's first command, since `start_transaction` sends
    /// nothing, and is answered at once ([`Self::unavailable_write_error`])
    /// instead of being replayed.
    ///
    /// `refused_commit` is the session of the write's previous attempt when its
    /// commit failed ([`RefusedCommitSession`]). The transaction starts on it,
    /// so the replay's first command ends that attempt's server transaction if
    /// it is still open; otherwise a new session is started.
    ///
    /// The `bool` equals `session.is_some()`; it keeps the shape the commit
    /// helpers take.
    async fn begin_single_write_session(
        &self,
        db: &mongodb::Database,
        what: &str,
        refused_commit: Option<ClientSession>,
    ) -> StorageResult<(Option<ClientSession>, bool)> {
        // The session starts before the `hello`, as on the Bundle path.
        // `start_session` sends no command and cannot fail in this driver
        // version, so starting it first adds no failure mode on a standalone
        // server.
        let mut session = match refused_commit {
            Some(session) => session,
            None => db.client().start_session().await.map_err(|e| {
                single_write_setup_error(
                    &format!("Failed to start a MongoDB session for the {what}"),
                    e,
                )
            })?,
        };

        if !self.write_topology.transactional_answer_kept() {
            let checked = super::retry::retry_transient_with(
                &super::retry::SETTINGS_RETRY,
                None,
                "the MongoDB topology check before a single-resource write",
                move || async move { db.run_command(doc! { "hello": 1_i32 }).await },
            )
            .await;
            let topology = single_write_topology(what, checked.result)?;
            self.note_write_topology(topology);
            if topology == WriteTopology::Standalone {
                drop(session);
                return Ok((None, false));
            }
        }

        if let Err(e) = session.start_transaction().await {
            self.write_topology.forget_transactional_answer();
            return Err(single_write_setup_error(
                &format!("Failed to start a MongoDB transaction for the {what}"),
                e,
            ));
        }
        Ok((Some(session), true))
    }

    /// Forgets the kept transactional answer after the server refused a
    /// transaction as an illegal operation (code 20, what a server without
    /// transactions answers, [`ILLEGAL_OPERATION_CODE`]), and logs it once: a
    /// warning when an answer was actually forgotten, a debug line when a write
    /// in flight at the same change finds it already forgotten. `at` is where in the
    /// Bundle attempt it arrived (`failed_entry` is set for an entry, `failed_at` says
    /// `entry`, `ledger` or `commit`), or `None` for a single-resource write.
    fn note_refused_transaction(
        &self,
        what: &str,
        at: Option<FailedAt>,
        detail: &dyn std::fmt::Display,
    ) {
        let forgot = self.write_topology.forget_transactional_answer();
        if forgot {
            tracing::warn!(
                error_code = ILLEGAL_OPERATION_CODE,
                failed_entry = at.and_then(FailedAt::entry),
                failed_at = at.map(FailedAt::place),
                kept_answer_forgotten = forgot,
                "mongodb refused the {what}'s transaction as an illegal operation, as a server \
                 without transactions does: nothing was applied, the request is answered as \
                 retryable, and the next write asks the server again (`hello`): {detail}"
            );
        } else {
            tracing::debug!(
                error_code = ILLEGAL_OPERATION_CODE,
                failed_entry = at.and_then(FailedAt::entry),
                failed_at = at.map(FailedAt::place),
                kept_answer_forgotten = forgot,
                "mongodb refused the {what}'s transaction as an illegal operation, as a server \
                 without transactions does: nothing was applied, the request is answered as \
                 retryable, and the next write asks the server again (`hello`): {detail}"
            );
        }
    }

    /// Forgets the kept transactional answer after a write found no usable
    /// server ([`no_usable_server`]), and logs it once: a warning when an answer
    /// was actually forgotten, a debug line when a write in flight at the same
    /// outage finds it already forgotten. The first write after the outage asks
    /// `hello` again. `at` is where in the Bundle attempt it arrived (the fields of
    /// [`Self::note_refused_transaction`]), or `None` for a single-resource write.
    fn note_no_usable_server(
        &self,
        what: &str,
        at: Option<FailedAt>,
        detail: &dyn std::fmt::Display,
    ) {
        let forgot = self.write_topology.forget_transactional_answer();
        if forgot {
            tracing::warn!(
                failed_entry = at.and_then(FailedAt::entry),
                failed_at = at.map(FailedAt::place),
                kept_answer_forgotten = forgot,
                "mongodb found no usable server for the {what}: nothing was applied, it is \
                 not run again, the request is answered as retryable, and the next write asks \
                 the server's topology again (`hello`): {detail}"
            );
        } else {
            tracing::debug!(
                failed_entry = at.and_then(FailedAt::entry),
                failed_at = at.map(FailedAt::place),
                kept_answer_forgotten = forgot,
                "mongodb found no usable server for the {what}: nothing was applied, it is \
                 not run again, the request is answered as retryable, and the next write asks \
                 the server's topology again (`hello`): {detail}"
            );
        }
    }

    /// The answer of a single-resource write (`what`) that did not run, because
    /// the server refused its transaction as an illegal operation or because it
    /// found no usable server (#2308). Both forget the kept transactional answer
    /// ([`Self::note_refused_transaction`], [`Self::note_no_usable_server`]) and
    /// become a retryable [`BackendError::Unavailable`] (`503` with
    /// `Retry-After`, no driver text). Any other error is returned as it is.
    ///
    /// The write is not replayed and never runs without a transaction: nothing
    /// was applied, and the next write asks `hello` again, so a deployment that
    /// is now a standalone server gets its writes without a transaction (logged,
    /// #2258), one that is a replica set gets them in one, and one that is still
    /// down answers `503` again. A commit whose outcome is unknown carries no
    /// driver error, so it is never mapped here.
    fn unavailable_write_error(&self, what: &str, err: StorageError) -> StorageError {
        if transactions_refused(&err).is_some() {
            self.note_refused_transaction(what, None, &err);
            return write_unavailable(format!(
                "The {what} could not run in a database transaction; retry the request"
            ));
        }
        if let Some(driver) = no_usable_server(&err) {
            self.note_no_usable_server(what, None, driver);
            return write_unavailable(format!(
                "The {what} found no usable database server; the database is temporarily \
                 unavailable; retry the request"
            ));
        }
        err
    }

    /// One attempt at [`ResourceStorage::create`]: the existence check, the
    /// resource, its history row and the search index, in one transaction
    /// where the deployment has them. Driver errors raised in the session
    /// keep their source so [`replay_aborted_writes`] can see an abort.
    ///
    /// `session` receives the attempt's session (`None` without a
    /// transaction), so its caller can abort a failed attempt's transaction
    /// before anything runs next ([`abort_failed_write`], #2307).
    ///
    /// `id_assigned` says [`ResourceStorage::create`] minted `id` itself (a
    /// fresh UUIDv7, never stored before). In a transaction such an attempt
    /// skips the existence check and the search-index delete: no other write
    /// can hold a document or a search row under an id nobody had, and an
    /// earlier attempt of this write that did not commit left nothing behind.
    /// The `resources` identity index still answers a duplicate as
    /// `AlreadyExists`. A client-supplied id keeps both, since rows under it
    /// may survive a write that ran without a transaction (a type-wide purge
    /// removes `resources` before `search_index`), and so does every attempt
    /// without a transaction, which can itself leave such rows.
    #[allow(clippy::too_many_arguments)]
    async fn create_attempt(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        id_assigned: bool,
        resource: &Value,
        fhir_version: FhirVersion,
        session: &mut Option<ClientSession>,
    ) -> StorageResult<ResourceWriteOutcome> {
        tenant.check_permission(Operation::Create, resource_type)?;

        let db = self.get_database().await?;
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        let history = db.collection::<Document>(MongoBackend::RESOURCE_HISTORY_COLLECTION);
        let (begun, transaction_active) = self
            .begin_single_write_session(&db, "create", session.take())
            .await?;
        *session = begun;
        let tenant_id = tenant.tenant_id().as_str();
        // A server-minted id in a transaction: nothing is stored under it yet
        // (see the doc comment above).
        let fresh_insert = transaction_active && id_assigned;

        // Check if resource already exists (including deleted resources).
        let identity_filter = doc! {
            "tenant_id": tenant_id,
            "resource_type": resource_type,
            "id": id,
        };

        let existing = if fresh_insert {
            None
        } else if let Some(active_session) = session.as_mut() {
            resources
                .find_one(identity_filter.clone())
                .session(active_session)
                .await
                .map_err(|e| internal_driver_error("Failed to check existence (session)", e))?
        } else {
            resources
                .find_one(identity_filter)
                .await
                .map_err(|e| read_driver_error("Failed to check existence", e))?
        };

        if existing.is_some() {
            return Err(StorageError::Resource(ResourceError::AlreadyExists {
                resource_type: resource_type.to_string(),
                id: id.to_string(),
            }));
        }

        let search_documents = self.search_index_documents(tenant_id, resource_type, id, resource);
        let payload = value_to_document(resource)?;

        let now = Utc::now();
        let now_bson = chrono_to_bson(now);
        let version_id = "1".to_string();
        let fhir_version_str = fhir_version.as_mime_param().to_string();

        let resource_doc = search_documents.resource_document(doc! {
            "tenant_id": tenant_id,
            "resource_type": resource_type,
            "id": id,
            "version_id": &version_id,
            "data": Bson::Document(payload.clone()),
            "created_at": now_bson,
            "last_updated": now_bson,
            "is_deleted": false,
            "deleted_at": Bson::Null,
            "fhir_version": &fhir_version_str,
        });

        // A WriteConflict here, on the history row or at the commit is replayed
        // (#2300): the rerun's existence check answers AlreadyExists when another
        // write of the same id won, and a server-assigned id has no rival.
        if let Some(active_session) = session.as_mut() {
            resources
                .insert_one(resource_doc)
                .session(active_session)
                .await
                .map_err(|e| {
                    if is_duplicate_key_error(&e) {
                        StorageError::Resource(ResourceError::AlreadyExists {
                            resource_type: resource_type.to_string(),
                            id: id.to_string(),
                        })
                    } else {
                        in_replayed_step(
                            ReplayedStep::ResourceInsert,
                            internal_driver_error("Failed to insert resource (session)", e),
                        )
                    }
                })?;
        } else {
            resources.insert_one(resource_doc).await.map_err(|e| {
                if is_duplicate_key_error(&e) {
                    StorageError::Resource(ResourceError::AlreadyExists {
                        resource_type: resource_type.to_string(),
                        id: id.to_string(),
                    })
                } else {
                    internal_error(format!("Failed to insert resource: {}", e))
                }
            })?;
        }

        let history_doc = doc! {
            "tenant_id": tenant_id,
            "resource_type": resource_type,
            "id": id,
            "version_id": &version_id,
            "data": Bson::Document(payload),
            "created_at": now_bson,
            "last_updated": now_bson,
            "is_deleted": false,
            "deleted_at": Bson::Null,
            "fhir_version": fhir_version_str,
        };

        if let Some(active_session) = session.as_mut() {
            history
                .insert_one(history_doc)
                .session(active_session)
                .await
                .map_err(|e| {
                    in_replayed_step(
                        ReplayedStep::HistoryInsert,
                        internal_driver_error("Failed to insert resource history (session)", e),
                    )
                })?;
        } else {
            history
                .insert_one(history_doc)
                .await
                .map_err(|e| internal_error(format!("Failed to insert resource history: {}", e)))?;
        }

        self.index_resource(
            &db,
            tenant_id,
            resource_type,
            id,
            search_documents,
            fresh_insert,
            session,
        )
        .await
        .map_err(in_search_index_step)?;

        let written = WrittenVersion {
            operation: "create",
            tenant_id,
            resource_type,
            id,
            version_id: &version_id,
            last_updated: now_bson,
            is_deleted: false,
            reloads_search_parameters: resource_type == "SearchParameter"
                && self.tenant_registries().create_affects_overlay(resource),
        };
        self.commit_single_write(&db, session, transaction_active, &written)
            .await
            .map_err(|e| replayed_commit_error("create", e))?;

        // An overlay-affecting SearchParameter write: refresh the stored-param
        // cache (which the per-tenant loader reads) and drop the cached
        // registries. This must run after the commit above: the reload
        // reads the `resources` collection without the session, so while the
        // transaction is still open the write above is invisible to it. Seeded
        // spec copies never affect the overlay (see `create_affects_overlay`),
        // which keeps bulk seeding from triggering an O(n²) reload storm.
        if written.reloads_search_parameters {
            if let Err(e) = self.reload_stored_cache_for_tenant(tenant_id).await {
                tracing::warn!("SearchParameter cache reload failed: {e}");
            }
        }

        Ok(ResourceWriteOutcome {
            id: id.to_string(),
            version_id,
            created_at: now,
            last_updated: now,
            fhir_version,
        })
    }

    /// One attempt at [`ResourceStorage::update`]: the compare-and-swap on
    /// `current`'s version, the history row and the search index, in one
    /// transaction where the deployment has them. A write the server refused
    /// because another writer holds the document comes back as
    /// [`WriteAttemptError::Conflict`] rather than as an `Internal` error. A
    /// `WriteConflict` on the history row or at the commit is not one: it is
    /// marked ([`ReplayedStep`]) and replayed (#2342).
    ///
    /// `session` receives the attempt's session (`None` without a
    /// transaction), so its caller can abort a failed attempt's transaction
    /// before anything runs next ([`abort_failed_write`], #2307).
    async fn update_attempt(
        &self,
        tenant: &TenantContext,
        current: &StoredResource,
        resource: &Value,
        session: &mut Option<ClientSession>,
    ) -> Result<ResourceWriteOutcome, WriteAttemptError> {
        let resource_type = current.resource_type();
        tenant.check_permission(Operation::Update, resource_type)?;

        let db = self.get_database().await?;
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        let history = db.collection::<Document>(MongoBackend::RESOURCE_HISTORY_COLLECTION);
        let (begun, transaction_active) = self
            .begin_single_write_session(&db, "update", session.take())
            .await?;
        *session = begun;
        let tenant_id = tenant.tenant_id().as_str();
        let id = current.id();

        let current_filter = doc! {
            "tenant_id": tenant_id,
            "resource_type": resource_type,
            "id": id,
            "is_deleted": false,
        };

        let maybe_existing = if let Some(active_session) = session.as_mut() {
            resources
                .find_one(current_filter.clone())
                .session(active_session)
                .await
                .map_err(|e| {
                    WriteAttemptError::driver("Failed to load current resource (session)", e)
                })?
        } else {
            resources
                .find_one(current_filter)
                .await
                .map_err(|e| read_driver_error("Failed to load current resource", e))?
        };

        let Some(existing_doc) = maybe_existing else {
            return Err(StorageError::Resource(ResourceError::NotFound {
                resource_type: resource_type.to_string(),
                id: id.to_string(),
            })
            .into());
        };

        let actual_version = existing_doc
            .get_str("version_id")
            .map_err(|e| internal_error(format!("Missing current version: {}", e)))?
            .to_string();

        if actual_version != current.version_id() {
            return Err(
                StorageError::Concurrency(ConcurrencyError::VersionConflict {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                    expected_version: current.version_id().to_string(),
                    actual_version,
                })
                .into(),
            );
        }

        let new_version = next_version(current.version_id())?;

        let search_documents = self.search_index_documents(tenant_id, resource_type, id, resource);
        let payload = value_to_document(resource)?;

        let now = Utc::now();
        let now_bson = chrono_to_bson(now);
        let fhir_version = current.fhir_version();
        let fhir_version_str = fhir_version.as_mime_param().to_string();

        let update_filter = doc! {
            "tenant_id": tenant_id,
            "resource_type": resource_type,
            "id": id,
            "version_id": current.version_id(),
            "is_deleted": false,
        };
        let update_doc = search_documents.resource_update(doc! {
            "$set": {
                "version_id": &new_version,
                "data": Bson::Document(payload.clone()),
                "last_updated": now_bson,
                "is_deleted": false,
                "deleted_at": Bson::Null,
                "fhir_version": &fhir_version_str,
            }
        });

        let update_result = if let Some(active_session) = session.as_mut() {
            resources
                .update_one(update_filter.clone(), update_doc.clone())
                .session(active_session)
                .await
                .map_err(|e| WriteAttemptError::driver("Failed to update resource (session)", e))?
        } else {
            resources
                .update_one(update_filter, update_doc)
                .await
                .map_err(|e| internal_error(format!("Failed to update resource: {}", e)))?
        };

        if update_result.matched_count == 0 {
            let latest = resources
                .find_one(doc! {
                    "tenant_id": tenant_id,
                    "resource_type": resource_type,
                    "id": id,
                })
                .await
                .map_err(|e| read_driver_error("Failed to reload version conflict state", e))?;

            let actual = latest
                .as_ref()
                .and_then(|d| d.get_str("version_id").ok())
                .unwrap_or("unknown")
                .to_string();

            return Err(
                StorageError::Concurrency(ConcurrencyError::VersionConflict {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                    expected_version: current.version_id().to_string(),
                    actual_version: actual,
                })
                .into(),
            );
        }

        let created_at = extract_created_at(&existing_doc, now);

        let history_doc = doc! {
            "tenant_id": tenant_id,
            "resource_type": resource_type,
            "id": id,
            "version_id": &new_version,
            "data": Bson::Document(payload),
            "created_at": chrono_to_bson(created_at),
            "last_updated": now_bson,
            "is_deleted": false,
            "deleted_at": Bson::Null,
            "fhir_version": fhir_version_str,
        };

        // The update already holds the resource document (its compare-and-swap
        // ran first in this transaction), so a WriteConflict here or at its
        // commit names no winner; it is replayed and the rerun's version check
        // decides (#2342).
        if let Some(active_session) = session.as_mut() {
            history
                .insert_one(history_doc)
                .session(active_session)
                .await
                .map_err(|e| {
                    in_replayed_step(
                        ReplayedStep::HistoryInsert,
                        internal_driver_error("Failed to insert updated history row (session)", e),
                    )
                })?;
        } else {
            history.insert_one(history_doc).await.map_err(|e| {
                internal_error(format!("Failed to insert updated history row: {}", e))
            })?;
        }

        self.index_resource(
            &db,
            tenant_id,
            resource_type,
            id,
            search_documents,
            false,
            session,
        )
        .await
        .map_err(in_search_index_step)?;

        let written = WrittenVersion {
            operation: "update",
            tenant_id,
            resource_type,
            id,
            version_id: &new_version,
            last_updated: now_bson,
            is_deleted: false,
            reloads_search_parameters: resource_type == "SearchParameter",
        };
        self.commit_single_write(&db, session, transaction_active, &written)
            .await
            .map_err(|e| WriteAttemptError::Storage(replayed_commit_error("update", e)))?;

        // A SearchParameter update may change a tenant's overlay (status flips,
        // expression edits): refresh the stored-param cache and drop registries.
        // This must run after the commit above: the reload reads the
        // `resources` collection without the session, so it cannot observe the
        // update while the transaction is still open.
        if written.reloads_search_parameters {
            if let Err(e) = self.reload_stored_cache_for_tenant(tenant_id).await {
                tracing::warn!("SearchParameter cache reload failed: {e}");
            }
        }

        Ok(ResourceWriteOutcome {
            id: id.to_string(),
            version_id: new_version,
            created_at,
            last_updated: now,
            fhir_version,
        })
    }

    /// The version of the live (not deleted) resource, read outside any
    /// session — what a write that just lost a race reports as the version it
    /// lost to.
    async fn live_version(
        &self,
        resources: &Collection<Document>,
        tenant_id: &str,
        resource_type: &str,
        id: &str,
    ) -> StorageResult<Option<String>> {
        let live = resources
            .find_one(doc! {
                "tenant_id": tenant_id,
                "resource_type": resource_type,
                "id": id,
                "is_deleted": false,
            })
            .await
            .map_err(|e| read_driver_error("Failed to reload current version", e))?;
        Ok(live.and_then(|d| d.get_str("version_id").ok().map(str::to_string)))
    }

    /// Soft-deletes a resource, optionally only at `expected_version`
    /// ([`ResourceStorage::delete`] / [`ResourceStorage::delete_versioned`]).
    ///
    /// The tombstone `update_one` carries the version in its filter, so the
    /// comparison and the delete are one conditional write whether or not the
    /// deployment supports transactions. `expected_version` is checked against
    /// the document that filter is then built from: a `DELETE` with `If-Match`
    /// used to be evaluated above this layer against an earlier read and then
    /// deleted whatever version was current by the time it got here (#1404).
    ///
    /// Two retries nest here. [`replay_aborted_writes`] runs the whole thing
    /// again when the server aborts it for a reason other than a lost race (a
    /// `WriteConflict` on its history row or at its commit is one, #2342), and
    /// inside each of those runs an unconditional delete that lost a race gets
    /// its one extra attempt. So an unconditional delete makes at most
    /// `2 * WRITE_ABORT_RETRY.max_attempts` attempts, or
    /// `2 * CATALOG_OR_LOCK_ABORT_RETRY.max_attempts` when the aborts are
    /// catalog changes or lock timeouts (#2267), which needs a lost race and an
    /// abort on every run. The 12 s clock of those aborts counts a run's inner
    /// attempts and the 25 ms between them as the run's own time, so the
    /// nesting does not lengthen the bound.
    async fn soft_delete(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        expected_version: Option<&str>,
    ) -> StorageResult<()> {
        let refused_commit = &RefusedCommitSession::default();
        replay_aborted_writes("delete", move || async move {
            let mut retried = false;
            loop {
                let mut session = refused_commit.take();
                let attempt = self
                    .soft_delete_attempt(tenant, resource_type, id, expected_version, &mut session)
                    .await;
                let attempt = abort_failed_write(
                    &mut session,
                    attempt,
                    WriteAttemptError::aborts_transaction,
                )
                .await;
                refused_commit.keep_after(&attempt, &mut session);
                let conflict = match attempt {
                    Ok(()) => return Ok(()),
                    Err(WriteAttemptError::Storage(e)) => return Err(e),
                    Err(WriteAttemptError::Conflict(e)) => e,
                };

                // ONE more attempt, and only for a delete with no precondition:
                // "delete whatever is current" means the same thing after the
                // other writer commits, which is the driver's recommended
                // handling of a lost race. A delete that names a version is
                // never run again — the writer it lost to has moved the
                // resource on, and the client must see that
                // (`VersionConflict` -> 409).
                if expected_version.is_none() && !retried {
                    retried = true;
                    tracing::debug!(
                        resource_type,
                        id,
                        error = %conflict,
                        "MongoDB write conflict on an unconditional delete; retrying once"
                    );
                    tokio::time::sleep(WRITE_CONFLICT_RETRY_DELAY).await;
                    continue;
                }

                return Err(self
                    .lost_race(
                        tenant,
                        resource_type,
                        id,
                        expected_version.unwrap_or("unknown"),
                        &conflict,
                    )
                    .await);
            }
        })
        .await
        .map_err(|err| self.unavailable_write_error("delete", err))
    }

    /// Reports a write the server refused with `WriteConflict` as the
    /// concurrency error it is: `VersionConflict` against whatever is live now,
    /// or `NotFound` when the winner was a delete. The winner may not have
    /// committed yet, in which case the live version still reads as the
    /// expected one and is reported as `unknown` rather than as a conflict of a
    /// version with itself. A failure of this read must not turn a 409 back
    /// into a 500, so it degrades to `unknown` too.
    async fn lost_race(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        expected_version: &str,
        conflict: &MongoError,
    ) -> StorageError {
        tracing::debug!(
            resource_type,
            id,
            expected_version,
            error = %conflict,
            "MongoDB write conflict: a concurrent writer won"
        );

        let live = match self.get_database().await {
            Ok(db) => {
                let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
                self.live_version(&resources, tenant.tenant_id().as_str(), resource_type, id)
                    .await
            }
            Err(e) => Err(e),
        };

        match live {
            Ok(None) => StorageError::Resource(ResourceError::NotFound {
                resource_type: resource_type.to_string(),
                id: id.to_string(),
            }),
            Ok(Some(actual)) if actual != expected_version => {
                StorageError::Concurrency(ConcurrencyError::VersionConflict {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                    expected_version: expected_version.to_string(),
                    actual_version: actual,
                })
            }
            Ok(Some(_)) | Err(_) => StorageError::Concurrency(ConcurrencyError::VersionConflict {
                resource_type: resource_type.to_string(),
                id: id.to_string(),
                expected_version: expected_version.to_string(),
                actual_version: "unknown".to_string(),
            }),
        }
    }

    /// One attempt at [`Self::soft_delete`]; see [`Self::update_attempt`].
    ///
    /// `session` receives the attempt's session (`None` without a
    /// transaction), so its caller can abort a failed attempt's transaction
    /// before anything runs next ([`abort_failed_write`], #2307).
    async fn soft_delete_attempt(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        expected_version: Option<&str>,
        session: &mut Option<ClientSession>,
    ) -> Result<(), WriteAttemptError> {
        tenant.check_permission(Operation::Delete, resource_type)?;

        let db = self.get_database().await?;
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        let history = db.collection::<Document>(MongoBackend::RESOURCE_HISTORY_COLLECTION);
        let (begun, transaction_active) = self
            .begin_single_write_session(&db, "delete", session.take())
            .await?;
        *session = begun;
        let tenant_id = tenant.tenant_id().as_str();

        let delete_lookup_filter = doc! {
            "tenant_id": tenant_id,
            "resource_type": resource_type,
            "id": id,
            "is_deleted": false,
        };

        let maybe_existing = if let Some(active_session) = session.as_mut() {
            resources
                .find_one(delete_lookup_filter.clone())
                .session(active_session)
                .await
                .map_err(|e| {
                    WriteAttemptError::driver("Failed to check resource before delete (session)", e)
                })?
        } else {
            resources
                .find_one(delete_lookup_filter)
                .await
                .map_err(|e| read_driver_error("Failed to check resource before delete", e))?
        };

        let Some(existing_doc) = maybe_existing else {
            return Err(StorageError::Resource(ResourceError::NotFound {
                resource_type: resource_type.to_string(),
                id: id.to_string(),
            })
            .into());
        };

        let current_version = existing_doc
            .get_str("version_id")
            .map_err(|e| internal_error(format!("Missing current version: {}", e)))?
            .to_string();
        if let Some(expected) = expected_version
            && expected != current_version
        {
            return Err(
                StorageError::Concurrency(ConcurrencyError::VersionConflict {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                    expected_version: expected.to_string(),
                    actual_version: current_version,
                })
                .into(),
            );
        }
        let new_version = next_version(&current_version)?;

        let payload = existing_doc
            .get_document("data")
            .map_err(|e| internal_error(format!("Missing resource payload: {}", e)))?
            .clone();
        let fhir_version = existing_doc
            .get_str("fhir_version")
            .unwrap_or("4.0")
            .to_string();
        let created_at = extract_created_at(&existing_doc, Utc::now());

        let now = Utc::now();
        let now_bson = chrono_to_bson(now);

        let delete_update_filter = doc! {
            "tenant_id": tenant_id,
            "resource_type": resource_type,
            "id": id,
            "version_id": &current_version,
            "is_deleted": false,
        };
        let delete_update_doc = doc! {
            "$set": {
                "version_id": &new_version,
                "is_deleted": true,
                "missing_params": Bson::Array(Vec::new()),
                "deleted_at": now_bson,
                "last_updated": now_bson,
            }
        };

        let update_result = if let Some(active_session) = session.as_mut() {
            resources
                .update_one(delete_update_filter.clone(), delete_update_doc.clone())
                .session(active_session)
                .await
                .map_err(|e| {
                    WriteAttemptError::driver("Failed to soft-delete resource (session)", e)
                })?
        } else {
            resources
                .update_one(delete_update_filter, delete_update_doc)
                .await
                .map_err(|e| internal_error(format!("Failed to soft-delete resource: {}", e)))?
        };

        if update_result.matched_count == 0 {
            // A writer got in after the read above (only possible without a
            // transaction). A versioned delete says which way it lost.
            if let Some(expected) = expected_version
                && let Some(actual) = self
                    .live_version(&resources, tenant_id, resource_type, id)
                    .await?
            {
                return Err(
                    StorageError::Concurrency(ConcurrencyError::VersionConflict {
                        resource_type: resource_type.to_string(),
                        id: id.to_string(),
                        expected_version: expected.to_string(),
                        actual_version: actual,
                    })
                    .into(),
                );
            }
            return Err(StorageError::Resource(ResourceError::NotFound {
                resource_type: resource_type.to_string(),
                id: id.to_string(),
            })
            .into());
        }

        let history_doc = doc! {
            "tenant_id": tenant_id,
            "resource_type": resource_type,
            "id": id,
            "version_id": &new_version,
            "data": Bson::Document(payload),
            "created_at": chrono_to_bson(created_at),
            "last_updated": now_bson,
            "is_deleted": true,
            "deleted_at": now_bson,
            "fhir_version": fhir_version,
        };

        // The delete already holds the resource document (its compare-and-swap
        // ran first in this transaction), so a WriteConflict here or at its
        // commit names no winner; it is replayed and the rerun's version check
        // decides (#2342).
        if let Some(active_session) = session.as_mut() {
            history
                .insert_one(history_doc)
                .session(active_session)
                .await
                .map_err(|e| {
                    in_replayed_step(
                        ReplayedStep::HistoryInsert,
                        internal_driver_error("Failed to insert deletion history row (session)", e),
                    )
                })?;
        } else {
            history.insert_one(history_doc).await.map_err(|e| {
                internal_error(format!("Failed to insert deletion history row: {}", e))
            })?;
        }

        self.delete_search_index(&db, tenant_id, resource_type, id, session)
            .await
            .map_err(in_search_index_step)?;

        let written = WrittenVersion {
            operation: "delete",
            tenant_id,
            resource_type,
            id,
            version_id: &new_version,
            last_updated: now_bson,
            is_deleted: true,
            reloads_search_parameters: resource_type == "SearchParameter",
        };
        self.commit_single_write(&db, session, transaction_active, &written)
            .await
            .map_err(|e| WriteAttemptError::Storage(replayed_commit_error("delete", e)))?;

        // A SearchParameter delete may remove a tenant's overlay entry: refresh
        // the stored-param cache and drop registries. This must run after the
        // commit above: the reload reads the `resources` collection
        // without the session, so it cannot observe the delete while the
        // transaction is still open.
        if written.reloads_search_parameters {
            if let Err(e) = self.reload_stored_cache_for_tenant(tenant_id).await {
                tracing::warn!("SearchParameter cache reload failed: {e}");
            }
        }

        Ok(())
    }

    /// Brings a soft-deleted resource back to life with new content.
    ///
    /// FHIR permits a deleted resource to be restored by a subsequent update
    /// ([http.html#delete](https://hl7.org/fhir/http.html#delete)), so a `PUT`
    /// onto a deleted id must succeed instead of failing with `Gone`. The
    /// restored resource continues the existing version chain (the deletion
    /// record keeps its version, the restore gets the next one) and keeps the
    /// FHIR version the resource was originally stored under.
    ///
    /// The write is a compare-and-swap on the tombstone's version, so a lost
    /// race reports `VersionConflict` (with the version actually stored) and
    /// `create_or_update` retries from a fresh read. Returns `NotFound` only
    /// if no document is present at all — the caller has already established
    /// a tombstone exists, so either only happens under a concurrent write.
    ///
    /// The attempt is run again when the server aborts it for a reason other
    /// than a lost race ([`replay_aborted_writes`]), also after a
    /// `WriteConflict` on its history row or commit (#2300).
    async fn restore_deleted(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        resource: Value,
    ) -> StorageResult<StoredResource> {
        let mut resource = resource;
        ensure_resource_identity(resource_type, id, &mut resource);
        let refused_commit = RefusedCommitSession::default();
        let replayed = replay_aborted_writes("restore", || async {
            let mut session = refused_commit.take();
            let attempt = self
                .restore_attempt(tenant, resource_type, id, &resource, &mut session)
                .await;
            let attempt = abort_failed_write(&mut session, attempt, aborts_failed_write).await;
            refused_commit.keep_after(&attempt, &mut session);
            attempt
        });
        let outcome =
            commit_deadline::single_write_scope(self.config().single_write_deadline, replayed)
                .await
                .map_err(|err| self.unavailable_write_error("restore", err))?;
        Ok(outcome.into_resource(tenant, resource_type, resource))
    }

    /// One attempt at [`Self::restore_deleted`]; see [`Self::create_attempt`].
    /// Returns `NotFound` if no deleted document is present — the caller has
    /// already established one exists, so that only happens under a concurrent
    /// write.
    ///
    /// `session` receives the attempt's session (`None` without a
    /// transaction), so its caller can abort a failed attempt's transaction
    /// before anything runs next ([`abort_failed_write`], #2307).
    async fn restore_attempt(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        resource: &Value,
        session: &mut Option<ClientSession>,
    ) -> StorageResult<ResourceWriteOutcome> {
        tenant.check_permission(Operation::Update, resource_type)?;

        let db = self.get_database().await?;
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        let history = db.collection::<Document>(MongoBackend::RESOURCE_HISTORY_COLLECTION);
        let (begun, transaction_active) = self
            .begin_single_write_session(&db, "restore", session.take())
            .await?;
        *session = begun;
        let tenant_id = tenant.tenant_id().as_str();

        let deleted_filter = doc! {
            "tenant_id": tenant_id,
            "resource_type": resource_type,
            "id": id,
            "is_deleted": true,
        };

        let maybe_deleted = if let Some(active_session) = session.as_mut() {
            resources
                .find_one(deleted_filter.clone())
                .session(active_session)
                .await
                .map_err(|e| {
                    internal_driver_error("Failed to read deleted resource (session)", e)
                })?
        } else {
            resources
                .find_one(deleted_filter)
                .await
                .map_err(|e| read_driver_error("Failed to read deleted resource", e))?
        };

        let Some(deleted_doc) = maybe_deleted else {
            return Err(StorageError::Resource(ResourceError::NotFound {
                resource_type: resource_type.to_string(),
                id: id.to_string(),
            }));
        };

        let deleted_version = deleted_doc
            .get_str("version_id")
            .map_err(|e| internal_error(format!("Missing current version: {}", e)))?
            .to_string();
        let new_version = next_version(&deleted_version)?;

        // The restore keeps the FHIR version the resource was stored under.
        let fhir_version_str = deleted_doc
            .get_str("fhir_version")
            .unwrap_or("4.0")
            .to_string();
        let fhir_version = FhirVersion::from_storage(&fhir_version_str)
            .unwrap_or_else(helios_fhir::FhirVersion::default_enabled);

        let search_documents = self.search_index_documents(tenant_id, resource_type, id, resource);
        let payload = value_to_document(resource)?;

        let now = Utc::now();
        let now_bson = chrono_to_bson(now);
        let created_at = extract_created_at(&deleted_doc, now);

        let restore_filter = doc! {
            "tenant_id": tenant_id,
            "resource_type": resource_type,
            "id": id,
            "version_id": &deleted_version,
            "is_deleted": true,
        };
        let restore_doc = search_documents.resource_update(doc! {
            "$set": {
                "version_id": &new_version,
                "data": Bson::Document(payload.clone()),
                "last_updated": now_bson,
                "is_deleted": false,
                "deleted_at": Bson::Null,
            }
        });

        let update_result = if let Some(active_session) = session.as_mut() {
            match resources
                .update_one(restore_filter.clone(), restore_doc.clone())
                .session(active_session)
                .await
            {
                Ok(result) => result,
                Err(e) => {
                    match WriteAttemptError::driver("Failed to restore resource (session)", e) {
                        // Inside a transaction a racing restore does not queue
                        // behind the winner: it fails at once with `WriteConflict`.
                        // That is the same lost CAS as a zero-match below, so give
                        // the winner a moment to commit and report it the same way
                        // — `create_or_update` retries it from a fresh read —
                        // instead of as a 500.
                        WriteAttemptError::Conflict(conflict) => {
                            tracing::debug!(
                                resource_type,
                                id,
                                error = %conflict,
                                "MongoDB write conflict on restore: a concurrent writer won"
                            );
                            abort_attempt_transaction(session).await;
                            tokio::time::sleep(WRITE_CONFLICT_RETRY_DELAY).await;
                            let actual = resources
                                .find_one(doc! {
                                    "tenant_id": tenant_id,
                                    "resource_type": resource_type,
                                    "id": id,
                                })
                                .await
                                .map_err(|e| {
                                    read_driver_error("Failed to get current version", e)
                                })?;
                            return Err(crate::core::restore_cas_miss(
                                resource_type,
                                id,
                                deleted_version,
                                actual
                                    .map(|doc| doc.get_str("version_id").unwrap_or("").to_string()),
                            ));
                        }
                        WriteAttemptError::Storage(e) => return Err(e),
                    }
                }
            }
        } else {
            resources
                .update_one(restore_filter, restore_doc)
                .await
                .map_err(|e| internal_error(format!("Failed to restore resource: {}", e)))?
        };

        if update_result.matched_count == 0 {
            // The tombstone the read observed is gone. A concurrent PUT
            // restored it (a live document now) or restored and re-deleted it
            // (a newer tombstone) — the same fact for the caller, so the
            // re-read does not filter on `is_deleted`: any document is a
            // conflict `create_or_update` retries from a fresh read; none at
            // all is a hard delete.
            let current_filter = doc! {
                "tenant_id": tenant_id,
                "resource_type": resource_type,
                "id": id,
            };
            let actual = if let Some(active_session) = session.as_mut() {
                resources
                    .find_one(current_filter)
                    .session(active_session)
                    .await
                    .map_err(|e| {
                        internal_driver_error("Failed to get current version (session)", e)
                    })?
            } else {
                resources
                    .find_one(current_filter)
                    .await
                    .map_err(|e| read_driver_error("Failed to get current version", e))?
            };

            return Err(crate::core::restore_cas_miss(
                resource_type,
                id,
                deleted_version,
                actual.map(|doc| doc.get_str("version_id").unwrap_or("").to_string()),
            ));
        }

        let history_doc = doc! {
            "tenant_id": tenant_id,
            "resource_type": resource_type,
            "id": id,
            "version_id": &new_version,
            "data": Bson::Document(payload),
            "created_at": chrono_to_bson(created_at),
            "last_updated": now_bson,
            "is_deleted": false,
            "deleted_at": Bson::Null,
            "fhir_version": fhir_version_str,
        };

        // The restore already holds the resource document, so a WriteConflict
        // here or at its commit names no winner; it is replayed and the rerun's
        // tombstone read decides (#2300).
        if let Some(active_session) = session.as_mut() {
            history
                .insert_one(history_doc)
                .session(active_session)
                .await
                .map_err(|e| {
                    in_replayed_step(
                        ReplayedStep::HistoryInsert,
                        internal_driver_error("Failed to insert restore history row (session)", e),
                    )
                })?;
        } else {
            history.insert_one(history_doc).await.map_err(|e| {
                internal_error(format!("Failed to insert restore history row: {}", e))
            })?;
        }

        // The delete dropped the search index entries; rebuild them for the
        // resource that is live again (`index_resource` clears stale rows first).
        self.index_resource(
            &db,
            tenant_id,
            resource_type,
            id,
            search_documents,
            false,
            session,
        )
        .await
        .map_err(in_search_index_step)?;

        let written = WrittenVersion {
            operation: "restore",
            tenant_id,
            resource_type,
            id,
            version_id: &new_version,
            last_updated: now_bson,
            is_deleted: false,
            reloads_search_parameters: resource_type == "SearchParameter",
        };
        self.commit_single_write(&db, session, transaction_active, &written)
            .await
            .map_err(|e| replayed_commit_error("restore", e))?;

        // A restored SearchParameter re-enters a tenant's overlay: refresh the
        // stored-param cache and drop registries. This must run after the
        // commit above: the reload reads the `resources` collection
        // without the session, so it cannot observe the restore while the
        // transaction is still open.
        if written.reloads_search_parameters {
            if let Err(e) = self.reload_stored_cache_for_tenant(tenant_id).await {
                tracing::warn!("SearchParameter cache reload failed: {e}");
            }
        }

        Ok(ResourceWriteOutcome {
            id: id.to_string(),
            version_id: new_version,
            created_at,
            last_updated: now,
            fhir_version,
        })
    }

    /// The `search_index`/`search_index_contained` documents one resource
    /// contributes — every value the extractor yields, split by destination
    /// collection, with no I/O of its own.
    ///
    /// Split out of [`Self::index_resource`] so the batched bulk-submit ingest
    /// (#1000) can build a whole batch's index documents and write them in one
    /// `insert_many`, instead of one `insert_many` per resource. Both callers
    /// therefore index a resource identically by construction.
    pub(super) fn search_index_documents(
        &self,
        tenant_id: &str,
        resource_type: &str,
        resource_id: &str,
        resource: &Value,
    ) -> SearchIndexDocuments {
        if self.is_search_offloaded() {
            return SearchIndexDocuments::default();
        }
        self.search_index_documents_checked(tenant_id, resource_type, resource_id, resource)
            .0
    }

    /// Index documents plus any extraction failures for reindex reporting.
    /// Successful parameters retain their rows when another parameter fails;
    /// whole-resource extraction failures use minimal fallback rows.
    pub(super) fn search_index_documents_checked(
        &self,
        tenant_id: &str,
        resource_type: &str,
        resource_id: &str,
        resource: &Value,
    ) -> (SearchIndexDocuments, ExtractionReport) {
        let extractor = self.tenant_extractor(tenant_id);
        let (own, mut missing_params, report) = match extractor
            .extract_with_missing(resource, resource_type)
        {
            Ok(extraction) => {
                let mut own = extraction
                    .values
                    .iter()
                    .filter_map(|value| {
                        self.build_search_index_document(
                            tenant_id,
                            resource_type,
                            resource_id,
                            value,
                        )
                    })
                    .collect::<Vec<_>>();
                // The quantity row of a token+quantity composite group carries
                // its group's codes (`idx_search_composite_tuple_qty_v2`). Only
                // two-component composites: no longer one is read that way.
                let pairs: HashSet<&str> = extraction
                    .values
                    .iter()
                    .filter(|value| value.composite_arity == Some(2))
                    .map(|value| value.param_name.as_str())
                    .collect();
                super::composite_search::stamp_tuple_codes(&mut own, |param| pairs.contains(param));
                // A parameter whose values all failed to build a row (an
                // unparseable date, a Period end that is not a date) is as
                // absent as one that extracted nothing: without this it would
                // match neither `:missing=true` nor `:missing=false` (#2000).
                let missing = self.config().missing_metadata.then(|| {
                    extraction
                        .missing
                        .into_iter()
                        .map(|parameter| parameter.name)
                        .chain(
                            extraction
                                .present
                                .into_iter()
                                .filter(|parameter| {
                                    !own.iter().any(|row| row_marks_present(row, parameter))
                                })
                                .map(|parameter| parameter.name),
                        )
                        .filter(|name| super::search_impl::records_missing_metadata(name))
                        .collect::<Vec<_>>()
                });
                let report = if extraction.failures.is_empty() {
                    ExtractionReport::Clean
                } else {
                    ExtractionReport::FailedParameters(extraction.failures)
                };
                (own, missing, report)
            }
            Err(e) => {
                tracing::warn!(
                    "Search extraction failed for {}/{}: {}. Using minimal fallback index values.",
                    resource_type,
                    resource_id,
                    e
                );
                (
                    self.index_minimal_fallback_documents(
                        tenant_id,
                        resource_type,
                        resource_id,
                        resource,
                    ),
                    None,
                    ExtractionReport::FailedResource(format!(
                        "Search parameter extraction failed: {e}"
                    )),
                )
            }
        };
        if let Some(names) = &mut missing_params {
            names.sort_unstable();
            names.dedup();
        }
        let missing_fp = missing_params
            .is_some()
            .then(|| self.stamp_missing_fingerprint(tenant_id, resource_type));

        // Also index any contained resources for `_contained` search, into
        // their own collection (`search_index_contained`) rather than mixed
        // into `own`. These rows share the container's
        // (resource_type, resource_id) — so the delete-by-(type,id) that
        // precedes a re-index cleans them too — and carry the contained
        // resource's type and local id.
        let mut contained = Vec::new();
        for c in self.tenant_extractor(tenant_id).extract_contained(resource) {
            for value in &c.values {
                if let Some(d) = self.build_contained_index_document(
                    tenant_id,
                    resource_type,
                    resource_id,
                    &c.contained_type,
                    &c.local_id,
                    value,
                ) {
                    contained.push(d);
                }
            }
        }

        (
            SearchIndexDocuments {
                own,
                contained,
                missing_params,
                missing_fp,
            },
            report,
        )
    }

    /// Replaces `resource_id`'s search rows with `docs`. `fresh_insert` skips
    /// the delete of the old rows: only a create in a transaction of an id it
    /// minted passes it ([`Self::create_attempt`]), where there are none.
    #[allow(clippy::too_many_arguments)]
    async fn index_resource(
        &self,
        db: &mongodb::Database,
        tenant_id: &str,
        resource_type: &str,
        resource_id: &str,
        docs: SearchIndexDocuments,
        fresh_insert: bool,
        session: &mut Option<ClientSession>,
    ) -> StorageResult<()> {
        if self.is_search_offloaded() {
            return Ok(());
        }

        if !fresh_insert {
            self.delete_search_index(db, tenant_id, resource_type, resource_id, session)
                .await?;
        }

        if docs.is_empty() {
            return Ok(());
        }

        self.insert_search_index_documents(db, docs, session.as_mut())
            .await
    }

    /// Runs `insert_many(docs)` on `collection` through `session` when given,
    /// skipping the call entirely when `docs` is empty. Shared by
    /// [`Self::insert_search_index_documents`]'s two collection inserts so
    /// they read alike.
    async fn insert_indexed_docs(
        collection: &Collection<Document>,
        docs: Vec<Document>,
        session: &mut Option<&mut ClientSession>,
        error_prefix: &str,
    ) -> StorageResult<()> {
        if docs.is_empty() {
            return Ok(());
        }

        if let Some(active_session) = session.as_mut() {
            collection
                .insert_many(docs)
                .session(&mut **active_session)
                .await
                .map_err(|e| internal_driver_error(error_prefix, e))?;
        } else {
            collection
                .insert_many(docs)
                .await
                .map_err(|e| internal_driver_error(error_prefix, e))?;
        }

        Ok(())
    }

    /// Inserts one resource's [`SearchIndexDocuments`]: `own` rows into
    /// `search_index`, `contained` rows into `search_index_contained`, each
    /// only when non-empty, through `session` when given. Used by every
    /// insert path so a resource's own rows and its contained rows land in
    /// the right collection by construction.
    async fn insert_search_index_documents(
        &self,
        db: &mongodb::Database,
        docs: SearchIndexDocuments,
        session: Option<&mut ClientSession>,
    ) -> StorageResult<()> {
        let mut session = session;

        let own_collection = db.collection::<Document>(MongoBackend::SEARCH_INDEX_COLLECTION);
        Self::insert_indexed_docs(
            &own_collection,
            docs.own,
            &mut session,
            "Failed to insert search index entries",
        )
        .await?;

        let contained_collection =
            db.collection::<Document>(MongoBackend::SEARCH_INDEX_CONTAINED_COLLECTION);
        Self::insert_indexed_docs(
            &contained_collection,
            docs.contained,
            &mut session,
            "Failed to insert search_index_contained entries",
        )
        .await?;

        Ok(())
    }

    /// Runs `delete_many(filter)` on `collection` through `session` when
    /// given. Shared by [`Self::delete_search_index_rows_for`]'s two
    /// collection deletes so they read alike (and alongside
    /// [`Self::insert_indexed_docs`]).
    async fn delete_indexed_docs(
        collection: &Collection<Document>,
        filter: Document,
        session: &mut Option<&mut ClientSession>,
        error_prefix: &str,
    ) -> StorageResult<()> {
        if let Some(active_session) = session.as_mut() {
            collection
                .delete_many(filter)
                .session(&mut **active_session)
                .await
                .map_err(|e| internal_driver_error(error_prefix, e))?;
        } else {
            collection
                .delete_many(filter)
                .await
                .map_err(|e| internal_driver_error(error_prefix, e))?;
        }

        Ok(())
    }

    /// Deletes rows matching `{tenant_id, resource_type, resource_id:
    /// id_filter}` from `search_index` and then `search_index_contained`,
    /// through `session` when given. `id_filter` is either a single id
    /// (`Bson::String`) or an `$in` filter over multiple ids. Used by every
    /// delete path so a resource's own rows and its contained rows are
    /// removed together by construction.
    async fn delete_search_index_rows_for(
        &self,
        db: &mongodb::Database,
        tenant_id: &str,
        resource_type: &str,
        id_filter: Bson,
        session: Option<&mut ClientSession>,
    ) -> StorageResult<()> {
        let mut session = session;
        let filter = doc! {
            "tenant_id": tenant_id,
            "resource_type": resource_type,
            "resource_id": id_filter,
        };

        let own_collection = db.collection::<Document>(MongoBackend::SEARCH_INDEX_COLLECTION);
        Self::delete_indexed_docs(
            &own_collection,
            filter.clone(),
            &mut session,
            "Failed to delete search index entries",
        )
        .await?;

        let contained_collection =
            db.collection::<Document>(MongoBackend::SEARCH_INDEX_CONTAINED_COLLECTION);
        Self::delete_indexed_docs(
            &contained_collection,
            filter,
            &mut session,
            "Failed to delete search_index_contained entries",
        )
        .await?;

        Ok(())
    }

    pub(crate) async fn delete_search_index(
        &self,
        db: &mongodb::Database,
        tenant_id: &str,
        resource_type: &str,
        resource_id: &str,
        session: &mut Option<ClientSession>,
    ) -> StorageResult<()> {
        if self.is_search_offloaded() {
            return Ok(());
        }

        self.delete_search_index_rows_for(
            db,
            tenant_id,
            resource_type,
            Bson::String(resource_id.to_string()),
            session.as_mut(),
        )
        .await
    }

    fn build_search_index_document(
        &self,
        tenant_id: &str,
        resource_type: &str,
        resource_id: &str,
        value: &ExtractedValue,
    ) -> Option<Document> {
        let mut doc = doc! {
            "tenant_id": tenant_id,
            "resource_type": resource_type,
            "resource_id": resource_id,
            "param_name": &value.param_name,
            "param_url": &value.param_url,
        };

        match &value.value {
            IndexValue::String(v) => {
                // Stored as written: `:exact` is case-sensitive, and the
                // insensitive variants use a case-insensitive regex instead of
                // a pre-lowercased value.
                doc.insert("value_string", v.clone());
            }
            IndexValue::Token {
                system,
                code,
                display,
                identifier_type_system,
                identifier_type_code,
            } => {
                if let Some(system) = system {
                    doc.insert("value_token_system", system.clone());
                }
                doc.insert("value_token_code", code.clone());
                if let Some(display) = display {
                    doc.insert("value_token_display", display.clone());
                }
                if let Some(type_system) = identifier_type_system {
                    doc.insert("value_identifier_type_system", type_system.clone());
                }
                if let Some(type_code) = identifier_type_code {
                    doc.insert("value_identifier_type_code", type_code.clone());
                }
            }
            IndexValue::Date {
                value: date,
                precision,
                end,
            } => {
                let normalized = match normalize_date_for_mongo(date) {
                    Some(v) => v,
                    None => {
                        tracing::warn!(
                            "Skipping invalid date index value '{}' for parameter '{}'",
                            date,
                            value.param_name
                        );
                        return None;
                    }
                };
                // #1391: the row stores the range `[value_date, value_date_end)`
                // a range-aware search compares against. The shared reading
                // when the start is in the FHIR grammar; otherwise the end is
                // derived from the lenient start read above.
                let resolution = crate::search::StorageResolution::Millis;
                let range_end = crate::search::indexed_range(&value.value, resolution)
                    .map(|(_, end)| end)
                    .or_else(|| {
                        crate::search::indexed_end(normalized, *precision, end, resolution)
                    });
                let Some(range_end) = range_end else {
                    tracing::warn!(
                        "Skipping date index value '{}' for parameter '{}': its Period end is not a date",
                        date,
                        value.param_name
                    );
                    return None;
                };
                doc.insert("value_date", chrono_to_bson(normalized));
                doc.insert("value_date_end", chrono_to_bson(range_end));
                doc.insert("value_date_precision", precision.to_string());
            }
            IndexValue::Number(v) => {
                doc.insert("value_number", *v);
            }
            IndexValue::Quantity {
                value,
                unit,
                system,
                high,
                ..
            } => {
                // #2602: the row is the closed interval
                // `[value_quantity_value, value_quantity_high]`; a `Quantity`
                // or `Age` is a point (`high = value`), and an open side of a
                // `Range` is the finite sentinel.
                doc.insert("value_quantity_value", *value);
                let resolved_high = high.resolve(*value);
                doc.insert("value_quantity_high", resolved_high);
                // A proper Range (high != low) also carries the sparse
                // `value_quantity_range_high` that `idx_search_quantity_range`
                // is partial on; a point (nearly every row) does not.
                if resolved_high != *value {
                    doc.insert(
                        super::search_index_catalog::QUANTITY_RANGE_HIGH_FIELD,
                        resolved_high,
                    );
                }
                if let Some(unit) = unit {
                    doc.insert("value_quantity_unit", unit.clone());
                }
                if let Some(system) = system {
                    doc.insert("value_quantity_system", system.clone());
                }
            }
            IndexValue::Reference {
                reference, display, ..
            } => {
                // Stored without the `/_history/<vid>` suffix, and absolute
                // URLs also carry their `Type/id` in a side field, so readers
                // match with exact `$in` and no regex arms (#2394).
                doc.insert("value_reference", strip_reference_version(reference));
                if let Some(target) = absolute_reference_target(reference) {
                    doc.insert("value_reference_target", target);
                }
                if let Some(d) = display {
                    doc.insert("value_reference_display", d.clone());
                }
            }
            IndexValue::Uri(uri) => {
                doc.insert("value_uri", uri.clone());
            }
        }

        if let Some(group) = value.composite_group {
            doc.insert("composite_group", group as i32);
        }
        if let Some(slot) = value.composite_slot {
            doc.insert("composite_slot", i32::from(slot));
        }

        Some(doc)
    }

    /// Builds a contained-resource search-index document (`_contained` search):
    /// the same value columns as [`Self::build_search_index_document`], with the
    /// container's `(resource_type, resource_id)`, carrying the contained
    /// resource's type and local id; written to `search_index_contained`.
    fn build_contained_index_document(
        &self,
        tenant_id: &str,
        container_type: &str,
        container_id: &str,
        contained_type: &str,
        contained_local_id: &str,
        value: &ExtractedValue,
    ) -> Option<Document> {
        let mut doc =
            self.build_search_index_document(tenant_id, container_type, container_id, value)?;
        doc.insert("contained_type", contained_type);
        doc.insert("contained_local_id", contained_local_id);
        Some(doc)
    }

    fn index_minimal_fallback_documents(
        &self,
        tenant_id: &str,
        resource_type: &str,
        resource_id: &str,
        resource: &Value,
    ) -> Vec<Document> {
        let mut docs = Vec::new();

        let resource_id_value = resource
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or(resource_id);

        docs.push(doc! {
            "tenant_id": tenant_id,
            "resource_type": resource_type,
            "resource_id": resource_id,
            "param_name": "_id",
            "param_url": "http://hl7.org/fhir/SearchParameter/Resource-id",
            "value_token_code": resource_id_value,
        });

        if let Some(last_updated) = resource
            .get("meta")
            .and_then(|meta| meta.get("lastUpdated"))
            .and_then(|v| v.as_str())
            .and_then(normalize_date_for_mongo)
        {
            docs.push(doc! {
                "tenant_id": tenant_id,
                "resource_type": resource_type,
                "resource_id": resource_id,
                "param_name": "_lastUpdated",
                "param_url": "http://hl7.org/fhir/SearchParameter/Resource-lastUpdated",
                "value_date": chrono_to_bson(last_updated),
            });
        }

        docs
    }
}

/// Whether `row` satisfies `parameter`'s `:missing=false` presence check —
/// the same `{param_name, value_field: {$ne: null}}` test
/// [`super::search_impl::missing_presence_filter`] runs.
fn row_marks_present(
    row: &Document,
    parameter: &crate::search::extractor::PresentParameter,
) -> bool {
    row.get_str("param_name") == Ok(parameter.name.as_str())
        && super::search_impl::value_field_for(parameter.param_type)
            .is_none_or(|field| row.get(field).is_some_and(|value| *value != Bson::Null))
}

#[async_trait]
impl VersionedStorage for MongoBackend {
    async fn vread(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        version_id: &str,
    ) -> StorageResult<Option<StoredResource>> {
        let db = self.get_database().await?;
        let history = db.collection::<Document>(MongoBackend::RESOURCE_HISTORY_COLLECTION);
        let tenant_id = tenant.tenant_id().as_str();

        let maybe_doc = history
            .find_one(doc! {
                "tenant_id": tenant_id,
                "resource_type": resource_type,
                "id": id,
                "version_id": version_id,
            })
            .await
            .map_err(|e| read_driver_error("Failed to read historical version", e))?;

        let Some(doc) = maybe_doc else {
            return Ok(None);
        };

        let row = parse_history_row(&doc, Some(resource_type), Some(id))?;
        Ok(Some(row.into_stored_resource(tenant)))
    }

    async fn update_with_match(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        expected_version: &str,
        resource: Value,
    ) -> StorageResult<StoredResource> {
        let current = self.read(tenant, resource_type, id).await?.ok_or_else(|| {
            StorageError::Resource(ResourceError::NotFound {
                resource_type: resource_type.to_string(),
                id: id.to_string(),
            })
        })?;

        // `expected_version` is the client's `If-Match` field value, which is a
        // LIST and is satisfied when any listed tag matches (issue #311).
        if !if_match_field_satisfied(expected_version, current.version_id()) {
            return Err(StorageError::Concurrency(
                ConcurrencyError::VersionConflict {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                    expected_version: normalize_etag(expected_version).to_string(),
                    actual_version: normalize_etag(current.version_id()).to_string(),
                },
            ));
        }

        self.update(tenant, &current, resource).await
    }

    async fn delete_with_match(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        expected_version: &str,
    ) -> StorageResult<()> {
        tenant.check_permission(Operation::Delete, resource_type)?;

        let db = self.get_database().await?;
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        let tenant_id = tenant.tenant_id().as_str();

        let maybe_doc = resources
            .find_one(doc! {
                "tenant_id": tenant_id,
                "resource_type": resource_type,
                "id": id,
                "is_deleted": false,
            })
            .await
            .map_err(|e| read_driver_error("Failed to load resource for delete_with_match", e))?;

        let Some(doc) = maybe_doc else {
            return Err(StorageError::Resource(ResourceError::NotFound {
                resource_type: resource_type.to_string(),
                id: id.to_string(),
            }));
        };

        let actual = doc.get_str("version_id").map_err(|e| {
            internal_error(format!(
                "Missing current version for delete_with_match: {}",
                e
            ))
        })?;

        // List-aware `If-Match` comparison, shared with every other backend.
        if !if_match_field_satisfied(expected_version, actual) {
            return Err(StorageError::Concurrency(
                ConcurrencyError::VersionConflict {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                    expected_version: normalize_etag(expected_version).to_string(),
                    actual_version: normalize_etag(actual).to_string(),
                },
            ));
        }

        // Delete exactly the version the precondition was evaluated against.
        // A plain `delete` here was check-then-act: a writer landing after the
        // read above was deleted along with the version the client named
        // (#1404).
        let actual = actual.to_string();
        self.delete_versioned(tenant, resource_type, id, &actual)
            .await
    }

    async fn list_versions(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
    ) -> StorageResult<Vec<String>> {
        let db = self.get_database().await?;
        let history = db.collection::<Document>(MongoBackend::RESOURCE_HISTORY_COLLECTION);
        let tenant_id = tenant.tenant_id().as_str();

        let cursor = history
            .find(doc! {
                "tenant_id": tenant_id,
                "resource_type": resource_type,
                "id": id,
            })
            .await
            .or_query_error("Failed to query version history")?;

        let docs = collect_documents(cursor).await?;
        let mut versions = docs
            .iter()
            .filter_map(|doc| doc.get_str("version_id").ok().map(str::to_string))
            .collect::<Vec<_>>();

        versions.sort_by(|a, b| {
            parse_version_id(a)
                .cmp(&parse_version_id(b))
                .then_with(|| a.cmp(b))
        });

        Ok(versions)
    }
}

#[async_trait]
impl InstanceHistoryProvider for MongoBackend {
    /// One page of a resource's history, newest version first (#2375).
    ///
    /// `version_id` is a decimal string, so a server-side sort or `$lt` on it is
    /// lexicographic (`"10"` before `"9"`). The order and the version cursor stay
    /// in Rust, but a page reads about one page of documents: the resource's
    /// version ids come from a covered read of `idx_history_identity` (no
    /// document), and only the documents of the next `count + 1` versions are
    /// fetched (see the steps below).
    ///
    /// The order is [`instance_history_key`] descending: the version number,
    /// then the stored `version_id` (#2392). The next cursor is
    /// `[String(version_id)]` of the page's last row, with `resource_id` = `id`,
    /// and the next page starts strictly below it in that order. So a walk over
    /// ids that are not canonical numbers (`07`, `c`) visits every version once
    /// and ends. A cursor of any other shape, or one issued for another
    /// instance, is `SearchError::InvalidCursor`.
    ///
    /// The page is not a snapshot, and the single read it replaces was not one
    /// either. It relies on history rows being immutable, and on each version's
    /// history row being visible no later than the next version's.
    ///
    /// That holds where a single-resource write commits its `resources` and
    /// `resource_history` writes in one transaction (a replica set or a sharded
    /// cluster). There, a version written after the version-id read is
    /// numerically above every candidate and every cursor of an earlier page, so
    /// it is missing from this page and never appears below it.
    ///
    /// On a standalone server, and in bulk ingest, the two writes are separate
    /// commands. A slower writer's history row for version `k` can then appear
    /// after the row for `k + 1`, and a walk whose cursor has already passed `k`
    /// skips it, exactly as the full read before #2375 did [inferred from the
    /// write order].
    ///
    /// A version purged between the two reads is not returned.
    async fn history_instance(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        params: &HistoryParams,
    ) -> StorageResult<HistoryPage> {
        // A cursor that does not fit fails before any read.
        let cursor_version = instance_history_cursor_version(params, id)?;

        let db = self.get_database().await?;
        let history = db.collection::<Document>(MongoBackend::RESOURCE_HISTORY_COLLECTION);
        let tenant_id = tenant.tenant_id().as_str();

        let identity = doc! {
            "tenant_id": tenant_id,
            "resource_type": resource_type,
            "id": id,
        };

        // Step 1: the resource's version ids, key only. The filter is the
        // identity prefix and the projection is `{ _id: 0, version_id: 1 }`, so
        // `idx_history_identity` covers the read and no document is examined.
        // The history filters are left to step 3 on purpose: a filter on a
        // field outside the index would force a fetch of every row.
        let key_cursor = history
            .find(identity.clone())
            .projection(instance_history_version_projection())
            .await
            .or_query_error("Failed to query instance history")?;
        let version_ids = collect_documents(key_cursor)
            .await?
            .iter()
            .map(|doc| {
                doc.get_str("version_id")
                    .map(str::to_string)
                    .map_err(|e| internal_error(format!("Missing history version_id: {}", e)))
            })
            .collect::<StorageResult<Vec<_>>>()?;

        // Step 2: order them newest first by (number, id) and apply the version
        // cursor to the ids (it depends on nothing else).
        let candidates = instance_history_candidates(version_ids, cursor_version);

        // Step 3: fetch the documents of the next `count + 1` candidates,
        // another batch while the history filters drop rows. Every candidate
        // not yet fetched is below every fetched one in the page order, so the
        // fetched rows are the first rows of the full ordering and the page,
        // `has_more` and the cursor equal what a read of every version gave.
        let page_len = params.pagination.count as usize;
        let wanted = page_len.saturating_add(1);
        let mut rows: Vec<ParsedHistoryRow> = Vec::new();
        let mut start = 0;
        let mut batch_len = wanted.min(INSTANCE_HISTORY_MAX_BATCH);
        while rows.len() < wanted && start < candidates.len() {
            let end = instance_history_batch_end(&candidates, start, batch_len);
            let filter = instance_history_batch_filter(&identity, &candidates[start..end], params);
            let cursor = history
                .find(filter)
                .projection(doc! { "_id": 0, "created_at": 0 })
                .await
                .or_query_error("Failed to query instance history")?;
            let docs = collect_documents(cursor).await?;
            for doc in &docs {
                rows.push(parse_history_row(doc, Some(resource_type), Some(id))?);
            }
            batch_len = next_instance_history_batch(
                wanted.saturating_sub(rows.len()),
                end - start,
                docs.len(),
            );
            start = end;
        }

        sort_instance_history_rows(&mut rows);

        let has_more = rows.len() > page_len;
        if has_more {
            rows.truncate(page_len);
        }

        // The page's last version: the next page starts strictly below its key.
        let page_info = if has_more {
            if let Some(last) = rows.last() {
                PageInfo::with_next(PageCursor::new(
                    vec![CursorValue::String(last.version_id.clone())],
                    id.to_string(),
                ))
            } else {
                PageInfo::end()
            }
        } else {
            PageInfo::end()
        };

        let entries = rows
            .into_iter()
            .map(|row| row.into_history_entry(tenant))
            .collect::<Vec<_>>();

        Ok(Page::new(entries, page_info))
    }

    async fn history_instance_count(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
    ) -> StorageResult<u64> {
        let db = self.get_database().await?;
        let history = db.collection::<Document>(MongoBackend::RESOURCE_HISTORY_COLLECTION);
        let tenant_id = tenant.tenant_id().as_str();

        history
            .count_documents(doc! {
                "tenant_id": tenant_id,
                "resource_type": resource_type,
                "id": id,
            })
            .await
            .or_query_error("Failed to count instance history")
    }
}

#[async_trait]
impl TypeHistoryProvider for MongoBackend {
    async fn history_type(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        params: &HistoryParams,
    ) -> StorageResult<HistoryPage> {
        let db = self.get_database().await?;
        let history = db.collection::<Document>(MongoBackend::RESOURCE_HISTORY_COLLECTION);
        let tenant_id = tenant.tenant_id().as_str();

        let mut filter = doc! {
            "tenant_id": tenant_id,
            "resource_type": resource_type,
        };
        apply_history_params_filter(&mut filter, params);
        if let Some(or_branches) = type_history_cursor_or(params) {
            // A distinct top-level key from the `last_updated` range that
            // `apply_history_params_filter` may have just inserted, so the
            // two AND together implicitly rather than colliding.
            filter.insert("$or", or_branches);
        }

        let opts = FindOptions::builder()
            .sort(type_history_sort())
            .limit(history_fetch_limit(params.pagination.count))
            // Exclusion-style on the only two fields parse_history_row never
            // reads: an inclusion projection risks silently substituting a
            // default for a field it does read (e.g. fhir_version).
            .projection(doc! { "_id": 0, "created_at": 0 })
            .build();

        let cursor = history
            .find(filter)
            .with_options(opts)
            .await
            .or_query_error("Failed to query type history")?;

        let docs = collect_documents(cursor).await?;
        let mut rows = docs
            .iter()
            .map(|doc| parse_history_row(doc, Some(resource_type), None))
            .collect::<StorageResult<Vec<_>>>()?;

        // The server-side sort (matching idx_history_type_updated) already
        // orders the <= count+1 fetched rows by (last_updated desc, id desc);
        // only the version_id tie-break stays in Rust, because version_id is
        // in neither idx_history_type_updated nor idx_history_system_updated
        // (pushing it server-side would reintroduce a blocking SORT, and it
        // is stored as a string, so a server-side $lt/sort on it would
        // misorder "10" ahead of "9" anyway). When a (last_updated, id) tie
        // group straddles the fetch-limit boundary, the server's limit() may
        // now pick an arbitrary subset of that group before this sort runs,
        // so which member lands on the page is no longer guaranteed to be
        // the highest version_id — but any group member beyond the boundary
        // was already dropped by the (ts, id)-only cursor predicate above
        // (shared with SQLite/Postgres), so total loss is unchanged.
        rows.sort_by(|a, b| {
            b.last_updated
                .cmp(&a.last_updated)
                .then_with(|| b.id.cmp(&a.id))
                .then_with(|| parse_version_id(&b.version_id).cmp(&parse_version_id(&a.version_id)))
        });

        let page_len = params.pagination.count as usize;
        let has_more = rows.len() > page_len;
        if has_more {
            rows.truncate(page_len);
        }

        let page_info = if has_more {
            if let Some(last) = rows.last() {
                PageInfo::with_next(PageCursor::new(
                    vec![
                        CursorValue::String(last.last_updated.to_rfc3339()),
                        CursorValue::String(last.id.clone()),
                    ],
                    resource_type.to_string(),
                ))
            } else {
                PageInfo::end()
            }
        } else {
            PageInfo::end()
        };

        let entries = rows
            .into_iter()
            .map(|row| row.into_history_entry(tenant))
            .collect::<Vec<_>>();

        Ok(Page::new(entries, page_info))
    }

    async fn history_type_count(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
    ) -> StorageResult<u64> {
        let db = self.get_database().await?;
        let history = db.collection::<Document>(MongoBackend::RESOURCE_HISTORY_COLLECTION);
        let tenant_id = tenant.tenant_id().as_str();

        history
            .count_documents(doc! {
                "tenant_id": tenant_id,
                "resource_type": resource_type,
            })
            .await
            .or_query_error("Failed to count type history")
    }
}

#[async_trait]
impl SystemHistoryProvider for MongoBackend {
    async fn history_system(
        &self,
        tenant: &TenantContext,
        params: &HistoryParams,
    ) -> StorageResult<HistoryPage> {
        let db = self.get_database().await?;
        let history = db.collection::<Document>(MongoBackend::RESOURCE_HISTORY_COLLECTION);
        let tenant_id = tenant.tenant_id().as_str();

        let mut filter = doc! {
            "tenant_id": tenant_id,
        };
        apply_history_params_filter(&mut filter, params);
        if let Some(or_branches) = system_history_cursor_or(params) {
            filter.insert("$or", or_branches);
        }

        let opts = FindOptions::builder()
            .sort(system_history_sort())
            .limit(history_fetch_limit(params.pagination.count))
            .projection(doc! { "_id": 0, "created_at": 0 })
            .build();

        let cursor = history
            .find(filter)
            .with_options(opts)
            .await
            .or_query_error("Failed to query system history")?;

        let docs = collect_documents(cursor).await?;
        let mut rows = docs
            .iter()
            .map(|doc| parse_history_row(doc, None, None))
            .collect::<StorageResult<Vec<_>>>()?;

        // See the matching comment in history_type: the server-side sort
        // (matching idx_history_system_updated) already orders the fetched
        // page; only the version_id tie-break stays in Rust, and a
        // (last_updated, resource_type, id) tie group straddling the
        // fetch-limit boundary can show an arbitrary member without
        // widening total loss versus today.
        rows.sort_by(|a, b| {
            b.last_updated
                .cmp(&a.last_updated)
                .then_with(|| b.resource_type.cmp(&a.resource_type))
                .then_with(|| b.id.cmp(&a.id))
                .then_with(|| parse_version_id(&b.version_id).cmp(&parse_version_id(&a.version_id)))
        });

        let page_len = params.pagination.count as usize;
        let has_more = rows.len() > page_len;
        if has_more {
            rows.truncate(page_len);
        }

        let page_info = if has_more {
            if let Some(last) = rows.last() {
                PageInfo::with_next(PageCursor::new(
                    vec![
                        CursorValue::String(last.last_updated.to_rfc3339()),
                        CursorValue::String(last.resource_type.clone()),
                        CursorValue::String(last.id.clone()),
                    ],
                    "system".to_string(),
                ))
            } else {
                PageInfo::end()
            }
        } else {
            PageInfo::end()
        };

        let entries = rows
            .into_iter()
            .map(|row| row.into_history_entry(tenant))
            .collect::<Vec<_>>();

        Ok(Page::new(entries, page_info))
    }

    async fn history_system_count(&self, tenant: &TenantContext) -> StorageResult<u64> {
        let db = self.get_database().await?;
        let history = db.collection::<Document>(MongoBackend::RESOURCE_HISTORY_COLLECTION);
        let tenant_id = tenant.tenant_id().as_str();

        history
            .count_documents(doc! {
                "tenant_id": tenant_id,
            })
            .await
            .or_query_error("Failed to count system history")
    }
}

#[async_trait]
impl BundleProvider for MongoBackend {
    /// MongoDB bundles run inside a server-side session transaction
    /// (`begin_required_bundle_transaction_session` … `commit_transaction`),
    /// so the server unwinds on abort or on a dropped session — including the
    /// cancellation case that defeats an in-process compensation log.
    ///
    /// Requires a replica set; `begin_required_bundle_transaction_session`
    /// fails the bundle when transactions are unavailable rather than silently
    /// degrading to non-atomic writes.
    fn supports_atomic_transactions(&self) -> bool {
        true
    }

    /// The in-transaction matcher is the session-scoped one `ifNoneExist`
    /// already uses: index-backed when search is local, and the
    /// `_id`/`identifier` collection scan when it is offloaded, which refuses
    /// the criteria shapes it cannot evaluate itself.
    fn supports_conditional_in_transaction(&self) -> bool {
        true
    }

    /// Runs the bundle in one server-side transaction, and runs it again when the
    /// server aborts it with a `TransientTransactionError` (#1586).
    ///
    /// Inside a transaction MongoDB does not queue a writer behind a conflicting
    /// one: the loser fails at once with `WriteConflict` (112), or is evicted
    /// under cache pressure, and the transaction is aborted. That is the driver's
    /// "run the whole transaction again" signal, and the transaction-bundle
    /// contract is all-or-nothing, so re-running it is invisible to the client:
    /// nothing committed, and the composite storage, the REST side effects and
    /// the audit trail all act only on the `Ok` this returns. A bundle that keeps
    /// losing ends as [`TransactionError::Transient`] (a retryable 503), not as
    /// a `BundleError` blaming the entry it happened to be on. A Bundle whose own
    /// write set does not fit WiredTiger's cache (`TransactionTooLargeForCache`,
    /// 388), whether on an entry's write or on the commit, is not run again and
    /// its commit is not re-sent: it ends at once as
    /// [`TransactionError::TooLargeForCache`] (#1837, #1991). A Bundle that held the
    /// whole admission room ran alone, and when WiredTiger rolls it back for
    /// cache pressure (112 "rolled back for eviction", or 365) it is not run
    /// again either; it ends at once as `TooLargeForCache` (#1895). A Bundle
    /// whose transaction the server refuses as an illegal operation (code 20,
    /// what a server without transactions answers) applied nothing and is not
    /// run again either: it ends at once as `Transient`, and the next write asks
    /// the server's topology again (#2308). So does a Bundle that finds no usable
    /// server inside its transaction ([`no_usable_server`]), whether or not the
    /// backend held a kept answer: each replay would wait out the same
    /// server-selection timeout, so it ends at once as `Transient` too after one
    /// attempt and one timeout, its transaction dropped rather than aborted in
    /// the foreground ([`abort_failed_attempt`], #2308). A Bundle whose setup
    /// (session, topology check, transaction start) fails is answered by the
    /// single-resource rules (#2410): `Transient` for a transient failure or a
    /// failed server selection, `Timeout` for a server deadline, `RolledBack`
    /// otherwise.
    ///
    /// Every attempt starts from the original entries (see
    /// [`Self::bundle_transaction_attempt`]) and reuses one session: the abort
    /// ends the server-side transaction, and `start_transaction` begins the next.
    /// Bounded by [`BUNDLE_TRANSACTION_RETRY`], the configured
    /// `MongoBackendConfig::bundle_transaction_budget` and
    /// `bundle_transaction_deadline`, which an embedder that serves requests
    /// under a timeout sets to fit inside it. The deadline also bounds the
    /// re-sends of a commit whose outcome is unknown (#2320).
    ///
    /// Payload limit (#2351): with
    /// `MongoBackendConfig::transaction_bundle_max_payload_bytes` set, a Bundle
    /// whose POST and PUT resources are above it in BSON bytes is refused before
    /// anything else: no admission, no session, no transaction, so nothing ran
    /// and nothing is rolled back. It ends as
    /// [`TransactionError::TooLargeForCache`] with
    /// [`TooLargeForCacheCause::PayloadOverLimit`] and one WARN.
    ///
    /// Admission (#1776, #1806): Bundles are admitted while their entries fit
    /// in `max_concurrent_transaction_bundles` standard Bundles of
    /// `transaction_bundle_weight_entries` entries per backend, so their
    /// uncommitted writes fit WiredTiger's cache. A Bundle counts at least one
    /// entry and at most the whole room, so one larger than the room runs
    /// alone. Waiters are served first come first served and the wait counts
    /// against the deadline when one is set, else against the budget. The room
    /// is taken before the session starts, so a queued Bundle holds no session
    /// and no transaction, and it is kept across replays until the commit.
    /// Dropping a queued request gives up its place.
    ///
    /// Search rows (#1975): a Bundle of at least
    /// [`Self::deferred_search_index_min_entries`] entries commits without its
    /// `search_index` rows, writes a bounded ledger of the resources owed rows
    /// in the same transaction, keeps its admission through the commit and
    /// writes the rows after it. Smaller Bundles write their rows in the
    /// transaction, as before.
    ///
    /// Creates (#1977): a Bundle's creates are staged and sent in chunks of up
    /// to 100 entries, 16 MiB of payload or 5,000 search rows, and a create does
    /// no existence read: a reused id is refused by the unique
    /// `idx_resources_identity` and reported as `AlreadyExists` at its entry, as
    /// before. The documents and index keys written are the same, so the
    /// transaction's cache footprint, and with it the ceiling on a Bundle's
    /// size, are not expected to change (inferred, not measured); a chunk
    /// shortens the time the Bundle holds its room. `failed_entry`, and the
    /// entry named by a failed write, is the first entry of the chunk being sent
    /// unless the driver error names a document ([`super::bundle_creates`]).
    ///
    /// Dropping this future — the request timed out, the client went away —
    /// drops the session, which aborts the transaction server-side. The slot
    /// frees immediately while that abort is still in flight, so under request
    /// timeouts the bound can briefly be exceeded by the cancelled Bundles.
    async fn process_transaction_with_patch_validator(
        &self,
        tenant: &TenantContext,
        entries: Vec<BundleEntry>,
        fhir_version: helios_fhir::FhirVersion,
        validator: Option<&dyn PatchCandidateValidator>,
    ) -> Result<BundleResult, TransactionError> {
        // #2351: an opt-in refusal of a Bundle whose payload is above the
        // configured limit, before the admission and the session, so nothing
        // runs and nothing is rolled back. Unset, nothing is counted.
        if let Some(refusal) = super::bundle_payload_limit::PayloadLimitRefusal::check(
            self.config().transaction_bundle_max_payload_bytes,
            &entries,
        ) {
            tracing::warn!(
                entries = entries.len(),
                payload_bytes = refusal.payload_bytes,
                limit_bytes = refusal.limit_bytes,
                "transaction bundle refused before admission: its resource payload is over the configured limit (HFS_MONGODB_TRANSACTION_BUNDLE_MAX_PAYLOAD_BYTES); no session or transaction was started"
            );
            return Err(refusal.into_error(entries.len()));
        }

        let db = self
            .get_database()
            .await
            .map_err(|e| TransactionError::RolledBack {
                reason: format!("Failed to acquire MongoDB database: {}", e),
            })?;

        // The admission carries both clocks: the replay budget counts from
        // admission and the deadline from the call, so the wait spends the
        // deadline but not the replays, and no replay starts that would end
        // past either (#1641, #1806). It also holds the room until the drop
        // after the commit.
        let gate = self.transaction_bundle_gate();

        // A Bundle of at least `deferred_search_index_min_entries()` entries
        // commits without its search rows and writes them after the commit
        // (#1975). Decided once: every attempt of the Bundle shares it.
        let deferral = self
            .deferred_search_index_min_entries()
            .filter(|min| entries.len() >= *min)
            .map(|min| {
                let deferral = BundleDeferral {
                    bundle_id: uuid::Uuid::new_v4().to_string(),
                    inline_types: inline_index_types(&entries),
                };
                tracing::debug!(
                    entries = entries.len(),
                    min_entries = min,
                    bundle_id = %deferral.bundle_id,
                    inline_types = ?deferral.inline_types,
                    "transaction bundle defers its search rows until after the commit"
                );
                deferral
            });

        let admission = gate.admit(entries.len()).await;
        let queued = admission.queued();
        // The Bundle's deadline, from the call, bounds the commit re-sends too
        // (#2320).
        let commit_deadline = admission.deadline_at(self.config().bundle_transaction_deadline);
        if let Some(limit) = gate.limit() {
            tracing::debug!(
                limit,
                capacity = gate.capacity(),
                weight = gate.weight(entries.len()),
                whole_room = admission.holds_whole_room(),
                queued_ms = queued.as_millis() as u64,
                entries = entries.len(),
                "transaction bundle admitted"
            );
        }

        let mut session = begin_required_bundle_transaction_session(self, &db).await?;

        let mut attempts: u32 = 1;
        let committed = loop {
            let attempt_started = std::time::Instant::now();
            let attempt = self
                .bundle_transaction_attempt(
                    &db,
                    &mut session,
                    tenant,
                    fhir_version,
                    validator,
                    &entries,
                    deferral.as_ref(),
                    commit_deadline,
                )
                .await;
            let attempt_duration = attempt_started.elapsed();
            let (at, code, eviction, reason) = match attempt {
                Ok(committed) => break committed,
                Err(BundleAttemptError::Failed(error)) => {
                    // The commit may have stored the Bundle's SearchParameter
                    // writes (#2304). The attempt hands back no staged changes on
                    // this path, so the entries are read instead.
                    if matches!(error, TransactionError::CommitOutcomeUnknown { .. }) {
                        drop(admission);
                        self.reload_after_unknown_bundle_commit(tenant, &entries)
                            .await;
                    }
                    return Err(error);
                }
                Err(BundleAttemptError::TransactionsRefused { at, reason }) => {
                    // Nothing was applied; the Bundle is answered as retryable
                    // and not replayed, and the next write asks `hello` again
                    // (#2308).
                    self.note_refused_transaction("transaction bundle", Some(at), &reason);
                    return Err(TransactionError::Transient { attempts, reason });
                }
                Err(BundleAttemptError::NoUsableServer { at, reason }) => {
                    // The attempt waited out the server-selection timeout and
                    // nothing was applied; another attempt would wait the same
                    // timeout, so the Bundle is answered as retryable at once
                    // and the next write asks `hello` again (#2308).
                    self.note_no_usable_server("transaction bundle", Some(at), &reason);
                    return Err(TransactionError::Transient { attempts, reason });
                }
                Err(BundleAttemptError::TransientAbort {
                    at,
                    code,
                    eviction,
                    reason,
                }) => (at, code, eviction, reason),
            };

            // Before the backoff: a lone eviction ends as `TooLargeForCache`
            // whatever budget is left (#1895).
            if let Some(error) = lone_eviction_failure(
                admission.holds_whole_room(),
                eviction,
                entries.len(),
                at,
                &reason,
            ) {
                tracing::warn!(
                    attempt = attempts,
                    max_attempts = BUNDLE_TRANSACTION_RETRY.max_attempts,
                    entries = entries.len(),
                    failed_entry = at.entry(),
                    failed_at = at.place(),
                    error_code = code,
                    attempt_ms = attempt_duration.as_millis() as u64,
                    queued_ms = queued.as_millis() as u64,
                    lone = true,
                    "transaction bundle rolled back for eviction while running alone; not retrying: {reason}"
                );
                return Err(error);
            }

            let Some(backoff) = admission.next_attempt_delay(
                self.config(),
                attempts,
                attempt_duration,
                jitter_fraction(),
            ) else {
                return Err(TransactionError::Transient { attempts, reason });
            };

            tracing::warn!(
                attempt = attempts,
                max_attempts = BUNDLE_TRANSACTION_RETRY.max_attempts,
                entries = entries.len(),
                failed_entry = at.entry(),
                failed_at = at.place(),
                error_code = code,
                backoff_ms = backoff.as_millis() as u64,
                attempt_ms = attempt_duration.as_millis() as u64,
                queued_ms = queued.as_millis() as u64,
                "transaction bundle aborted by a transient mongodb error; retrying: {reason}"
            );
            tokio::time::sleep(backoff).await;

            session
                .start_transaction()
                .await
                .map_err(|e| TransactionError::RolledBack {
                    reason: format!("Failed to start MongoDB transaction: {}", e),
                })?;
            attempts += 1;
        };

        if attempts > 1 {
            tracing::info!(
                attempts,
                entries = entries.len(),
                elapsed_ms = admission.elapsed().since_call.as_millis() as u64,
                queued_ms = queued.as_millis() as u64,
                "transaction bundle committed after a transient mongodb abort"
            );
        }

        let CommittedAttempt {
            results,
            search_parameter_changes,
            deferred,
        } = committed;

        match deferred {
            None => {
                drop(admission);
                self.reload_after_search_parameter_changes(tenant, &search_parameter_changes)
                    .await;
            }
            // The room is kept through the post-commit rows, so the next large
            // Bundle does not compete with their inserts for cache (#1975).
            Some(deferred) => {
                // The rows are built with the committed registry.
                self.reload_after_search_parameter_changes(tenant, &search_parameter_changes)
                    .await;
                // The rows stop being started at the Bundle's own deadline, so
                // a committed Bundle is answered rather than timed out and
                // resubmitted; the repair finishes what is left (#1975).
                let stop_at = self.config().bundle_transaction_deadline.map(|deadline| {
                    tokio::time::Instant::now()
                        + deadline.saturating_sub(admission.elapsed().since_call)
                });
                // On the Bundle's own session, which is causally consistent: the
                // first batch reads at or after the commit above.
                self.write_deferred_search_rows(
                    &db,
                    &mut session,
                    tenant.tenant_id().as_str(),
                    &deferred,
                    entries.len(),
                    stop_at,
                )
                .await;
                drop(admission);
            }
        }

        Ok(BundleResult {
            bundle_type: BundleType::Transaction,
            entries: results,
        })
    }
}

/// The default `maxTimeMS` of the settling read of a commit whose outcome is
/// unknown (#2304, #2419), the default of
/// [`MongoBackendConfig::settle_read_max_time_ms`](super::backend::MongoBackendConfig::settle_read_max_time_ms).
///
/// The read is causally consistent with the failed commit, so the server holds
/// it until its majority snapshot has caught up with the commit's operation
/// time. A commit that applied is normally a few milliseconds short of that, so
/// the wait is short; a commit the majority never reaches (a failover that will
/// roll it back, a lost majority) must not hold the request, so on expiry the
/// server answers `MaxTimeMSExpired` ([`MAX_TIME_MS_EXPIRED_CODE`]) and the
/// outcome stays unknown. A single write's commit re-sends reserve the
/// configured value, read through [`settle_read_max_time`], before the write's
/// deadline (#2320).
pub(super) const SETTLE_READ_MAX_TIME: std::time::Duration = std::time::Duration::from_secs(1);

/// The `maxTimeMS` of the settling read for the configured
/// `settle_read_max_time_ms` (#2419), clamped to 1 ..= `i32::MAX`
/// milliseconds: `maxTimeMS: 0` means no limit to the server, which would let
/// the read wait forever for a commit the majority never reaches, and the
/// server refuses values above `i32::MAX`.
///
/// `MongoBackend::new` already rejects a value outside that range, so the clamp
/// is defense in depth: it only guards a config that bypasses `new`.
fn settle_read_max_time(configured_ms: u64) -> std::time::Duration {
    std::time::Duration::from_millis(configured_ms.clamp(1, i32::MAX as u64))
}

/// The server error code of `MaxTimeMSExpired`: an operation ran past its
/// `maxTimeMS`.
const MAX_TIME_MS_EXPIRED_CODE: i32 = 50;

/// Starts the session the settling read of a failed commit runs in (#2304): a
/// new explicit session, which is causally consistent by default, advanced to
/// the operation and cluster times `failed` had seen, so the driver sends
/// `readConcern.afterClusterTime` with the read.
///
/// `failed` is `None` only when there was no session to commit, which has no
/// unknown outcome to settle; the read then has no floor and is a plain
/// majority read.
async fn settling_session(
    client: &mongodb::Client,
    failed: Option<&ClientSession>,
) -> Result<ClientSession, MongoError> {
    let mut settling = client.start_session().await?;
    if let Some(failed) = failed {
        if let Some(operation_time) = failed.operation_time() {
            settling.advance_operation_time(operation_time);
        }
        if let Some(cluster_time) = failed.cluster_time() {
            settling.advance_cluster_time(cluster_time);
        }
    }
    Ok(settling)
}

/// A single-resource write's version as its `resource_history` row holds it,
/// used to settle a commit whose outcome stayed unknown (#2304).
struct WrittenVersion<'a> {
    /// The write, as the commit's log lines name it: `create`, `update`,
    /// `delete` or `restore`.
    operation: &'static str,
    tenant_id: &'a str,
    resource_type: &'a str,
    id: &'a str,
    /// The version this write stamped.
    version_id: &'a str,
    /// The `last_updated` this write stamped, to the millisecond.
    last_updated: BsonDateTime,
    /// Whether the row is a tombstone.
    is_deleted: bool,
    /// Whether the write changes the tenant's SearchParameter overlay, so the
    /// stored-SearchParameter cache has to be reloaded once it is settled or
    /// still unknown.
    reloads_search_parameters: bool,
}

impl WrittenVersion<'_> {
    /// The filter that finds this write's history row, and no other.
    ///
    /// `(tenant_id, resource_type, id, version_id)` is the key of the unique
    /// index `idx_history_identity`, so there is at most one row per version
    /// and the lookup is a single index seek. The version alone is not exact:
    /// when our commit never applied, a rival can store the same next version.
    /// The millisecond `last_updated` and the tombstone flag tell the two apart.
    /// A rival only writes the document after our transaction leaves it: inside
    /// a transaction, a write to a document our open transaction holds fails at
    /// once with `WriteConflict`, and ours ends only after the compare-and-swap,
    /// the history insert, the index writes and the re-sent commits. A rival
    /// that took its timestamp in our millisecond therefore runs into our open
    /// transaction. What is left is a writer outside a transaction, such as bulk
    /// ingest, that takes the same millisecond for the same id and version and
    /// then waits on our lock; that is negligible.
    ///
    /// The payload (`data`) is not compared: that would ship the document and
    /// depend on its field order. A client-generated history `_id` would be
    /// exact, but it means changing every history document literal.
    fn history_filter(&self) -> Document {
        doc! {
            "tenant_id": self.tenant_id,
            "resource_type": self.resource_type,
            "id": self.id,
            "version_id": self.version_id,
            "last_updated": self.last_updated,
            "is_deleted": self.is_deleted,
        }
    }
}

/// Whether a Bundle entry may write a SearchParameter: not a read, and its
/// resource or its URL names a `SearchParameter`.
///
/// Read off the entries, because an attempt whose commit outcome is unknown
/// hands back no staged changes. An extra reload is idempotent (#2304).
fn entry_targets_search_parameter(entry: &BundleEntry) -> bool {
    entry.method != BundleMethod::Get
        && (entry
            .resource
            .as_ref()
            .and_then(|resource| resource.get("resourceType"))
            .and_then(Value::as_str)
            == Some("SearchParameter")
            || parse_bundle_entry_target(&entry.url)
                .is_ok_and(|target| target.resource_type() == "SearchParameter"))
}

impl MongoBackend {
    /// Any SearchParameter change in a Bundle transaction alters a tenant's
    /// overlay — refresh the stored-param cache and drop the cached registries
    /// so the next access reflects the committed writes. Once, after the commit
    /// that counted, never after an aborted attempt.
    async fn reload_after_search_parameter_changes(
        &self,
        tenant: &TenantContext,
        changes: &[PendingSearchParameterChange],
    ) {
        if changes.is_empty() {
            return;
        }
        self.reload_search_parameters_or_warn(tenant.tenant_id().as_str())
            .await;
    }

    /// Reloads the tenant's stored-SearchParameter cache and drops its cached
    /// registries; a failure is logged and not returned, since the write it
    /// follows is already answered.
    async fn reload_search_parameters_or_warn(&self, tenant_id: &str) {
        if let Err(e) = self.reload_stored_cache_for_tenant(tenant_id).await {
            tracing::warn!("SearchParameter cache reload failed: {e}");
        }
    }

    /// Reloads the SearchParameter cache after a transaction Bundle whose
    /// commit outcome stayed unknown, when any of its entries may have written
    /// a SearchParameter: the commit may have stored them (#2304). There is no
    /// settling read for a Bundle yet, so the Bundle is still answered as
    /// unknown.
    async fn reload_after_unknown_bundle_commit(
        &self,
        tenant: &TenantContext,
        entries: &[BundleEntry],
    ) {
        if entries.iter().any(entry_targets_search_parameter) {
            self.reload_search_parameters_or_warn(tenant.tenant_id().as_str())
                .await;
        }
    }

    /// Whether the history row of `written` is stored, read with
    /// `readConcern: majority` that waits for the majority to reach the failed
    /// commit (#2304).
    ///
    /// The read never reports a write that a failover could roll back.
    /// `PrimaryPreferred` lets a secondary answer during the failover that
    /// usually causes the unknown outcome: a secondary's majority snapshot can
    /// lag, which keeps the answer unknown, but it never contains a write that
    /// is not durable.
    ///
    /// A commit can have applied and still be a few milliseconds short of the
    /// majority snapshot when the read arrives, notably after a write-concern
    /// error, which returns without the server's majority wait. A plain majority
    /// read would then miss the row. So the read is causally consistent with the
    /// commit: it runs in a new explicit session advanced to `failed`, the
    /// session whose commit failed, and the driver sends `afterClusterTime` set
    /// to that session's operation time. The server holds the read until its
    /// majority snapshot reaches the commit, for at most the configured
    /// `settle_read_max_time_ms` (`maxTimeMS`, default [`SETTLE_READ_MAX_TIME`]).
    /// The failed session's operation time is the one the commit's own reply
    /// carried, including a reply that was `ok: 1` with a `writeConcernError`
    /// (the driver records `operationTime` of every reply before it interprets
    /// the reply). When no reply arrived, as after a network error, the session
    /// keeps the last operation time it saw: the read then guarantees less, and
    /// still sees a commit that reached the majority. The failed session itself
    /// is not used for the read: its transaction is in the `Committed` state,
    /// and the driver sends `afterClusterTime` only for a session outside a
    /// transaction. There is no loop, and the bound is its only setting.
    ///
    /// `false` means unknown, not "not committed": a majority read that misses
    /// the row, one that waited out that bound (code 50,
    /// `MaxTimeMSExpired`) because the majority never reached the commit, and
    /// one that failed do not prove the commit never applies.
    async fn written_version_is_stored(
        &self,
        db: &mongodb::Database,
        written: &WrittenVersion<'_>,
        failed: Option<&ClientSession>,
    ) -> bool {
        let max_time = settle_read_max_time(self.config().settle_read_max_time_ms);
        let stored = match settling_session(db.client(), failed).await {
            Ok(mut settling) => {
                db.collection::<Document>(MongoBackend::RESOURCE_HISTORY_COLLECTION)
                    .find_one(written.history_filter())
                    .projection(doc! { "_id": 1_i32 })
                    .read_concern(mongodb::options::ReadConcern::majority())
                    .selection_criteria(mongodb::options::SelectionCriteria::ReadPreference(
                        mongodb::options::ReadPreference::PrimaryPreferred { options: None },
                    ))
                    .max_time(max_time)
                    .session(&mut settling)
                    .await
            }
            Err(e) => Err(e),
        };
        match stored {
            Ok(Some(_)) => {
                tracing::info!(
                    operation = written.operation,
                    resource_type = written.resource_type,
                    id = written.id,
                    version_id = written.version_id,
                    "mongodb {} commit outcome resolved by a read: the version is stored; answering as committed",
                    written.operation
                );
                true
            }
            Ok(None) => {
                tracing::warn!(
                    operation = written.operation,
                    resource_type = written.resource_type,
                    id = written.id,
                    version_id = written.version_id,
                    "mongodb {} commit outcome still unknown: the version is not visible to a majority read",
                    written.operation
                );
                false
            }
            Err(e) if driver_error_code(&e) == Some(MAX_TIME_MS_EXPIRED_CODE) => {
                tracing::warn!(
                    operation = written.operation,
                    resource_type = written.resource_type,
                    id = written.id,
                    version_id = written.version_id,
                    "mongodb {} commit outcome still unknown: the majority did not reach the commit within {:?}",
                    written.operation,
                    max_time
                );
                false
            }
            Err(e) => {
                tracing::warn!(
                    operation = written.operation,
                    resource_type = written.resource_type,
                    id = written.id,
                    version_id = written.version_id,
                    error = %e,
                    "mongodb {} commit outcome still unknown: the settling read failed",
                    written.operation
                );
                false
            }
        }
    }

    /// Commits a single-resource write, and settles a commit whose outcome
    /// stayed unknown with one read of the history row the write produced
    /// (#2304).
    ///
    /// Only here is the stamped version known, which is why the read does not
    /// live in the public `create`/`update`/`delete`/`restore_deleted`.
    /// [`replay_aborted_writes`] never runs a [`SingleWriteCommitError::OutcomeUnknown`]
    /// again, so settling it here changes no replay decision.
    ///
    /// The read waits, for at most the configured `settle_read_max_time_ms`
    /// (default [`SETTLE_READ_MAX_TIME`]), for the majority to reach the failed
    /// commit: it is causally consistent with the failed session (see
    /// [`Self::written_version_is_stored`]). A commit that applied
    /// and is only briefly short of the majority is therefore settled, and a
    /// commit the majority does not reach within the bound stays unknown.
    ///
    /// - Row found: `Ok(())`. The attempt continues as after a normal commit:
    ///   its own SearchParameter reload, the outcome it returns, the composite
    ///   sync and every REST post-write step.
    /// - Row not found, the majority not reaching the commit within the bound
    ///   (`MaxTimeMSExpired`), or the read failed: the same
    ///   [`SingleWriteCommitError::OutcomeUnknown`] comes back. A majority read
    ///   that misses the row is never turned into a definite failure. The
    ///   SearchParameter cache is reloaded here when the write may have changed
    ///   it, because the commit may have applied; the reload reads `resources`
    ///   outside the session, so it sees the real outcome.
    ///
    /// Either way the cache is reloaded at most once: on the settled path by
    /// the attempt, on the unknown path here.
    ///
    /// The commit's re-sends stop at the write's deadline
    /// (`single_write_deadline`, #2320), which reserves the read's bound: a
    /// re-send is sent only if it and the read can both end before it. The read
    /// itself always runs once after an unknown commit, and the deadline does
    /// not shorten it.
    async fn commit_single_write(
        &self,
        db: &mongodb::Database,
        session: &mut Option<ClientSession>,
        transaction_active: bool,
        written: &WrittenVersion<'_>,
    ) -> Result<(), SingleWriteCommitError> {
        let window = ResendWindow::until(
            commit_deadline::single_write_deadline_at(),
            settle_read_max_time(self.config().settle_read_max_time_ms),
        );
        match try_commit_best_effort_multi_write_session(
            session,
            transaction_active,
            written.operation,
            window,
        )
        .await
        {
            Err(SingleWriteCommitError::OutcomeUnknown(unknown)) => {
                if self
                    .written_version_is_stored(db, written, session.as_ref())
                    .await
                {
                    return Ok(());
                }
                if written.reloads_search_parameters {
                    self.reload_search_parameters_or_warn(written.tenant_id)
                        .await;
                }
                Err(SingleWriteCommitError::OutcomeUnknown(unknown))
            }
            committed => committed,
        }
    }

    /// One attempt at a bundle transaction: every entry in order, then commit.
    ///
    /// Returns the entry results, the staged SearchParameter changes and the
    /// deferred-rows ledger (if any) when the transaction committed. Otherwise
    /// it returns why it did not, with the server-side transaction already
    /// aborted (or failed at commit), so the caller may begin another on the
    /// same session.
    ///
    /// Each attempt clones the original entries before pinning references.
    /// Pins and payload rewrites stay in that attempt: a replay resolves its
    /// own targets and cannot retain identities from an aborted transaction.
    ///
    /// An attempt of a Bundle that defers its search rows (`deferral`, #1975)
    /// writes its ledger last, inside the transaction, so the ledger commits or
    /// aborts with the Bundle and an aborted attempt leaves no trace of it.
    ///
    /// Creates (#1977) are staged in [`BundleWrites`] and sent by
    /// [`Self::send_staged_creates`] at four points, and only there:
    ///
    /// - before any entry that is not a plain POST ([`stages_its_create`]),
    ///   since it may read what the staged creates wrote;
    /// - after an entry that leaves the buffer full;
    /// - before an entry failure is reported, so that a refused create is the
    ///   failure the client sees, in the order the Bundle ran;
    /// - after the last entry, before the ledger and the commit.
    ///
    /// `commit_deadline` is when the Bundle must be answered
    /// (`bundle_transaction_deadline` from the call). The commit is not re-sent
    /// when another would not end before it (#2320).
    #[allow(clippy::too_many_arguments)]
    async fn bundle_transaction_attempt(
        &self,
        db: &mongodb::Database,
        session: &mut ClientSession,
        tenant: &TenantContext,
        fhir_version: helios_fhir::FhirVersion,
        validator: Option<&dyn PatchCandidateValidator>,
        entries: &[BundleEntry],
        deferral: Option<&BundleDeferral>,
        commit_deadline: Option<tokio::time::Instant>,
    ) -> Result<CommittedAttempt, BundleAttemptError> {
        let mut entries = entries.to_vec();
        // URL-borne conditional entries (`PUT/DELETE [type]?[criteria]`)
        // resolve against the transaction's starting view before any entry is
        // written, and an overlap between resolved identities and the other
        // entries fails the bundle (R4 §3.1.0.11.2; #859). Each attempt
        // resolves afresh against its own transaction's view.
        let targets = match self
            .resolve_conditional_targets_in_bundle_transaction(db, session, tenant, &entries)
            .await
        {
            Ok(targets) => targets,
            Err(e) => return Err(abort_failed_attempt(session, e).await),
        };

        let mut results = Vec::with_capacity(entries.len());
        let mut error_info: Option<(usize, String)> = None;
        let mut patch_error: Option<TransactionError> = None;
        let references = match crate::core::transaction::pin_forward_references(
            &mut entries,
            &targets,
            &mut MongoBundleMatches {
                backend: self,
                db,
                session: &mut *session,
                tenant,
            },
        )
        .await
        {
            Ok(references) => references,
            Err((index, error)) => {
                let error = entry_attempt_error(index, entries.len(), &error);
                return Err(abort_failed_attempt(session, error).await);
            }
        };
        let mut bundle_state = BundleTransactionState::new(references);
        let mut writes = BundleWrites::new(deferral);

        let entry_count = entries.len();
        let tenant_id = tenant.tenant_id().as_str();
        for (idx, entry) in entries.iter_mut().enumerate() {
            // Anything but a plain POST reads what earlier entries wrote, so the
            // staged creates go first (#1977).
            if !stages_its_create(entry) {
                self.send_staged_creates(db, session, tenant_id, entry_count, &mut writes)
                    .await?;
            }
            let mut resource = entry.resource.take();
            let used_references = resource
                .as_mut()
                .map(|resource| bundle_state.resolve(resource))
                .unwrap_or_default();
            let delete_target = (entry.method == BundleMethod::Delete)
                .then(|| {
                    targets
                        .get(&idx)
                        .and_then(|target| target.identity())
                        .or_else(|| {
                            self.parse_url(&entry.url)
                                .ok()
                                .map(|(kind, id)| format!("{kind}/{id}"))
                        })
                })
                .flatten();

            let result = self
                .process_bundle_entry_transaction(
                    db,
                    session,
                    BundleEntryContext {
                        index: idx,
                        tenant,
                        fhir_version,
                        patch_validator: validator,
                    },
                    entry,
                    resource,
                    &mut writes,
                    targets.get(&idx),
                )
                .await;

            match result {
                Ok(entry_result) => {
                    if entry_result.status >= 400 {
                        if entry.method == BundleMethod::Patch {
                            patch_error = Some(TransactionError::PatchEntry {
                                index: idx,
                                status: entry_result.status,
                                outcome: entry_result.outcome.clone().unwrap_or_default(),
                            });
                        } else if let Some(refusal) =
                            crate::core::update_create_refusal(idx, entry, &entry_result)
                        {
                            patch_error = Some(refusal);
                        }
                        error_info = Some((
                            idx,
                            format!("Entry failed with status {}", entry_result.status),
                        ));
                        break;
                    }

                    if let Err(message) =
                        bundle_state.record(entry, &entry_result, delete_target, used_references)
                    {
                        error_info = Some((idx, message));
                        break;
                    }

                    results.push(entry_result);

                    // A full buffer goes out now, so the next chunk starts empty
                    // and an attempt never holds more than one (#1977).
                    if writes.creates.is_full() {
                        self.send_staged_creates(db, session, tenant_id, entry_count, &mut writes)
                            .await?;
                    } else if stages_its_create(entry) {
                        // Staging a create does no I/O, so without this the
                        // search extraction of a whole chunk (up to 100 entries)
                        // would run without giving the worker back; each create
                        // used to yield on its own writes (#1977).
                        tokio::task::yield_now().await;
                    }
                }
                Err(e) => {
                    let error = entry_attempt_error(idx, entry_count, &e);
                    // No usable server: the staged creates would wait out the
                    // selection timeout again, so the attempt ends at once with
                    // neither a flush nor an abort (#2308).
                    if matches!(error, BundleAttemptError::NoUsableServer { .. }) {
                        return Err(error);
                    }
                    // The creates staged before this entry went first in the
                    // order the Bundle ran them, so a refused one is reported
                    // instead of this entry's error (#1977).
                    self.send_staged_creates(db, session, tenant_id, entry_count, &mut writes)
                        .await?;
                    let _ = session.abort_transaction().await;
                    return Err(error);
                }
            }
        }

        // The creates still staged are sent before the Bundle reports a failed
        // entry, before the ledger and before the commit: a create the server
        // refuses is the failure the client sees, as when each create was sent
        // as its entry ran (#1977).
        self.send_staged_creates(db, session, tenant_id, entry_count, &mut writes)
            .await?;

        if let Some((index, message)) = error_info {
            let _ = session.abort_transaction().await;
            return Err(BundleAttemptError::Failed(
                patch_error.unwrap_or(TransactionError::BundleError { index, message }),
            ));
        }

        // The ledger goes in after the last entry and before the commit: the
        // Bundle's writes and the record of the rows still owed commit together
        // or not at all (#1975). A failure here is classified by `ledger_attempt_error`.
        let mut deferred = None;
        if let Some(set) = writes.deferred.as_ref().filter(|set| !set.is_empty()) {
            let (documents, chunks) = ledger_documents(
                tenant.tenant_id().as_str(),
                set.bundle_id(),
                entry_count,
                set.refs(),
                Utc::now(),
            );
            if let Err(e) = db
                .collection::<Document>(SEARCH_INDEX_PENDING_COLLECTION)
                .insert_many(documents)
                .session(&mut *session)
                .await
            {
                let error = ledger_attempt_error(
                    entry_count,
                    &internal_driver_error(
                        "Failed to write the deferred search index ledger in transaction",
                        e,
                    ),
                );
                return Err(abort_failed_attempt(session, error).await);
            }
            deferred = Some(DeferredCommit {
                bundle_id: set.bundle_id().to_string(),
                chunks,
                resources: set.refs().len(),
            });
        }

        // A commit whose outcome is unknown may have applied. Sending the
        // commit again is safe (the driver's own documented recovery);
        // re-running the entries is not, since every POST would be stored a
        // second time under a new id. `CommitAttempts` keeps the verdicts
        // straight: once any commit has been unknown, no later failure may
        // read as "rolled back" or as grounds for a replay. A commit refused
        // with 388 ends the attempt as `TooLargeForCache` at once: no re-sent
        // commit and no replay (#1991). The re-sends stop at the Bundle's
        // deadline: one starts only if a commit as slow as the slowest so far
        // still ends before it, and otherwise the Bundle is answered as an
        // unknown commit before the request timeout can hide it (#2320). A
        // Bundle has no settling read yet (#2304), so nothing is reserved after
        // the loop; reserve that read's bound here once it exists.
        let mut commit = CommitAttempts::new(entry_count).with_resend_window(ResendWindow::until(
            commit_deadline,
            std::time::Duration::ZERO,
        ));
        loop {
            let sent_at = tokio::time::Instant::now();
            let committed = session.commit_transaction().await;
            commit.record_commit(sent_at.elapsed());
            let Err(e) = committed else {
                break;
            };
            match commit.after_failure(&e) {
                CommitStep::RetryCommit => continue,
                CommitStep::Stop(error) => return Err(error),
            }
        }

        Ok(CommittedAttempt {
            results,
            search_parameter_changes: writes.search_parameter_changes,
            deferred,
        })
    }

    /// Sends the creates the attempt has staged (#1977), or does nothing when it
    /// has none. A create the server refuses aborts the transaction and ends the
    /// attempt, classified as the entry write that would have failed: the entry
    /// is the one of the refused document, or the first of the chunk
    /// ([`MongoBackend::flush_bundle_creates`]).
    async fn send_staged_creates(
        &self,
        db: &mongodb::Database,
        session: &mut ClientSession,
        tenant_id: &str,
        entry_count: usize,
        writes: &mut BundleWrites,
    ) -> Result<(), BundleAttemptError> {
        if writes.creates.is_empty() {
            return Ok(());
        }
        if let Err((at, err)) = self
            .flush_bundle_creates(db, session, tenant_id, &mut writes.creates)
            .await
        {
            let error = entry_attempt_error(at, entry_count, &err);
            return Err(abort_failed_attempt(session, error).await);
        }
        Ok(())
    }

    /// Resolves every URL-borne conditional entry inside the session, before
    /// any write, and enforces the R4 §3.1.0.11.2 overlap rule (#859).
    ///
    /// The session-scoped matcher evaluates criteria in application memory
    /// and understands plain `name=value` only, so a criterion with a
    /// modifier, chain, prefix or OR-list refuses the entry with the `501`
    /// the offloaded-search case answers on the other backends; #709 owns
    /// an index-backed matcher.
    async fn resolve_conditional_targets_in_bundle_transaction(
        &self,
        db: &mongodb::Database,
        session: &mut ClientSession,
        tenant: &TenantContext,
        entries: &[BundleEntry],
    ) -> Result<HashMap<usize, crate::core::ConditionalTarget>, BundleAttemptError> {
        let mut targets = Vec::new();
        for (index, entry) in entries.iter().enumerate() {
            let Some(criteria) = entry.criteria.as_deref() else {
                continue;
            };
            let resource_type = crate::core::conditional_resource_type(entry)
                .filter(|t| !t.is_empty())
                .ok_or_else(|| {
                    BundleAttemptError::Failed(TransactionError::BundleError {
                        index,
                        message: format!(
                            "Entry request.url '{}' names no resource type",
                            entry.url
                        ),
                    })
                })?
                .to_string();
            let matches = self
                .find_matching_typed_in_bundle_transaction(
                    db,
                    session,
                    tenant,
                    &resource_type,
                    criteria.to_vec(),
                )
                .await
                .map_err(|e| entry_attempt_error(index, entries.len(), &e))?;
            targets.push(
                crate::core::conditional_target(index, entry, &resource_type, matches)
                    .map_err(BundleAttemptError::Failed)?,
            );
        }
        crate::core::check_identity_overlap(entries, &targets)
            .map_err(BundleAttemptError::Failed)?;
        Ok(targets
            .into_iter()
            .map(|target| (target.entry_index, target))
            .collect())
    }

    /// Process a single bundle entry within the session's transaction.
    ///
    /// `target` is the pre-pass resolution of a URL-borne conditional entry
    /// (#859): its `PUT` updates the match or creates, its `DELETE` deletes
    /// the match or is a no-op `204`, without re-resolving the criteria.
    #[allow(clippy::too_many_arguments)]
    async fn process_bundle_entry_transaction(
        &self,
        db: &mongodb::Database,
        session: &mut ClientSession,
        context: BundleEntryContext<'_>,
        entry: &BundleEntry,
        resource: Option<Value>,
        writes: &mut BundleWrites,
        target: Option<&crate::core::ConditionalTarget>,
    ) -> StorageResult<BundleEntryResult> {
        let BundleEntryContext {
            index,
            tenant,
            fhir_version,
            patch_validator: validator,
        } = context;
        match entry.method {
            BundleMethod::Get => {
                let (resource_type, id) = self.parse_url(&entry.url)?;
                match self
                    .read_resource_in_bundle_transaction(db, session, tenant, &resource_type, &id)
                    .await?
                {
                    Some(resource) => Ok(crate::core::bundle_read_result(
                        resource,
                        entry.if_none_match.as_deref(),
                    )),
                    None => Ok(BundleEntryResult::error(
                        404,
                        serde_json::json!({
                            "resourceType": "OperationOutcome",
                            "issue": [{"severity": "error", "code": "not-found"}]
                        }),
                    )),
                }
            }
            BundleMethod::Post => {
                let resource = resource.ok_or_else(|| {
                    StorageError::Validation(crate::error::ValidationError::MissingRequiredField {
                        field: "resource".to_string(),
                    })
                })?;

                let resource_type = resource
                    .get("resourceType")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .ok_or_else(|| {
                        StorageError::Validation(
                            crate::error::ValidationError::MissingRequiredField {
                                field: "resourceType".to_string(),
                            },
                        )
                    })?;

                if let Some(search_params) = entry.if_none_exist.as_ref() {
                    let matches = self
                        .find_matching_resources_in_bundle_transaction(
                            db,
                            session,
                            tenant,
                            &resource_type,
                            search_params,
                        )
                        .await?;

                    // Shared with the SQLite and PostgreSQL executors so all
                    // three answer 200-with-location / 412 identically, and so
                    // the matched id reaches the fullUrl reference map.
                    if let Some(gated) = bundle_if_none_exist_gate(matches) {
                        return Ok(gated);
                    }
                }

                let created = self.create_resource_in_bundle_transaction(
                    index,
                    tenant,
                    &resource_type,
                    resource,
                    fhir_version,
                    writes,
                )?;
                Ok(BundleEntryResult::created(created))
            }
            BundleMethod::Put => {
                let resource = resource.ok_or_else(|| {
                    StorageError::Validation(crate::error::ValidationError::MissingRequiredField {
                        field: "resource".to_string(),
                    })
                })?;

                if let Some(target) = target {
                    return Ok(match &target.resolved {
                        Some(existing) => crate::core::conditional_update_entry(
                            self.update_resource_in_bundle_transaction(
                                db, session, tenant, existing, resource, writes,
                            )
                            .await?,
                        ),
                        // Nothing matched, so this would create: refused
                        // when the entry may only update (#3611).
                        None if entry.update_only => {
                            crate::core::update_create_refused_entry(&entry.url)
                        }
                        None => {
                            BundleEntryResult::created(self.create_resource_in_bundle_transaction(
                                index,
                                tenant,
                                &target.resource_type,
                                resource,
                                fhir_version,
                                writes,
                            )?)
                        }
                    });
                }

                let (resource_type, id) = self.parse_url(&entry.url)?;

                match self
                    .read_resource_in_bundle_transaction(db, session, tenant, &resource_type, &id)
                    .await?
                {
                    Some(existing) => {
                        // Shared, list-aware gate: `ifMatch` is satisfied when
                        // any listed tag matches. The hand-rolled single-value
                        // comparison here could never match a comma-separated
                        // header (issue #311).
                        if let Some(failure) = bundle_if_match_gate(
                            entry.if_match.as_deref(),
                            Some(existing.version_id()),
                        ) {
                            return Ok(failure);
                        }

                        let updated = self
                            .update_resource_in_bundle_transaction(
                                db, session, tenant, &existing, resource, writes,
                            )
                            .await?;
                        Ok(BundleEntryResult::updated(updated))
                    }
                    None => {
                        // A supplied `ifMatch` — including `*` — cannot be
                        // satisfied when there is no current representation, so
                        // it must fail rather than silently create.
                        if let Some(failure) = bundle_if_match_gate(entry.if_match.as_deref(), None)
                        {
                            return Ok(failure);
                        }

                        // No current resource, so this would create or
                        // restore: refused when the entry may only update
                        // (#3611).
                        if entry.update_only {
                            return Ok(crate::core::update_create_refused_entry(&format!(
                                "{resource_type}/{id}"
                            )));
                        }

                        let mut resource_with_id = resource;
                        resource_with_id["id"] = serde_json::json!(id);

                        // A deleted id is restored, as the same PUT outside a
                        // Bundle is; only an id never stored creates (#2145).
                        if let Some(deleted) = self
                            .read_deleted_in_bundle_transaction(
                                db,
                                session,
                                tenant,
                                &resource_type,
                                &id,
                            )
                            .await?
                        {
                            let restored = self
                                .restore_resource_in_bundle_transaction(
                                    db,
                                    session,
                                    tenant,
                                    &deleted,
                                    resource_with_id,
                                    writes,
                                )
                                .await?;
                            return Ok(BundleEntryResult::created(restored));
                        }

                        let created = self.create_resource_in_bundle_transaction(
                            index,
                            tenant,
                            &resource_type,
                            resource_with_id,
                            fhir_version,
                            writes,
                        )?;
                        Ok(BundleEntryResult::created(created))
                    }
                }
            }
            BundleMethod::Delete => {
                if let Some(target) = target {
                    return Ok(match &target.resolved {
                        Some(existing) => {
                            self.delete_resource_in_bundle_transaction(
                                db,
                                session,
                                tenant,
                                &target.resource_type,
                                existing.id(),
                                writes,
                            )
                            .await?;
                            crate::core::conditional_delete_entry(existing)
                        }
                        None => BundleEntryResult::delete_not_found(),
                    });
                }

                let (resource_type, id) = self.parse_url(&entry.url)?;

                if let Some(if_match) = entry.if_match.as_ref() {
                    match self
                        .delete_with_match_resource_in_bundle_transaction(
                            db,
                            session,
                            tenant,
                            &resource_type,
                            &id,
                            if_match,
                            writes,
                        )
                        .await
                    {
                        Ok(()) => Ok(BundleEntryResult::deleted()),
                        Err(StorageError::Resource(ResourceError::NotFound { .. })) => {
                            Ok(BundleEntryResult::error(
                                404,
                                serde_json::json!({
                                    "resourceType": "OperationOutcome",
                                    "issue": [{"severity": "error", "code": "not-found"}]
                                }),
                            ))
                        }
                        Err(e) => Err(e),
                    }
                } else {
                    match self
                        .delete_resource_in_bundle_transaction(
                            db,
                            session,
                            tenant,
                            &resource_type,
                            &id,
                            writes,
                        )
                        .await
                    {
                        Ok(()) => Ok(BundleEntryResult::deleted()),
                        // Still 204 on the wire (delete is idempotent), but
                        // nothing live went away (#1078).
                        Err(StorageError::Resource(ResourceError::NotFound { .. })) => {
                            Ok(BundleEntryResult::delete_not_found())
                        }
                        Err(e) => Err(e),
                    }
                }
            }
            BundleMethod::Patch => {
                // A conditional patch (`PATCH [type]?[criteria]`) was resolved,
                // and its `ifMatch` gated, in the pre-pass (#1535); an instance
                // patch reads its row and gates here.
                let (resource_type, existing, missing) = match target {
                    Some(target) => (
                        target.resource_type.clone(),
                        target.resolved.clone(),
                        format!("no {} matches {}", target.resource_type, entry.url),
                    ),
                    None => {
                        let (resource_type, id) = self.parse_url(&entry.url)?;
                        let existing = self
                            .read_resource_in_bundle_transaction(
                                db,
                                session,
                                tenant,
                                &resource_type,
                                &id,
                            )
                            .await?;
                        if let Some(failure) = bundle_if_match_gate(
                            entry.if_match.as_deref(),
                            existing.as_ref().map(|r| r.version_id()),
                        ) {
                            return Ok(failure);
                        }
                        let missing = format!("{resource_type}/{id} not found");
                        (resource_type, existing, missing)
                    }
                };
                if resource_type == "AuditEvent" {
                    return Ok(BundleEntryResult::error(
                        405,
                        serde_json::json!({
                            "resourceType": "OperationOutcome",
                            "issue": [{"severity": "error", "code": "not-supported", "details": {"text": "AuditEvent resources are immutable"}}]
                        }),
                    ));
                }
                let Some(existing) = existing else {
                    return Ok(BundleEntryResult::error(
                        404,
                        serde_json::json!({
                            "resourceType": "OperationOutcome",
                            "issue": [{"severity": "error", "code": "not-found", "details": {"text": missing}}]
                        }),
                    ));
                };
                let candidate = match crate::core::transaction::prepare_bundle_patch(
                    tenant,
                    &resource_type,
                    &existing,
                    resource.as_ref(),
                    fhir_version,
                    validator,
                )
                .await
                {
                    Ok(candidate) => candidate,
                    Err(failure) => return Ok(*failure),
                };
                let update_result = self
                    .update_resource_in_bundle_transaction(
                        db, session, tenant, &existing, candidate, writes,
                    )
                    .await;
                crate::core::transaction::patch_update_result(update_result)
            }
        }
    }

    /// Stages one create of the Bundle (#1977); the attempt's loop sends it
    /// ([`Self::send_staged_creates`]). It reads and writes nothing, so it
    /// takes no session.
    ///
    /// There is no existence read: `idx_resources_identity` is unique and not
    /// partial, and a soft-deleted resource keeps its document, so a reused id
    /// (live or deleted) is refused at the send and reported as
    /// [`ResourceError::AlreadyExists`] at this entry
    /// ([`super::bundle_creates::resource_insert_failure`]). The result is
    /// returned now, as before; it is the stored resource only once the staged
    /// create has been sent, which the loop does before it reports a failure
    /// and before the commit.
    fn create_resource_in_bundle_transaction(
        &self,
        index: usize,
        tenant: &TenantContext,
        resource_type: &str,
        resource: Value,
        fhir_version: helios_fhir::FhirVersion,
        writes: &mut BundleWrites,
    ) -> StorageResult<StoredResource> {
        let tenant_id = tenant.tenant_id().as_str();

        let id = resource
            .get("id")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .unwrap_or_else(crate::types::new_resource_id);

        let mut resource = resource;
        ensure_resource_identity(resource_type, &id, &mut resource);
        // A Bundle that defers its search rows marks the resource until they
        // are written (#1975).
        let marker = writes.pending_marker(resource_type);
        // A deferred type writes neither its rows nor its `missing_params` and
        // `missing_params_fp` in the transaction: the post-commit batch (or the
        // repair) writes all three from one extraction. That keeps the
        // transaction's write set to what an offloaded one writes, plus the
        // marker, since each of those keys is cache the transaction pins until
        // it commits (#1975).
        let search_documents = if marker.is_some() {
            SearchIndexDocuments::default()
        } else {
            self.search_index_documents(tenant_id, resource_type, &id, &resource)
        };
        let payload = value_to_document(&resource)?;
        let payload_bytes = bson::RawDocumentBuf::from_document(&payload)
            .map_err(|e| serialization_error(format!("Failed to serialize resource: {e}")))?
            .as_bytes()
            .len();

        let now = Utc::now();
        let now_bson = chrono_to_bson(now);
        let version_id = "1".to_string();
        let fhir_version_str = fhir_version.as_mime_param().to_string();

        let mut current = search_documents.resource_document(doc! {
            "tenant_id": tenant_id,
            "resource_type": resource_type,
            "id": &id,
            "version_id": &version_id,
            "data": Bson::Document(payload.clone()),
            "created_at": now_bson,
            "last_updated": now_bson,
            "is_deleted": false,
            "deleted_at": Bson::Null,
            "fhir_version": &fhir_version_str,
        });
        // The history document carries no marker.
        if let Some(marker) = marker {
            current.insert(SEARCH_ROWS_PENDING_FIELD, marker);
        }

        let history = doc! {
            "tenant_id": tenant_id,
            "resource_type": resource_type,
            "id": &id,
            "version_id": &version_id,
            "data": Bson::Document(payload),
            "created_at": now_bson,
            "last_updated": now_bson,
            "is_deleted": false,
            "deleted_at": Bson::Null,
            "fhir_version": &fhir_version_str,
        };

        let rows = self.search_rows_in_transaction(writes, resource_type, &id, search_documents);
        writes.creates.push(StagedCreate {
            entry: index,
            resource_type: resource_type.to_string(),
            id: id.clone(),
            resource: current,
            history,
            payload_bytes,
            rows,
        });

        if resource_type == "SearchParameter" {
            writes
                .search_parameter_changes
                .push(PendingSearchParameterChange::Create);
        }

        Ok(StoredResource::from_storage(
            resource_type,
            &id,
            version_id,
            tenant.tenant_id().clone(),
            resource,
            now,
            now,
            None,
            fhir_version,
        ))
    }

    async fn update_resource_in_bundle_transaction(
        &self,
        db: &mongodb::Database,
        session: &mut ClientSession,
        tenant: &TenantContext,
        current: &StoredResource,
        mut resource: Value,
        writes: &mut BundleWrites,
    ) -> StorageResult<StoredResource> {
        // Tags and security labels the update leaves out are kept (#2562).
        merge_update_meta(current.content(), &mut resource);
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        let tenant_id = tenant.tenant_id().as_str();
        let resource_type = current.resource_type();
        let id = current.id();

        let existing_doc = resources
            .find_one(doc! {
                "tenant_id": tenant_id,
                "resource_type": resource_type,
                "id": id,
                "is_deleted": false,
            })
            .session(&mut *session)
            .await
            .map_err(|e| {
                internal_driver_error("Failed to load current resource in transaction", e)
            })?
            .ok_or_else(|| {
                StorageError::Resource(ResourceError::NotFound {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                })
            })?;

        let actual_version = existing_doc
            .get_str("version_id")
            .map_err(|e| internal_error(format!("Missing current version in transaction: {}", e)))?
            .to_string();

        if actual_version != current.version_id() {
            return Err(StorageError::Concurrency(
                ConcurrencyError::VersionConflict {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                    expected_version: current.version_id().to_string(),
                    actual_version,
                },
            ));
        }

        self.write_next_version_in_bundle_transaction(
            db,
            session,
            tenant,
            NextVersion {
                resource_type,
                id,
                stored: &existing_doc,
                expected_version: current.version_id(),
                deleted: false,
                fhir_version: current.fhir_version(),
                change: PendingSearchParameterChange::Update,
            },
            resource,
            writes,
        )
        .await
    }

    /// The tombstone of a soft-deleted resource, read inside the Bundle's
    /// session; `None` when the id is live or was never stored.
    async fn read_deleted_in_bundle_transaction(
        &self,
        db: &mongodb::Database,
        session: &mut ClientSession,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
    ) -> StorageResult<Option<Document>> {
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        resources
            .find_one(doc! {
                "tenant_id": tenant.tenant_id().as_str(),
                "resource_type": resource_type,
                "id": id,
                "is_deleted": true,
            })
            .session(&mut *session)
            .await
            .map_err(|e| internal_driver_error("Failed to read deleted resource in transaction", e))
    }

    /// A `PUT` to the id of a soft-deleted resource restores it inside the
    /// Bundle's session and continues its version chain, as the same `PUT`
    /// outside a Bundle does ([`Self::restore_attempt`], FHIR
    /// http.html#delete; #2145). `deleted` is the tombstone
    /// ([`Self::read_deleted_in_bundle_transaction`]).
    ///
    /// The tombstone keeps its document under the unique, non-partial
    /// `idx_resources_identity`, so a create over it would be refused as
    /// [`ResourceError::AlreadyExists`]; that refusal was the Bundle's answer
    /// before this restore existed.
    async fn restore_resource_in_bundle_transaction(
        &self,
        db: &mongodb::Database,
        session: &mut ClientSession,
        tenant: &TenantContext,
        deleted: &Document,
        resource: Value,
        writes: &mut BundleWrites,
    ) -> StorageResult<StoredResource> {
        let field = |name: &str| {
            deleted.get_str(name).map_err(|e| {
                internal_error(format!(
                    "Missing {name} of deleted resource in transaction: {e}"
                ))
            })
        };
        // The restore keeps the FHIR version the resource was stored under.
        let fhir_version =
            FhirVersion::from_storage(deleted.get_str("fhir_version").unwrap_or("4.0"))
                .unwrap_or_else(helios_fhir::FhirVersion::default_enabled);

        self.write_next_version_in_bundle_transaction(
            db,
            session,
            tenant,
            NextVersion {
                resource_type: field("resource_type")?,
                id: field("id")?,
                stored: deleted,
                expected_version: field("version_id")?,
                deleted: true,
                fhir_version,
                change: PendingSearchParameterChange::Create,
            },
            resource,
            writes,
        )
        .await
    }

    /// Writes the version after `expected_version` over the stored document
    /// (live, or a tombstone when `deleted`) inside the Bundle's session: the
    /// compare-and-swap on the current document, its history row and its
    /// search rows. A lost compare-and-swap is a `VersionConflict`.
    async fn write_next_version_in_bundle_transaction(
        &self,
        db: &mongodb::Database,
        session: &mut ClientSession,
        tenant: &TenantContext,
        next: NextVersion<'_>,
        resource: Value,
        writes: &mut BundleWrites,
    ) -> StorageResult<StoredResource> {
        let NextVersion {
            resource_type,
            id,
            stored: existing_doc,
            expected_version,
            deleted,
            fhir_version,
            change,
        } = next;
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        let history = db.collection::<Document>(MongoBackend::RESOURCE_HISTORY_COLLECTION);
        let tenant_id = tenant.tenant_id().as_str();
        let new_version = next_version(expected_version)?;
        let mut resource = resource;
        ensure_resource_identity(resource_type, id, &mut resource);
        // A Bundle that defers this type extracts nothing here, as for a create
        // (#2256): the post-commit batch (or the repair) writes the rows and
        // `missing_params` / `missing_params_fp` from one extraction of the
        // stored document, and clears the marker in the same update. With no
        // extraction, `resource_update` below removes the metadata the
        // previous version carried (unknown, not "known absent"), so the
        // updated or restored resource is in the state a deferred create is
        // until its batch: marked, with no `missing_params` (#2035). Extracting
        // here would pay for the same extraction twice and have the
        // transaction pin the `missing_params` index keys until it commits.
        let marker = writes.pending_marker(resource_type);
        let search_documents = if marker.is_some() {
            SearchIndexDocuments::default()
        } else {
            self.search_index_documents(tenant_id, resource_type, id, &resource)
        };
        let payload = value_to_document(&resource)?;

        let now = Utc::now();
        let now_bson = chrono_to_bson(now);
        let fhir_version_str = fhir_version.as_mime_param().to_string();

        let mut set = doc! {
            "version_id": &new_version,
            "data": Bson::Document(payload.clone()),
            "last_updated": now_bson,
            "is_deleted": false,
            "deleted_at": Bson::Null,
            "fhir_version": &fhir_version_str,
        };
        if let Some(marker) = marker {
            set.insert(SEARCH_ROWS_PENDING_FIELD, marker);
        }

        let update_result = resources
            .update_one(
                doc! {
                    "tenant_id": tenant_id,
                    "resource_type": resource_type,
                    "id": id,
                    "version_id": expected_version,
                    "is_deleted": deleted,
                },
                search_documents.resource_update(doc! { "$set": set }),
            )
            .session(&mut *session)
            .await
            .map_err(|e| internal_driver_error("Failed to update resource in transaction", e))?;

        if update_result.matched_count == 0 {
            return Err(StorageError::Concurrency(
                ConcurrencyError::VersionConflict {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                    expected_version: expected_version.to_string(),
                    actual_version: "unknown".to_string(),
                },
            ));
        }

        let created_at = extract_created_at(existing_doc, now);

        history
            .insert_one(doc! {
                "tenant_id": tenant_id,
                "resource_type": resource_type,
                "id": id,
                "version_id": &new_version,
                "data": Bson::Document(payload),
                "created_at": chrono_to_bson(created_at),
                "last_updated": now_bson,
                "is_deleted": false,
                "deleted_at": Bson::Null,
                "fhir_version": &fhir_version_str,
            })
            .session(&mut *session)
            .await
            .map_err(|e| internal_driver_error("Failed to insert history in transaction", e))?;

        self.index_resource_in_bundle_transaction(
            db,
            session,
            tenant_id,
            resource_type,
            id,
            search_documents,
            writes,
        )
        .await?;

        if resource_type == "SearchParameter" {
            writes.search_parameter_changes.push(change);
        }

        Ok(StoredResource::from_storage(
            resource_type,
            id,
            new_version,
            tenant.tenant_id().clone(),
            resource,
            created_at,
            now,
            None,
            fhir_version,
        ))
    }

    async fn delete_resource_in_bundle_transaction(
        &self,
        db: &mongodb::Database,
        session: &mut ClientSession,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        writes: &mut BundleWrites,
    ) -> StorageResult<()> {
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        let history = db.collection::<Document>(MongoBackend::RESOURCE_HISTORY_COLLECTION);
        let tenant_id = tenant.tenant_id().as_str();

        let existing_doc = resources
            .find_one(doc! {
                "tenant_id": tenant_id,
                "resource_type": resource_type,
                "id": id,
                "is_deleted": false,
            })
            .session(&mut *session)
            .await
            .map_err(|e| {
                internal_driver_error("Failed to load resource for delete in transaction", e)
            })?
            .ok_or_else(|| {
                StorageError::Resource(ResourceError::NotFound {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                })
            })?;

        let current_version = existing_doc
            .get_str("version_id")
            .map_err(|e| {
                internal_error(format!(
                    "Missing current version in transaction delete: {}",
                    e
                ))
            })?
            .to_string();
        let new_version = next_version(&current_version)?;

        let payload = existing_doc
            .get_document("data")
            .map_err(|e| {
                internal_error(format!(
                    "Missing resource payload in transaction delete: {}",
                    e
                ))
            })?
            .clone();
        let fhir_version = existing_doc
            .get_str("fhir_version")
            .unwrap_or("4.0")
            .to_string();
        let created_at = extract_created_at(&existing_doc, Utc::now());

        let now = Utc::now();
        let now_bson = chrono_to_bson(now);

        let mut set = doc! {
            "version_id": &new_version,
            "is_deleted": true,
            "missing_params": Bson::Array(Vec::new()),
            "deleted_at": now_bson,
            "last_updated": now_bson,
        };
        if let Some(marker) = writes.pending_marker(resource_type) {
            set.insert(SEARCH_ROWS_PENDING_FIELD, marker);
        }

        let update_result = resources
            .update_one(
                doc! {
                    "tenant_id": tenant_id,
                    "resource_type": resource_type,
                    "id": id,
                    "version_id": &current_version,
                    "is_deleted": false,
                },
                doc! { "$set": set },
            )
            .session(&mut *session)
            .await
            .map_err(|e| {
                internal_driver_error("Failed to soft-delete resource in transaction", e)
            })?;

        if update_result.matched_count == 0 {
            return Err(StorageError::Resource(ResourceError::NotFound {
                resource_type: resource_type.to_string(),
                id: id.to_string(),
            }));
        }

        history
            .insert_one(doc! {
                "tenant_id": tenant_id,
                "resource_type": resource_type,
                "id": id,
                "version_id": &new_version,
                "data": Bson::Document(payload),
                "created_at": chrono_to_bson(created_at),
                "last_updated": now_bson,
                "is_deleted": true,
                "deleted_at": now_bson,
                "fhir_version": fhir_version,
            })
            .session(&mut *session)
            .await
            .map_err(|e| {
                internal_driver_error("Failed to insert delete history in transaction", e)
            })?;

        self.delete_search_index_in_bundle_transaction(
            db,
            session,
            tenant_id,
            resource_type,
            id,
            writes,
        )
        .await?;

        if resource_type == "SearchParameter" {
            writes
                .search_parameter_changes
                .push(PendingSearchParameterChange::Delete);
        }

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn delete_with_match_resource_in_bundle_transaction(
        &self,
        db: &mongodb::Database,
        session: &mut ClientSession,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        expected_version: &str,
        writes: &mut BundleWrites,
    ) -> StorageResult<()> {
        let existing = self
            .read_resource_in_bundle_transaction(db, session, tenant, resource_type, id)
            .await?
            .ok_or_else(|| {
                StorageError::Resource(ResourceError::NotFound {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                })
            })?;

        // List-aware `If-Match` comparison, shared with every other backend.
        if !if_match_field_satisfied(expected_version, existing.version_id()) {
            return Err(StorageError::Concurrency(
                ConcurrencyError::VersionConflict {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                    expected_version: normalize_etag(expected_version).to_string(),
                    actual_version: normalize_etag(existing.version_id()).to_string(),
                },
            ));
        }

        self.delete_resource_in_bundle_transaction(db, session, tenant, resource_type, id, writes)
            .await
    }

    async fn read_resource_in_bundle_transaction(
        &self,
        db: &mongodb::Database,
        session: &mut ClientSession,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
    ) -> StorageResult<Option<StoredResource>> {
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        let tenant_id = tenant.tenant_id().as_str();

        let maybe_doc = resources
            .find_one(doc! {
                "tenant_id": tenant_id,
                "resource_type": resource_type,
                "id": id,
                "is_deleted": false,
            })
            .session(&mut *session)
            .await
            .map_err(|e| internal_driver_error("Failed to read resource in transaction", e))?;

        maybe_doc
            .as_ref()
            .map(|doc| document_to_stored_resource(doc, tenant, resource_type))
            .transpose()
    }

    async fn find_matching_resources_in_bundle_transaction(
        &self,
        db: &mongodb::Database,
        session: &mut ClientSession,
        tenant: &TenantContext,
        resource_type: &str,
        search_params: &str,
    ) -> StorageResult<Vec<StoredResource>> {
        let parsed_params = crate::search::parse_conditional_criteria(search_params);
        if parsed_params.is_empty() {
            return Ok(Vec::new());
        }
        // Typed through the shared builder, which applies registry validation,
        // type-aware parsing, OR splitting and modifier rules (#1312, #1321,
        // #1323, #1360, #1366), so this path accepts and rejects the same
        // criteria as `If-None-Exist` on the resource endpoint.
        let typed_params = self.build_search_parameters(tenant, resource_type, &parsed_params)?;
        self.find_matching_typed_in_bundle_transaction(
            db,
            session,
            tenant,
            resource_type,
            typed_params,
        )
        .await
    }

    /// The session-scoped matcher both criteria forms end in: `ifNoneExist`'s
    /// string, typed above, and a URL-borne conditional entry's criteria,
    /// which the REST layer already typed (#859).
    async fn find_matching_typed_in_bundle_transaction(
        &self,
        db: &mongodb::Database,
        session: &mut ClientSession,
        tenant: &TenantContext,
        resource_type: &str,
        typed_params: Vec<SearchParameter>,
    ) -> StorageResult<Vec<StoredResource>> {
        // Criteria of only result parameters were refused upstream (#1542):
        // `ifNoneExist` by `build_search_parameters`, URL criteria by the REST
        // layer. An empty filter would match the whole type.
        if typed_params.is_empty() {
            return Ok(Vec::new());
        }

        if self.is_search_offloaded() {
            return self
                .if_none_exist_offloaded_scan(db, session, tenant, resource_type, &typed_params)
                .await;
        }

        self.preflight_legacy_composites(
            db,
            tenant.tenant_id().as_str(),
            resource_type,
            &typed_params,
            false,
            Some(&mut *session),
        )
        .await?;

        // `:missing=true` is applied to each candidate batch below, after the
        // other criteria have narrowed it, as search does (#2004): a pass over
        // the whole type here would cost in proportion to the type, not to
        // the candidates (#2003).
        let missing: Vec<&SearchParameter> = typed_params
            .iter()
            .filter(|p| is_missing_true_param(p))
            .collect();
        let missing_support = self
            .classify_missing_in_bundle_transaction(tenant, resource_type, &missing)
            .await;

        let index_params: Vec<_> = typed_params
            .iter()
            .filter(|p| {
                !matches!(p.name.as_str(), "_id" | "_lastUpdated") && !is_missing_true_param(p)
            })
            .collect();

        if index_params.is_empty() {
            let query = SearchQuery {
                resource_type: resource_type.to_string(),
                parameters: typed_params
                    .iter()
                    .filter(|p| !is_missing_true_param(p))
                    .cloned()
                    .collect(),
                count: Some(2),
                ..Default::default()
            };
            let tenant_id = tenant.tenant_id().as_str();
            let filter = self.build_resource_filter(
                tenant_id,
                resource_type,
                &query,
                &MissingSupport::none(),
                None,
                None,
            )?;
            let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
            if missing.is_empty() {
                let cursor = resources
                    .find(filter)
                    .limit(2)
                    .session(&mut *session)
                    .await
                    .map_err(|e| {
                        internal_driver_error("Failed to query resources in transaction", e)
                    })?;
                let docs = collect_session_documents(cursor, session).await?;
                return docs
                    .into_iter()
                    .map(|doc| document_to_stored_resource(&doc, tenant, resource_type))
                    .collect();
            }
            return self
                .scan_absent_in_bundle_transaction(
                    db,
                    session,
                    tenant,
                    resource_type,
                    filter,
                    &missing,
                    &missing_support,
                )
                .await;
        }

        let tenant_id = tenant.tenant_id().as_str();
        let search_index = db.collection::<Document>(MongoBackend::SEARCH_INDEX_COLLECTION);

        const PROBE_LIMIT: i64 = 2;
        const BATCH_SIZE: i64 = 128;

        // #1206: cache each composite's driver-arm probe (component filters +
        // counts already resolved) so the winning index, if composite,
        // doesn't re-probe below — mirrors `matching_resource_ids` in
        // `search_impl.rs`.
        let mut composite_probes: HashMap<usize, (Document, i64)> = HashMap::new();

        let driver_idx = {
            let mut best: Option<(usize, i64)> = None;
            for (i, param) in index_params.iter().enumerate() {
                let count = if param.param_type == SearchParamType::Composite {
                    match self
                        .composite_driver_probe(
                            &search_index,
                            tenant_id,
                            resource_type,
                            param,
                            PROBE_LIMIT as u64,
                            Some(&mut *session),
                        )
                        .await?
                    {
                        None => return Ok(Vec::new()),
                        Some((filter, count)) => {
                            let count = count as i64;
                            composite_probes.insert(i, (filter, count));
                            count
                        }
                    }
                } else {
                    let filter = self.build_search_index_filter(tenant_id, resource_type, param)?;
                    let pipeline = vec![
                        doc! { "$match": filter },
                        doc! { "$limit": PROBE_LIMIT },
                        doc! { "$group": { "_id": "$resource_id" } },
                        doc! { "$count": "n" },
                    ];
                    let cursor = search_index
                        .aggregate(pipeline)
                        .session(&mut *session)
                        .await
                        .map_err(|e| {
                            internal_driver_error("Failed probe for ifNoneExist driver", e)
                        })?;
                    let probe_docs = collect_session_documents(cursor, session).await?;
                    let count = probe_docs
                        .first()
                        .and_then(|d| d.get_i32("n").ok())
                        .map(|n| n as i64)
                        .unwrap_or(0);
                    if count == 0 {
                        return Ok(Vec::new());
                    }
                    count
                };
                if best.is_none_or(|(_, prev)| count < prev) {
                    best = Some((i, count));
                }
            }
            best.map(|(i, _)| i).unwrap_or(0)
        };

        // Every composite index visited above has its probe result cached,
        // so `driver_idx` pointing at a composite always finds an entry
        // here; a plain param never has one and falls through as before.
        let driver_filter = if let Some((filter, _)) = composite_probes.remove(&driver_idx) {
            filter
        } else {
            self.build_search_index_filter(tenant_id, resource_type, index_params[driver_idx])?
        };

        let mut last_index_id: Option<Bson> = None;
        let mut matches: Vec<StoredResource> = Vec::with_capacity(2);
        let mut matched_ids: HashSet<String> = HashSet::new();
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);

        loop {
            let page_filter = match &last_index_id {
                Some(last_id) => doc! {
                    "$and": [driver_filter.clone(), { "_id": { "$gt": last_id.clone() } }]
                },
                None => driver_filter.clone(),
            };

            let mut cursor = search_index
                .find(page_filter)
                .sort(doc! { "_id": 1 })
                .projection(doc! { "_id": 1, "resource_id": 1 })
                .limit(BATCH_SIZE)
                .session(&mut *session)
                .await
                .map_err(|e| {
                    internal_driver_error("Failed to page search_index for ifNoneExist", e)
                })?;

            let mut candidate_ids: HashSet<String> = HashSet::new();
            let mut docs_read: i64 = 0;

            while cursor
                .advance(&mut *session)
                .await
                .map_err(|e| internal_driver_error("Failed to advance search_index cursor", e))?
            {
                let doc = cursor.deserialize_current().map_err(|e| {
                    internal_error(format!("Failed to deserialize search_index doc: {}", e))
                })?;
                last_index_id = doc.get("_id").cloned();
                docs_read += 1;
                if let Ok(rid) = doc.get_str("resource_id") {
                    candidate_ids.insert(rid.to_string());
                }
            }

            if docs_read == 0 {
                break;
            }

            for (i, param) in index_params.iter().enumerate() {
                if candidate_ids.is_empty() {
                    continue;
                }
                // Same reasoning as `matching_resource_ids`: a composite's
                // driver arm only proves its most selective component
                // matched, so every composite here — including the driver —
                // still needs the grouped pair check (#1206).
                if param.param_type == SearchParamType::Composite {
                    let passing = self
                        .composite_pair_check(
                            &search_index,
                            tenant_id,
                            resource_type,
                            param,
                            &candidate_ids,
                            None,
                            Some(&mut *session),
                        )
                        .await?;
                    candidate_ids.retain(|id| passing.contains(id));
                    continue;
                }
                if i == driver_idx {
                    continue;
                }
                let param_filter =
                    self.build_search_index_filter(tenant_id, resource_type, param)?;
                let bounded_filter = doc! {
                    "$and": [
                        param_filter,
                        { "resource_id": { "$in": candidate_ids.iter().cloned().collect::<Vec<_>>() } }
                    ]
                };
                let passing: HashSet<String> = search_index
                    .distinct("resource_id", bounded_filter)
                    .session(&mut *session)
                    .await
                    .map_err(|e| {
                        internal_driver_error("Failed distinct for ifNoneExist intersection", e)
                    })?
                    .into_iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect();
                candidate_ids.retain(|id| passing.contains(id));
            }

            if !missing.is_empty() && !candidate_ids.is_empty() {
                candidate_ids = self
                    .retain_absent_in_bundle_transaction(
                        db,
                        session,
                        tenant_id,
                        resource_type,
                        &missing,
                        &missing_support,
                        candidate_ids,
                    )
                    .await?;
            }
            candidate_ids.retain(|id| !matched_ids.contains(id));
            if !candidate_ids.is_empty() {
                let remaining = (2 - matches.len()) as i64;
                // #1602: `_id` / `_lastUpdated` live on the `resources`
                // document, not in `search_index` (they were filtered out of
                // `index_params` above), so the index intersection never
                // applied them. Apply them here through the same
                // `build_resource_filter` the `index_params.is_empty()` branch
                // uses. Filtering at the fetch keeps the two-match limit
                // exact: the paging loop continues until two candidates
                // survive or the index runs out.
                let resource_query = SearchQuery {
                    resource_type: resource_type.to_string(),
                    parameters: typed_params
                        .iter()
                        .filter(|p| matches!(p.name.as_str(), "_id" | "_lastUpdated"))
                        .cloned()
                        .collect(),
                    count: Some(2),
                    ..Default::default()
                };
                let resource_filter = self.build_resource_filter(
                    tenant_id,
                    resource_type,
                    &resource_query,
                    &MissingSupport::none(),
                    None,
                    None,
                )?;
                let fetch_filter = doc! {
                    "$and": [
                        resource_filter,
                        { "id": { "$in": candidate_ids.into_iter().collect::<Vec<_>>() } }
                    ]
                };
                let mut res_cursor = resources
                    .find(fetch_filter)
                    .limit(remaining)
                    .session(&mut *session)
                    .await
                    .map_err(|e| {
                        internal_driver_error("Failed to fetch resources for ifNoneExist", e)
                    })?;

                while res_cursor
                    .advance(&mut *session)
                    .await
                    .map_err(|e| internal_driver_error("Failed to advance resources cursor", e))?
                {
                    let doc = res_cursor.deserialize_current().map_err(|e| {
                        internal_error(format!("Failed to deserialize resource doc: {}", e))
                    })?;
                    let resource = document_to_stored_resource(&doc, tenant, resource_type)?;
                    if matched_ids.insert(resource.id().to_string()) {
                        matches.push(resource);
                    }
                }
            }

            if matches.len() >= 2 || docs_read < BATCH_SIZE {
                break;
            }
        }

        Ok(matches)
    }

    /// Classifies a conditional entry's `:missing=true` criteria once, after
    /// the same freshness probe search runs (#1999, #2007).
    async fn classify_missing_in_bundle_transaction(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        missing: &[&SearchParameter],
    ) -> MissingSupport {
        if missing.is_empty() {
            return MissingSupport::none();
        }
        let tenant_id = tenant.tenant_id().as_str();
        let query = SearchQuery {
            resource_type: resource_type.to_string(),
            parameters: missing.iter().map(|p| (*p).clone()).collect(),
            ..Default::default()
        };
        self.refresh_missing_metadata_freshness(tenant_id, &query)
            .await;
        self.classify_missing(tenant_id, resource_type, &query)
    }

    /// Keeps the `candidates` every `:missing=true` criterion holds for, read
    /// in the transaction's session so earlier writes of the Bundle count:
    /// `missing_params` with the value-index fallback where it answers the
    /// parameter, the absence of a value row otherwise — the same routes
    /// search takes. The cost follows the candidate batch, not the type.
    #[allow(clippy::too_many_arguments)]
    async fn retain_absent_in_bundle_transaction(
        &self,
        db: &mongodb::Database,
        session: &mut ClientSession,
        tenant_id: &str,
        resource_type: &str,
        missing: &[&SearchParameter],
        missing_support: &MissingSupport,
        mut candidates: HashSet<String>,
    ) -> StorageResult<HashSet<String>> {
        let search_index = db.collection::<Document>(MongoBackend::SEARCH_INDEX_COLLECTION);
        for param in missing {
            if candidates.is_empty() {
                break;
            }
            if missing_support.is_resource_parameter(param) {
                candidates = self
                    .metadata_missing_ids(
                        db,
                        tenant_id,
                        resource_type,
                        param,
                        Some(&candidates),
                        Some(&mut *session),
                    )
                    .await?;
                continue;
            }
            let mut presence =
                super::search_impl::missing_presence_filter(tenant_id, resource_type, param);
            presence.insert(
                "resource_id",
                doc! { "$in": candidates.iter().cloned().collect::<Vec<_>>() },
            );
            let present: HashSet<String> = search_index
                .distinct("resource_id", presence)
                .session(&mut *session)
                .await
                .map_err(|e| {
                    internal_driver_error("Failed presence distinct for missing criteria", e)
                })?
                .into_iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            candidates.retain(|id| !present.contains(id));
        }
        Ok(candidates)
    }

    /// Criteria with no search-index parameter to drive from: only
    /// `_id` / `_lastUpdated` (in `filter`) and `:missing=true`. The entry
    /// needs at most two matches, so an unsorted cursor over `filter` is read
    /// in batches, each checked by [`Self::retain_absent_in_bundle_transaction`],
    /// until two match or the type runs out. Metadata-answered criteria also
    /// narrow the cursor itself through `idx_resources_missing_params`.
    #[allow(clippy::too_many_arguments)]
    async fn scan_absent_in_bundle_transaction(
        &self,
        db: &mongodb::Database,
        session: &mut ClientSession,
        tenant: &TenantContext,
        resource_type: &str,
        filter: Document,
        missing: &[&SearchParameter],
        missing_support: &MissingSupport,
    ) -> StorageResult<Vec<StoredResource>> {
        const BATCH_SIZE: usize = 512;
        let tenant_id = tenant.tenant_id().as_str();
        let mut conditions = vec![filter];
        conditions.extend(
            missing
                .iter()
                .filter(|p| missing_support.is_resource_parameter(p))
                .map(|p| super::search_impl::missing_resource_condition(&p.name)),
        );
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        let mut cursor = resources
            .find(doc! { "$and": conditions })
            .projection(doc! { "_id": 0, "id": 1 })
            .batch_size(BATCH_SIZE as u32)
            .session(&mut *session)
            .await
            .map_err(|e| {
                internal_driver_error("Failed to scan resources for missing criteria", e)
            })?;
        let mut matched: Vec<String> = Vec::with_capacity(2);
        let mut batch: HashSet<String> = HashSet::with_capacity(BATCH_SIZE);
        loop {
            let more = cursor
                .advance(&mut *session)
                .await
                .map_err(|e| internal_driver_error("Failed to advance missing-criteria scan", e))?;
            if more {
                let doc = cursor.deserialize_current().map_err(|e| {
                    internal_error(format!("Failed to deserialize resource id: {e}"))
                })?;
                if let Ok(id) = doc.get_str("id") {
                    batch.insert(id.to_string());
                }
                if batch.len() < BATCH_SIZE {
                    continue;
                }
            }
            if !batch.is_empty() {
                let absent = self
                    .retain_absent_in_bundle_transaction(
                        db,
                        session,
                        tenant_id,
                        resource_type,
                        missing,
                        missing_support,
                        std::mem::take(&mut batch),
                    )
                    .await?;
                matched.extend(absent.into_iter().take(2 - matched.len()));
            }
            if matched.len() >= 2 || !more {
                break;
            }
        }
        if matched.is_empty() {
            return Ok(Vec::new());
        }
        let cursor = resources
            .find(doc! {
                "tenant_id": tenant_id,
                "resource_type": resource_type,
                "is_deleted": false,
                "id": { "$in": matched },
            })
            .session(&mut *session)
            .await
            .map_err(|e| {
                internal_driver_error("Failed to fetch resources for missing criteria", e)
            })?;
        collect_session_documents(cursor, session)
            .await?
            .into_iter()
            .map(|doc| document_to_stored_resource(&doc, tenant, resource_type))
            .collect()
    }

    /// Matches `ifNoneExist` criteria against the raw `resources` documents.
    ///
    /// Search is offloaded, so there are no `search_index` rows to consult;
    /// the match runs inside the transaction session (read-your-writes).
    /// Criteria arrive typed by the shared conditional builder
    /// ([`MongoBackend::build_search_parameters`]), which already applied
    /// registry, empty-value, modifier and `:[type]` validation. This scan
    /// evaluates only the shapes provable against raw documents and fails
    /// closed on everything else — never silently ignoring a criterion
    /// (which widens the match) nor silently failing to match (which creates
    /// duplicates).
    ///
    /// Supported: `_id` / `_lastUpdated` (via [`MongoBackend::build_resource_filter`],
    /// the same predicates direct search uses) and plain `identifier` values
    /// in `code`, `|code`, or `system|code` form with a nonempty code (`|code`
    /// matches any system, same as Mongo direct search). Comma-separated
    /// values OR within one parameter; repeated parameters AND.
    async fn if_none_exist_offloaded_scan(
        &self,
        db: &mongodb::Database,
        session: &mut ClientSession,
        tenant: &TenantContext,
        resource_type: &str,
        params: &[SearchParameter],
    ) -> StorageResult<Vec<StoredResource>> {
        let tenant_id = tenant.tenant_id().as_str();

        // Anything outside the evaluatable set is rejected, not ignored:
        // silently dropping a criterion widens the match.
        for param in params {
            match param.name.as_str() {
                "_id" | "_lastUpdated" | "identifier" => {}
                other => {
                    return Err(StorageError::Search(
                        crate::error::SearchError::QueryParseError {
                            message: format!(
                                "ifNoneExist parameter '{other}' cannot be evaluated \
                                 against the resource collection when search is offloaded; \
                                 use a supported parameter (_id, _lastUpdated, identifier) \
                                 or disable search offloading"
                            ),
                        },
                    ));
                }
            }
        }

        let mut conditions: Vec<Document> = Vec::new();

        // `_id` / `_lastUpdated` reuse the resource-level predicates direct
        // search builds (prefix-aware, dates validated); they carry the
        // tenant / type / live-only base with them.
        let resource_params: Vec<SearchParameter> = params
            .iter()
            .filter(|p| matches!(p.name.as_str(), "_id" | "_lastUpdated"))
            .cloned()
            .collect();
        if resource_params.is_empty() {
            conditions.push(doc! {
                "tenant_id": tenant_id,
                "resource_type": resource_type,
                "is_deleted": false,
            });
        } else {
            let query = SearchQuery {
                resource_type: resource_type.to_string(),
                parameters: resource_params,
                count: Some(2),
                ..Default::default()
            };
            conditions.push(self.build_resource_filter(
                tenant_id,
                resource_type,
                &query,
                &MissingSupport::none(),
                None,
                None,
            )?);
        }

        // Plain `identifier` values against the raw `data.identifier` array.
        // One parameter's comma-separated values OR; repeated parameters AND
        // through the top-level `$and`.
        for param in params.iter().filter(|p| p.name.as_str() == "identifier") {
            Self::validate_offloaded_identifier_param(param)?;
            let mut branches: Vec<Bson> = Vec::with_capacity(param.values.len());
            for value in &param.values {
                if value.value.chars().filter(|c| *c == '|').count() > 1 {
                    return Err(StorageError::Search(
                        crate::error::SearchError::QueryParseError {
                            message: format!(
                                "Unsupported value '{}' for ifNoneExist parameter \
                                 'identifier' when search is offloaded: supported forms \
                                 are 'code', '|code' and 'system|code' with a single '|'",
                                value.value
                            ),
                        },
                    ));
                }
                let (system, code) = match value.value.split_once('|') {
                    Some((system, code)) => (system, code),
                    None => ("", value.value.as_str()),
                };
                if code.is_empty() {
                    return Err(StorageError::Search(
                        crate::error::SearchError::QueryParseError {
                            message: "Unsupported empty code for ifNoneExist parameter \
                                      'identifier' when search is offloaded: supported \
                                      forms are 'code', '|code' and 'system|code' with a \
                                      nonempty code"
                                .to_string(),
                        },
                    ));
                }
                let mut elem_match = Document::new();
                if !system.is_empty() {
                    elem_match.insert("system", system);
                }
                elem_match.insert("value", code);
                branches.push(Bson::Document(
                    doc! { "data.identifier": { "$elemMatch": elem_match } },
                ));
            }
            if branches.is_empty() {
                return Err(StorageError::Search(
                    crate::error::SearchError::QueryParseError {
                        message: "ifNoneExist parameter 'identifier' carries no value; \
                                  nothing was written"
                            .to_string(),
                    },
                ));
            } else if branches.len() == 1 {
                match branches.remove(0) {
                    Bson::Document(condition) => conditions.push(condition),
                    _ => unreachable!("identifier branches are documents"),
                }
            } else {
                conditions.push(doc! { "$or": Bson::Array(branches) });
            }
        }

        let filter = if conditions.len() == 1 {
            conditions.remove(0)
        } else {
            doc! { "$and": Bson::Array(conditions.into_iter().map(Bson::Document).collect()) }
        };

        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        let mut matches: Vec<StoredResource> = Vec::with_capacity(2);
        let mut cursor = resources
            .find(filter)
            .limit(2)
            .session(&mut *session)
            .await
            .map_err(|e| {
                internal_driver_error("Failed to scan resources for offloaded ifNoneExist", e)
            })?;

        while cursor.advance(&mut *session).await.map_err(|e| {
            internal_driver_error(
                "Failed to advance resources cursor for offloaded ifNoneExist",
                e,
            )
        })? {
            let doc = cursor.deserialize_current().map_err(|e| {
                internal_error(format!(
                    "Failed to deserialize resource for offloaded ifNoneExist: {}",
                    e
                ))
            })?;
            matches.push(document_to_stored_resource(&doc, tenant, resource_type)?);
        }

        Ok(matches)
    }

    /// Keep the raw-document scan fail-closed if the conditional builder's
    /// typed-parameter contract changes. This check needs no database session.
    fn validate_offloaded_identifier_param(param: &SearchParameter) -> StorageResult<()> {
        if param.param_type != SearchParamType::Token {
            return Err(StorageError::Search(
                crate::error::SearchError::QueryParseError {
                    message: format!(
                        "ifNoneExist parameter 'identifier' cannot be evaluated \
                         against the resource collection when search is offloaded: \
                         unsupported parameter type '{}'",
                        param.param_type
                    ),
                },
            ));
        }
        if let Some(modifier) = param.modifier.as_ref() {
            return Err(StorageError::Search(
                crate::error::SearchError::UnsupportedModifier {
                    modifier: modifier.to_string(),
                    param_type: param.param_type.to_string(),
                },
            ));
        }
        for value in &param.values {
            if value.prefix != SearchPrefix::Eq {
                return Err(StorageError::Search(
                    crate::error::SearchError::QueryParseError {
                        message: format!(
                            "Unsupported prefix '{}' for ifNoneExist parameter \
                             'identifier' when search is offloaded",
                            value.prefix
                        ),
                    },
                ));
            }
        }
        Ok(())
    }

    /// Decides where a resource's search rows are written: `Some(docs)` when
    /// they go into the Bundle's transaction, `None` when they do not.
    ///
    /// Nothing is written in the transaction while search is offloaded, and
    /// nothing when the Bundle defers the type (#1975), in which case the
    /// resource is only noted for the post-commit step.
    ///
    /// The rows come from `docs`, which the caller built from the same
    /// extraction as the resource's `missing_params`. A deferred type's `docs`
    /// are empty: a create and an update both skip the extraction for a type
    /// the Bundle defers (`BundleWrites::pending_marker`), because its rows are
    /// built after commit and so are its `missing_params` and
    /// `missing_params_fp`, from one extraction of the stored document
    /// (#1975, #2035). An update that defers leaves the document with the
    /// marker and no `missing_params`, as a deferred create does.
    fn search_rows_in_transaction(
        &self,
        writes: &mut BundleWrites,
        resource_type: &str,
        resource_id: &str,
        docs: SearchIndexDocuments,
    ) -> Option<SearchIndexDocuments> {
        if self.is_search_offloaded() {
            return None;
        }

        if let Some(deferred) = writes
            .deferred
            .as_mut()
            .filter(|deferred| deferred.defers(resource_type))
        {
            deferred.record(resource_type, resource_id);
            return None;
        }

        Some(docs)
    }

    /// Writes a resource's search rows inside the Bundle's transaction, or, when
    /// the Bundle defers them for this type (#1975), only notes the resource for
    /// the post-commit step: neither the two deletes nor the inserts run. See
    /// [`Self::search_rows_in_transaction`]. A deferred type's `missing_params`
    /// are not "already on the resource document" either: the caller skipped
    /// the extraction, so the update removed them and the post-commit step
    /// writes them (#2035). A create stages its rows with its document instead
    /// (#1977).
    #[allow(clippy::too_many_arguments)]
    async fn index_resource_in_bundle_transaction(
        &self,
        db: &mongodb::Database,
        session: &mut ClientSession,
        tenant_id: &str,
        resource_type: &str,
        resource_id: &str,
        docs: SearchIndexDocuments,
        writes: &mut BundleWrites,
    ) -> StorageResult<()> {
        let Some(docs) = self.search_rows_in_transaction(writes, resource_type, resource_id, docs)
        else {
            return Ok(());
        };

        self.delete_search_index_rows_for(
            db,
            tenant_id,
            resource_type,
            Bson::String(resource_id.to_string()),
            Some(&mut *session),
        )
        .await?;

        self.insert_search_index_documents(db, docs, Some(session))
            .await
    }

    /// Deletes a resource's search rows inside the Bundle's transaction, or,
    /// when the Bundle defers them for this type (#1975), only notes the
    /// resource: the post-commit step finds it deleted and leaves it no rows.
    async fn delete_search_index_in_bundle_transaction(
        &self,
        db: &mongodb::Database,
        session: &mut ClientSession,
        tenant_id: &str,
        resource_type: &str,
        resource_id: &str,
        writes: &mut BundleWrites,
    ) -> StorageResult<()> {
        if self.is_search_offloaded() {
            return Ok(());
        }

        if let Some(deferred) = writes
            .deferred
            .as_mut()
            .filter(|deferred| deferred.defers(resource_type))
        {
            deferred.record(resource_type, resource_id);
            return Ok(());
        }

        self.delete_search_index_rows_for(
            db,
            tenant_id,
            resource_type,
            Bson::String(resource_id.to_string()),
            Some(session),
        )
        .await
    }

    fn parse_url(&self, url: &str) -> StorageResult<(String, String)> {
        match parse_bundle_entry_target(url)? {
            BundleEntryTarget::Instance { resource_type, id } => Ok((resource_type, id)),
            BundleEntryTarget::Conditional { .. } => Err(StorageError::Validation(
                crate::error::ValidationError::InvalidReference {
                    reference: url.to_string(),
                    message: "Expected an instance URL".to_string(),
                },
            )),
        }
    }
}

/// The open session's conditional search, lent to reference pinning.
struct MongoBundleMatches<'a> {
    backend: &'a MongoBackend,
    db: &'a mongodb::Database,
    session: &'a mut ClientSession,
    tenant: &'a TenantContext,
}

#[async_trait]
impl crate::core::transaction::BundleMatchSource for MongoBundleMatches<'_> {
    async fn find_matches(
        &mut self,
        resource_type: &str,
        criteria: &str,
    ) -> StorageResult<Option<Vec<StoredResource>>> {
        self.backend
            .find_matching_resources_in_bundle_transaction(
                self.db,
                self.session,
                self.tenant,
                resource_type,
                criteria,
            )
            .await
            .map(Some)
    }
}

// ============================================================================
// PurgableStorage
//
// MongoDB stores resources across four collections — `resources`,
// `resource_history`, `search_index`, and `search_index_contained` — the same
// shape SQLite uses (plus the #1160 contained-rows split), so purge is the
// same four deletes keyed by (tenant_id, resource_type, id), then a blanking of
// the resource's prior bodies in the bulk-submit change log and a delete of its
// sync failures (#2279). Note that the ordinary `delete` is a *soft* delete: it
// flips `is_deleted` and writes a tombstone. Purge is the only path that removes
// the bytes.
//
// What is atomic (#2146). `purge` of one resource is one transaction where the
// deployment has them: the count of its versions, the six writes and the commit
// run in a session, with the replay, the lost-race and the unknown-commit
// handling of every single-resource write (`purge_in_transaction`). A failure
// leaves every collection as it was. What is not:
//
// - A standalone `mongod` has no transactions, so the same commands run one at
//   a time (`purge_without_transaction`). A crash or a failed command between
//   two of them leaves what the later ones would have removed. A repeated
//   purge finishes it: `NotFound` is answered only when the six writes changed
//   nothing, so a resource of which anything is left (history, search rows, a
//   prior body in the change log, a sync failure) is purged again. That also
//   finishes a purge that an earlier version of this code left half-done.
// - A resource whose purge outgrows what one transaction may write
//   (`TransactionTooLargeForCache`, 388, a very long history) is purged the same
//   way, without a transaction, with a WARN. So is one whose transaction the
//   database rolls back under cache pressure (365, or a 112 that names the
//   eviction) twice in a row, 100 ms apart: the first rollback gets one more
//   transactional try, because it may have been the cache's load at that moment,
//   and a second one is read as the purge's own size. These succeeded before
//   #2146, so they still do, and a purge never answers the "rolled back under
//   cache pressure" `503`. A resource with more versions than
//   `purge_transaction_max_versions` never starts a transaction: the REST layer
//   drops a request after `HFS_REQUEST_TIMEOUT`, which aborts its transaction,
//   so a transaction that needs longer would be rolled back on every call. That
//   limit bounds the time the transaction takes, not the cache it holds: on a
//   small cache a purge under the limit can still be rolled back under cache
//   pressure, and the second try and the fallback above are what handle it.
// - `purge_all` is one transaction per batch of ids, not one for the type. A
//   batch that fails returns its error; the batches before it stay purged and
//   the rest is untouched, so a repeated call continues. The type-wide deletes
//   that follow the batches, which include `resources` and the sync failures,
//   are sessionless: a resource created after the last id was read is purged
//   by them, whole, unless it is created while they run.
// - The search rows of a `purge` are removed once more, sessionless, after the
//   commit (`sweep_purged_rows`); if that fails the purge has still committed
//   and a repeat removes what is left.
//
// `resources` goes first in every spelling, in the transaction and out of it,
// because of the one writer that this order protects: a `$reindex` page. It
// inserts its rows without a transaction and then reads `resources`; one that no
// longer finds the resource removes what it wrote, and one that still finds it
// ran before the delete of the resource, so everything it wrote is there for the
// deletes of the rows that follow (the protocol of `purge_tenant_data`, #2259,
// #2310). A transaction reads one snapshot, though, and does not see a row such
// a page inserts after it, which is why `purge` sweeps the rows again after its
// commit.
//
// A bulk-submit batch is not protected. Its check is of its manifest
// (`manifest_exists`, `bulk_ingest.rs`), which only a tenant purge removes, not of
// the resources it wrote. A batch that writes the same id while it is purged can
// leave a history row, search rows and a `previous_content` body behind after a
// purge that answered `Ok`. That hole is older than #2146, and this change does
// not close it.
// ============================================================================

#[async_trait]
impl PurgableStorage for MongoBackend {
    /// Removes one resource, with all its versions, rows, prior bodies and sync
    /// failures, and answers `NotFound` when the purge changed nothing: no
    /// document of the resource was left in any of the collections it removes
    /// from. One transaction on a replica set or a mongos, one command at a time
    /// on a standalone server, and the same way when the transaction is too large
    /// (388), is rolled back under cache pressure twice in a row, or the resource
    /// has more versions than `purge_transaction_max_versions`; see the notes
    /// above for what each does and does not guarantee. A purge the server keeps
    /// aborting for another reason (a write conflict that does not go away)
    /// answers [`BackendError::Unavailable`] (`503`) and changed nothing. A purge
    /// never answers `503` for cache pressure: it goes on without a transaction.
    async fn purge(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
    ) -> StorageResult<()> {
        let scope = PurgeScope::one(tenant.tenant_id().as_str(), resource_type, id);
        match self.purge_in_transaction(&scope).await? {
            PurgeAttempt::Committed { .. } => {
                self.sweep_purged_rows(&scope).await;
                Ok(())
            }
            // A standalone server: the same commands, one at a time.
            PurgeAttempt::NoTransactions => {
                self.purge_without_transaction(&scope).await.map(|_| ())
            }
            // A purge of one resource has nothing smaller to try: it runs
            // without a transaction, as it did before #2146.
            PurgeAttempt::Refused(refusal) => {
                warn_purging_without_a_transaction(&scope, &refusal);
                self.purge_without_transaction(&scope).await.map(|_| ())
            }
        }
    }

    /// Removes every resource of a type from `tenant`, and returns how many
    /// `resources` documents were removed.
    ///
    /// With transactions the type goes in batches of at most
    /// [`PURGE_ALL_BATCH_IDS`] ids, one transaction per batch ([`PurgeScope`]).
    /// A batch is not "a `purge` of each id": it answers no `NotFound`, does not
    /// sweep the rows again after its commit, and does not delete the sync
    /// failures, because that delete matches no index and would scan the whole
    /// ledger once per batch. Each batch removes its ids from the four
    /// collections and blanks their prior bodies. The ids are read from the
    /// primary, in `id` order, so a batch that committed is never read again. A
    /// type-wide delete in one transaction would outgrow the cache on a large
    /// type, and one without a transaction outlives the REST request timeout,
    /// which then never sends the commands that follow it (#2146).
    ///
    /// A batch of more than one id that cannot run in a transaction is halved:
    /// one that is too large for the cache (388), one rolled back for cache
    /// pressure, one whose resources have more versions in all than
    /// `purge_transaction_max_versions`. After a refusal for the cache the call
    /// pauses 25 ms before it reads the next ids, as `deferred_index.rs` does. The
    /// halving is logged at WARN each time, except that of the version limit,
    /// which is logged at WARN the first time in a call and at DEBUG after that.
    /// The size doubles only after [`PURGE_ALL_GROW_AFTER`] batches in a row were
    /// purged at the current size, up to [`PURGE_ALL_BATCH_IDS`], and any refusal
    /// starts that count again: a type whose batches overflow the cache by their
    /// total size would otherwise commit one batch and have the next rolled back
    /// for ever, every second transaction a write set the server throws away.
    ///
    /// A batch of one id that cannot run in a transaction is purged as `purge`
    /// purges one resource: a rollback for cache pressure gets one more
    /// transactional try after 100 ms, and the second refusal, a 388 or a version
    /// count over the limit goes through the sessionless commands, with the WARN.
    /// A call never answers `503` for cache pressure.
    ///
    /// After the last batch one sessionless type-wide sweep removes what no batch
    /// named: the `resources` documents, the history, the rows and the prior
    /// bodies of an id the batches did not read, and the sync failures of the
    /// whole type. Its count is added to the call's. A resource created after
    /// the last id was read is therefore purged whole, with its history and
    /// rows, as the type-wide deletes of the code before #2146 did; one created
    /// while the sweep itself runs can still be left half-purged (its
    /// `resources` document removed and its rows kept, or the reverse). The
    /// sweep removes the history, the rows and the prior bodies of an id that is
    /// no longer in `resources` too (a purge of an earlier version of this code
    /// that stopped part-way). Its failure is an error, unlike the sweep after
    /// one `purge`, because nothing else removes those leftovers.
    ///
    /// Not atomic across batches: the call is a sequence of transactions. A batch
    /// that fails for good returns its error, after one WARN that says how many
    /// resources this call had purged; the batches before it stay purged and every
    /// other id is untouched in all collections, so a repeated call continues. A
    /// call that is dropped before it finishes, as the REST layer drops a handler
    /// that outlives `HFS_REQUEST_TIMEOUT`, logs one WARN with the same count
    /// (when it purged any) and the words "dropped before it finished"; its
    /// transaction in flight is aborted and the batches before it stay purged. The
    /// count of a failed or dropped call is lost, and a repeat returns only what
    /// it purged itself. A resource of the type created while the call runs may
    /// be purged or not. The sync failures of every resource of the type are
    /// removed, whatever its age.
    ///
    /// A standalone server has no transactions. The first batch's ids are read
    /// and then the attempt's `hello` finds out there are none; the ids are
    /// dropped and the type-wide deletes of the code before #2146 run:
    /// `resources` counted and deleted first, then history, rows, prior bodies and
    /// sync failures, one command at a time. A repeated call finishes a stopped
    /// one.
    async fn purge_all(&self, tenant: &TenantContext, resource_type: &str) -> StorageResult<u64> {
        let db = self.get_database().await?;
        self.discard_reindex_checkpoint(tenant.tenant_id().as_str())
            .await?;
        let mut run = PurgeAllRun::new(tenant.tenant_id().as_str(), resource_type);
        match self.purge_all_batches(&db, &mut run).await {
            Ok(()) => Ok(run.finished()),
            Err(err) => {
                run.failed(&err);
                Err(err)
            }
        }
    }
}

/// What one `purge_all` call has done so far, and what it logs if it ends without
/// saying how many resources it purged (#2146): it owns the tenant, the type and
/// the running count.
///
/// The REST layer drops the handler of a request after `HFS_REQUEST_TIMEOUT`, and
/// for a large type that is how every call but the last one ends, by design. Then
/// neither the error path of [`PurgableStorage::purge_all`] nor the handler's audit
/// event runs, and nothing would say how many resources that call erased. So the
/// guard is armed from the start and disarmed by [`Self::finished`] and
/// [`Self::failed`]; dropped while armed with a count above 0 it logs one WARN.
struct PurgeAllRun {
    tenant_id: String,
    resource_type: String,
    /// The `resources` documents this call has removed so far.
    purged: u64,
    armed: bool,
}

impl PurgeAllRun {
    fn new(tenant_id: &str, resource_type: &str) -> Self {
        Self {
            tenant_id: tenant_id.to_string(),
            resource_type: resource_type.to_string(),
            purged: 0,
            armed: true,
        }
    }

    /// The call ended with `Ok`: disarms the guard and returns the count.
    fn finished(&mut self) -> u64 {
        self.armed = false;
        self.purged
    }

    /// The call ended with `err`: disarms the guard, and logs one WARN with the
    /// count when this call had purged something.
    fn failed(&mut self, err: &StorageError) {
        self.armed = false;
        if self.purged > 0 {
            tracing::warn!(
                tenant = %self.tenant_id,
                resource_type = %self.resource_type,
                purged = self.purged,
                "mongodb purge_all stopped with an error after purging some resources; \
                 they stay purged and a repeated call continues: {err}"
            );
        }
    }
}

impl Drop for PurgeAllRun {
    fn drop(&mut self) {
        if self.armed && self.purged > 0 {
            tracing::warn!(
                tenant = %self.tenant_id,
                resource_type = %self.resource_type,
                purged = self.purged,
                "mongodb purge_all was dropped before it finished (a request timeout or a \
                 cancelled request) after purging some resources; they stay purged and a \
                 repeated call continues"
            );
        }
    }
}

/// The most ids one `purge_all` transaction removes (#2146): small enough that a
/// batch of resources with rows and a few versions each stays well under what one
/// transaction may write, large enough that a type of a million resources is two
/// thousand transactions and not a million. A batch the cache cannot hold, or
/// whose versions are over `purge_transaction_max_versions`, is halved
/// ([`smaller_purge_batch`]) and grows back ([`PurgeBatchSize`]).
const PURGE_ALL_BATCH_IDS: usize = 500;

/// How many batches in a row `purge_all` must purge at its current size before it
/// doubles the size (#2146). Doubling after every commit would settle a type whose
/// batches overflow the cache by their total size into "commit 62 ids, have 124
/// rolled back, commit 62, have 124 rolled back": every second transaction a full
/// write set that the server throws away, adding cache pressure for everyone else.
const PURGE_ALL_GROW_AFTER: u32 = 4;

/// How long `purge_all` pauses after a batch the cache refused (388 or a rollback
/// under cache pressure) before it reads the next ids (#2146). It is the pause
/// `deferred_index.rs` takes after a cache refusal (an inline `25` there, no
/// constant to reuse), so the two writers that halve a batch back off alike. No
/// pause follows a refusal for the version limit: that one wrote nothing.
const PURGE_CACHE_REFUSAL_PAUSE: std::time::Duration = std::time::Duration::from_millis(25);

/// How long a purge of one resource (or a `purge_all` batch of one id) waits after
/// its transaction was rolled back under cache pressure before it runs the
/// transaction once more (#2146). The rollback may have been the cache's load at
/// that moment, which another writer's work changes; the pause gives it a moment.
const PURGE_CACHE_PRESSURE_RETRY_PAUSE: std::time::Duration = std::time::Duration::from_millis(100);

/// Default of `MongoBackendConfig::purge_transaction_max_versions` (#2146): the
/// most `resource_history` documents one purge transaction removes.
///
/// The limit exists because a request is dropped after `HFS_REQUEST_TIMEOUT`
/// (30 s by default) and dropping it aborts the transaction. It bounds the time
/// the transaction takes, not the cache it holds. It counts versions only: the
/// search rows are not counted, and neither is the size of anything. On a small
/// cache a purge under the limit can still be rolled back under cache pressure
/// (the table below shows it for a long history of small documents); the second
/// transactional try after 100 ms and the purge without a transaction that
/// follows it (`purge_in_transaction`, `purge`) are what handle that.
///
/// Measured with `the_transactional_purge_of_a_long_history_is_timed` (ignored; it
/// plants N `resource_history` documents of one small Patient, about 0.3 KB each,
/// with `insert_many` and times the transactional purge of that one resource, the
/// guard raised out of the way). A debug build against `mongo:7.0` in Docker, a
/// one-member replica set with `--wiredTigerCacheSizeGB 0.25`, on a Windows laptop,
/// each size twice:
///
/// ```text
/// n=5000    0.09 s  0.09 s  0.09 s  0.09 s   54,868 to 58,614 docs/s   purged
/// n=20000   0.34 s  0.33 s  0.33 s  0.30 s   59,378 to 65,645 docs/s   purged
/// n=50000   0.87 s  0.74 s  0.77 s  0.80 s   57,694 to 67,509 docs/s   purged
/// n=100000  2.07 s  2.13 s                   46,848 to 48,362 docs/s   rolled back under cache pressure
/// n=200000  3.56 s  2.30 s                   56,223 to 86,820 docs/s   rolled back under cache pressure
/// ```
///
/// (Two sessions of two runs each for the three smaller sizes; one session of two
/// runs for the two larger, which were measured once to see where the cache gives
/// out. The seconds of the two larger sizes are the time to the rollback; the purge
/// answered `503` then. Since the second try and the fallback, the same two sizes
/// are purged, whole, after two rolled-back transactions and a purge without one:
/// 6.36 s and 4.93 s for 100,000, 10.26 s and 6.21 s for 200,000, `fell_back` in
/// every run.)
///
/// No 388 came up to 200,000, and the first rollback under cache pressure is
/// somewhere above 50,000 versions on this cache. The choice: the slowest rate of the three sizes asked
/// for, 54,868 docs/s, halved is 27,434 docs/s, which takes about 5 s for 137,000
/// versions, a round 100,000; the cap of 10,000 is lower, so 10,000 it is: about
/// 0.2 s at the measured rate, 0.4 s at half of it. The documents are small, and
/// the count sees neither their size nor the search rows deleted in the same
/// transaction. A resource has rows only for its current version, so for the single
/// long history this limit is about they are few; a batch of many resources can
/// have more rows than versions. A real purge of this many versions can take longer
/// than the table says: the limit is a ceiling on the work counted, not a promise of
/// a time or of a cache footprint.
pub(super) const DEFAULT_PURGE_TRANSACTION_MAX_VERSIONS: u64 = 10_000;

/// The batch size to try after a batch of `len` ids could not run in a
/// transaction: half of it, or `None` for a lone id, which `purge_all` removes
/// without a transaction (#2146).
fn smaller_purge_batch(len: usize) -> Option<usize> {
    (len > 1).then_some(len / 2)
}

/// The batch size to read once the batches at `len` ids have proved it fits:
/// double, up to [`PURGE_ALL_BATCH_IDS`], so one heavy resource does not leave the
/// rest of the type to be purged one id at a time (#2146).
fn grown_purge_batch(len: usize) -> usize {
    len.saturating_mul(2).min(PURGE_ALL_BATCH_IDS)
}

/// The size of `purge_all`'s batches (#2146): [`PURGE_ALL_BATCH_IDS`] to start,
/// halved by a refusal ([`smaller_purge_batch`]), doubled again
/// ([`grown_purge_batch`]) only after [`PURGE_ALL_GROW_AFTER`] batches in a row
/// were purged at the current size. A refusal starts that count again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PurgeBatchSize {
    len: usize,
    purged_in_a_row: u32,
}

impl PurgeBatchSize {
    fn new() -> Self {
        Self {
            len: PURGE_ALL_BATCH_IDS,
            purged_in_a_row: 0,
        }
    }

    /// How many ids the next read asks for.
    fn len(&self) -> usize {
        self.len
    }

    /// A batch of `ids` ids was refused: the run of purged batches is over, and
    /// the next read asks for half as many ids. `None` for a lone id, which
    /// cannot be halved (the size is left as it is).
    fn refused(&mut self, ids: usize) -> Option<usize> {
        self.purged_in_a_row = 0;
        let smaller = smaller_purge_batch(ids)?;
        self.len = smaller;
        Some(smaller)
    }

    /// A batch was purged, in a transaction or, for a lone id, without one.
    fn purged(&mut self) {
        self.purged_in_a_row += 1;
        if self.purged_in_a_row >= PURGE_ALL_GROW_AFTER {
            self.len = grown_purge_batch(self.len);
            self.purged_in_a_row = 0;
        }
    }
}

/// Whether `purge_all` is going round in circles (#2146): its last batch
/// committed and removed no `resources` document (`stalled_on` is that batch's
/// first id), and the next read starts at the same id again. It then stops with an
/// error rather than commit the same empty batch for ever.
fn purge_all_is_stalled(stalled_on: Option<&str>, next_first: &str) -> bool {
    stalled_on == Some(next_first)
}

/// The ids one purge transaction removes (#2146): one resource (`purge`), or a
/// batch of the ids of one type that `purge_all` read from `resources`.
#[derive(Clone, Copy)]
enum PurgeIds<'a> {
    One(&'a str),
    Batch(&'a [String]),
}

/// What one purge transaction removes: `ids` of `resource_type` in `tenant_id`.
///
/// Every filter it builds carries `tenant_id` and `resource_type`, and `id` or
/// `resource_id` as one id or an `$in` of the batch. A purge that touched another
/// tenant or another type would be the worst bug here, so nothing else builds a
/// purge filter.
#[derive(Clone, Copy)]
struct PurgeScope<'a> {
    tenant_id: &'a str,
    resource_type: &'a str,
    ids: PurgeIds<'a>,
}

impl<'a> PurgeScope<'a> {
    fn one(tenant_id: &'a str, resource_type: &'a str, id: &'a str) -> Self {
        Self {
            tenant_id,
            resource_type,
            ids: PurgeIds::One(id),
        }
    }

    fn batch(tenant_id: &'a str, resource_type: &'a str, ids: &'a [String]) -> Self {
        Self {
            tenant_id,
            resource_type,
            ids: PurgeIds::Batch(ids),
        }
    }

    /// The id of a purge of one resource, which answers `NotFound` when its
    /// writes change nothing. `None` for a batch.
    fn single_id(&self) -> Option<&'a str> {
        match self.ids {
            PurgeIds::One(id) => Some(id),
            PurgeIds::Batch(_) => None,
        }
    }

    /// The id to name in a log line: the one resource's, or the only id of a
    /// batch of one.
    fn lone_id(&self) -> Option<&'a str> {
        match self.ids {
            PurgeIds::One(id) => Some(id),
            PurgeIds::Batch([id]) => Some(id),
            PurgeIds::Batch(_) => None,
        }
    }

    /// Whether this is a batch of more than one id, which can be halved.
    fn is_batch_of_many(&self) -> bool {
        matches!(self.ids, PurgeIds::Batch(ids) if ids.len() > 1)
    }

    /// Whether its transaction deletes the sync failures: a purge of one resource
    /// does, in one scan of the ledger, as before #2146. A batch leaves them to
    /// the sweep that follows the batches, since the delete matches no index and
    /// would scan the whole ledger once per batch.
    fn removes_sync_failures(&self) -> bool {
        matches!(self.ids, PurgeIds::One(_))
    }

    /// `id` for one resource, `{ "$in": [...] }` for a batch.
    fn id_match(&self) -> Bson {
        match self.ids {
            PurgeIds::One(id) => Bson::String(id.to_string()),
            PurgeIds::Batch(ids) => Bson::Document(doc! { "$in": ids.to_vec() }),
        }
    }

    /// The filter of `resources` and `resource_history`: the deletes, the count of
    /// versions, and the read of whether the resource exists again.
    fn resources_filter(&self) -> Document {
        doc! {
            "tenant_id": self.tenant_id,
            "resource_type": self.resource_type,
            "id": self.id_match(),
        }
    }

    /// The filter of the rows of `search_index` and `search_index_contained`, and
    /// of the bulk-submit change log: they key the resource as `resource_id`, and
    /// contained rows share their container's.
    fn rows_filter(&self) -> Document {
        doc! {
            "tenant_id": self.tenant_id,
            "resource_type": self.resource_type,
            "resource_id": self.id_match(),
        }
    }

    /// [`Self::rows_filter`] for the change rows that still hold a prior body,
    /// which is what the settling read of a purge looks for. Served by
    /// `idx_bulk_changes_resource`, with the body test applied to the fetched row.
    fn changes_with_body_filter(&self) -> Document {
        let mut filter = self.rows_filter();
        filter.insert("previous_content", doc! { "$ne": Bson::Null });
        filter
    }

    /// The filter of the sync-failure ledger, which keys the resource inside its
    /// compound `_id`. No index serves it: it is a scan of the ledger.
    fn sync_failures_filter(&self) -> Document {
        doc! {
            "_id.tenant_id": self.tenant_id,
            "_id.resource_type": self.resource_type,
            "_id.resource_id": self.id_match(),
        }
    }

    /// What a settling read looks for: the four collections a purge removes
    /// documents from, and the change rows that still hold a prior body, each with
    /// its filter. The sync-failure ledger is not here: a probe of it would scan
    /// the ledger, so a purge that had only a sync failure to remove cannot be
    /// confirmed by a read.
    fn settled_documents(&self) -> [(&'static str, Document); 5] {
        [
            (MongoBackend::RESOURCES_COLLECTION, self.resources_filter()),
            (
                MongoBackend::RESOURCE_HISTORY_COLLECTION,
                self.resources_filter(),
            ),
            (MongoBackend::SEARCH_INDEX_COLLECTION, self.rows_filter()),
            (
                MongoBackend::SEARCH_INDEX_CONTAINED_COLLECTION,
                self.rows_filter(),
            ),
            (
                super::bulk_submit::CHANGES_COLLECTION,
                self.changes_with_body_filter(),
            ),
        ]
    }
}

/// What the six writes of a purge changed (#2146).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct PurgeChanges {
    /// The `resources` documents removed: what `purge_all` counts.
    resources: u64,
    /// Everything changed: the four deletes, the change rows whose prior body was
    /// blanked, and the sync failures removed. `0` means the purge found nothing
    /// of the resource, which is what `NotFound` is answered from.
    total: u64,
}

impl PurgeChanges {
    fn is_empty(&self) -> bool {
        self.total == 0
    }

    fn add(&mut self, changed: u64) {
        self.total = self.total.saturating_add(changed);
    }
}

/// What an attempt at a purge transaction did (#2146).
enum PurgeAttempt {
    /// The transaction committed, or its outcome was settled as committed by a
    /// read; `resources` is how many `resources` documents it removed.
    Committed { resources: u64 },
    /// The deployment has no transactions (a standalone `mongod`). Nothing ran.
    NoTransactions,
    /// The purge cannot run in a transaction, and was aborted or rolled back
    /// with nothing applied. The caller picks what it does instead.
    Refused(PurgeRefusal),
}

/// Why a purge did not run in a transaction although the deployment has them
/// (#2146).
enum PurgeRefusal {
    /// The server rolled the transaction back because its write set will not fit
    /// in the cache (`TransactionTooLargeForCache`, 388). Recognised before the
    /// replay looks at labels: the same writes meet the same cache.
    TooLargeForCache(StorageError),
    /// The server rolled the transaction back under cache pressure (365, or a 112
    /// that names the eviction), for any scope. Nothing was applied. A batch of
    /// more than one id is halved: a smaller one may fit. A lone scope (a
    /// purge of one resource, or a batch of one id) is run in a transaction once
    /// more after a pause, and when that is refused too it is purged without a
    /// transaction ([`MongoBackend::purge_in_transaction`]). A purge never
    /// answers `503` for it.
    CachePressure(StorageError),
    /// The resources have more versions in all than
    /// `purge_transaction_max_versions`, counted first in the transaction, which
    /// was aborted before it wrote anything.
    TooManyVersions { versions: u64, limit: u64 },
}

impl PurgeRefusal {
    /// The version count, for the refusal that is about it.
    fn versions(&self) -> Option<u64> {
        match self {
            Self::TooManyVersions { versions, .. } => Some(*versions),
            Self::TooLargeForCache(_) | Self::CachePressure(_) => None,
        }
    }
}

impl std::fmt::Display for PurgeRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLargeForCache(cause) => {
                write!(f, "the transaction is too large for the cache: {cause}")
            }
            Self::CachePressure(cause) => {
                write!(
                    f,
                    "the transaction was rolled back under cache pressure: {cause}"
                )
            }
            Self::TooManyVersions { versions, limit } => write!(
                f,
                "{versions} versions are more than purge_transaction_max_versions ({limit})"
            ),
        }
    }
}

/// A failed command of a purge. Inside a transaction the driver error is kept
/// and marked ([`ReplayedStep::Purge`]), so [`replay_aborted_writes`] can read
/// its code and labels; without one it is classified like every sessionless
/// command ([`classify_mongodb_error`]).
fn purge_error(in_session: bool, context: &str, err: MongoError) -> StorageError {
    if in_session {
        in_replayed_step(ReplayedStep::Purge, internal_driver_error(context, err))
    } else {
        StorageError::Backend(classify_mongodb_error(context, err))
    }
}

/// `count_documents(filter)` through `session`, when there is one.
async fn purge_count(
    collection: &Collection<Document>,
    filter: Document,
    session: &mut Option<ClientSession>,
) -> Result<u64, MongoError> {
    match session.as_mut() {
        Some(session) => collection.count_documents(filter).session(session).await,
        None => collection.count_documents(filter).await,
    }
}

/// `delete_many(filter)` through `session`, when there is one; returns how many
/// documents it removed.
async fn purge_delete_many(
    collection: &Collection<Document>,
    filter: Document,
    session: &mut Option<ClientSession>,
) -> Result<u64, MongoError> {
    let deleted = match session.as_mut() {
        Some(session) => collection.delete_many(filter).session(session).await?,
        None => collection.delete_many(filter).await?,
    };
    Ok(deleted.deleted_count)
}

/// Logs that a purge is about to run without a transaction although the
/// deployment has them, once, naming the tenant, the type, the id and, when that
/// is the reason, the version count (#2146). A purge that fails like this on a
/// resource with a very long history, or one whose transaction the cache cannot
/// hold, succeeded before the transaction, so it still does.
fn warn_purging_without_a_transaction(scope: &PurgeScope<'_>, refusal: &PurgeRefusal) {
    tracing::warn!(
        tenant = %scope.tenant_id,
        resource_type = %scope.resource_type,
        id = scope.lone_id(),
        versions = refusal.versions(),
        "mongodb purge cannot run in a transaction ({refusal}); purging without a transaction"
    );
}

impl MongoBackend {
    /// The batches of `purge_all` and the sweep that follows them (#2146); `run`
    /// receives the `resources` documents removed so far, so the caller can say
    /// how many a failed or dropped call had purged.
    ///
    /// The size of the batches is [`PurgeBatchSize`]'s: halved by every refusal
    /// of a batch of more than one id, doubled after [`PURGE_ALL_GROW_AFTER`]
    /// batches in a row. A refusal for the cache (388, or a rollback under cache
    /// pressure) is followed by a pause of [`PURGE_CACHE_REFUSAL_PAUSE`], one for
    /// the version limit is not. The halving is logged at WARN, except that of the
    /// version limit after the first one of the call, which goes to DEBUG: with
    /// the default limit a type whose resources average more than 20 versions
    /// would otherwise log a WARN every fifth transaction.
    async fn purge_all_batches(
        &self,
        db: &mongodb::Database,
        run: &mut PurgeAllRun,
    ) -> StorageResult<()> {
        let tenant_id = run.tenant_id.clone();
        let resource_type = run.resource_type.clone();
        let (tenant_id, resource_type) = (tenant_id.as_str(), resource_type.as_str());
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        let mut batch = PurgeBatchSize::new();
        let mut warned_versions = false;
        // The first id of the last batch when it committed and removed no
        // `resources` document.
        let mut stalled_on: Option<String> = None;
        loop {
            let ids = self
                .next_purge_ids(&resources, tenant_id, resource_type, batch.len())
                .await?;
            let Some(first) = ids.first() else {
                break;
            };
            if purge_all_is_stalled(stalled_on.as_deref(), first) {
                return Err(internal_error(format!(
                    "purge_all of {resource_type} made no progress: a batch starting at {first} \
                     committed and removed no resource, and the next read starts at it again"
                )));
            }
            let scope = PurgeScope::batch(tenant_id, resource_type, &ids);
            let (removed, in_transaction) = match self.purge_in_transaction(&scope).await? {
                PurgeAttempt::Committed { resources } => (resources, true),
                PurgeAttempt::NoTransactions => {
                    run.purged += self.purge_type_wide(db, tenant_id, resource_type).await?;
                    return Ok(());
                }
                PurgeAttempt::Refused(refusal) => {
                    let refused_by_the_cache =
                        !matches!(refusal, PurgeRefusal::TooManyVersions { .. });
                    match batch.refused(ids.len()) {
                        Some(smaller) => {
                            if refused_by_the_cache || !warned_versions {
                                warned_versions |= !refused_by_the_cache;
                                tracing::warn!(
                                    tenant = %tenant_id,
                                    resource_type,
                                    batch_ids = ids.len(),
                                    next_batch_ids = smaller,
                                    versions = refusal.versions(),
                                    "mongodb purge_all batch cannot run in a transaction \
                                     ({refusal}); halving it"
                                );
                            } else {
                                tracing::debug!(
                                    tenant = %tenant_id,
                                    resource_type,
                                    batch_ids = ids.len(),
                                    next_batch_ids = smaller,
                                    versions = refusal.versions(),
                                    "mongodb purge_all batch cannot run in a transaction \
                                     ({refusal}); halving it"
                                );
                            }
                            if refused_by_the_cache {
                                tokio::time::sleep(PURGE_CACHE_REFUSAL_PAUSE).await;
                            }
                            continue;
                        }
                        // A lone id: `purge_in_transaction` already gave a
                        // rollback under cache pressure its second try.
                        None => {
                            warn_purging_without_a_transaction(&scope, &refusal);
                            if refused_by_the_cache {
                                tokio::time::sleep(PURGE_CACHE_REFUSAL_PAUSE).await;
                            }
                            (
                                self.purge_without_transaction(&scope).await?.resources,
                                false,
                            )
                        }
                    }
                }
            };
            run.purged += removed;
            tracing::debug!(
                tenant = %tenant_id,
                resource_type,
                batch_ids = ids.len(),
                removed,
                in_transaction,
                "mongodb purge_all batch purged"
            );
            batch.purged();
            stalled_on = (removed == 0).then(|| first.clone());
        }
        // The sweep after the batches takes `resources` too: a resource created
        // after the last read above would otherwise lose its history, rows and
        // prior bodies and keep its `resources` document.
        run.purged += self.purge_type_wide(db, tenant_id, resource_type).await?;
        Ok(())
    }

    /// Runs the purge of `scope` in a transaction (#2146): once, or, for a lone
    /// scope whose transaction was rolled back under cache pressure, a second time
    /// after a pause.
    ///
    /// [`Self::run_purge_transaction`] is one run, with everything the next
    /// paragraphs describe. This adds the second try that only a lone scope has
    /// (a purge of one resource, or a `purge_all` batch of one id). A rollback
    /// under cache pressure (365, or a 112 that names the eviction) may have been
    /// the cache's load at that moment, which another writer's work changes, so a
    /// lone scope waits [`PURGE_CACHE_PRESSURE_RETRY_PAUSE`] (100 ms) and runs
    /// the transaction once more. Whatever that second run gives is the answer:
    /// committed, or refused again (cache pressure, a 388, the version limit),
    /// which the caller turns into a purge without a transaction. A batch of more
    /// than one id gets no second try, its caller halves it; a 388 and the
    /// version limit are refused at once, with no second try: the same writes meet
    /// the same cache, and the same history the same limit. So a purge never
    /// answers the "rolled back under cache pressure" `503`
    /// ([`eviction_unavailable`] stays for the other writes).
    async fn purge_in_transaction(&self, scope: &PurgeScope<'_>) -> StorageResult<PurgeAttempt> {
        let attempt = self.run_purge_transaction(scope).await?;
        let PurgeAttempt::Refused(PurgeRefusal::CachePressure(cause)) = &attempt else {
            return Ok(attempt);
        };
        if scope.is_batch_of_many() {
            return Ok(attempt);
        }
        tracing::info!(
            tenant = %scope.tenant_id,
            resource_type = %scope.resource_type,
            id = scope.lone_id(),
            pause_ms = PURGE_CACHE_PRESSURE_RETRY_PAUSE.as_millis() as u64,
            "mongodb purge transaction was rolled back under cache pressure; running it once \
             more: {cause}"
        );
        tokio::time::sleep(PURGE_CACHE_PRESSURE_RETRY_PAUSE).await;
        self.run_purge_transaction(scope).await
    }

    /// One run of the purge of `scope` in one transaction, with what every
    /// single-resource write has (#2146):
    ///
    /// - [`replay_aborted_writes`] runs it again, up to
    ///   [`WRITE_ABORT_RETRY`](super::retry::WRITE_ABORT_RETRY) attempts (four,
    ///   after 100, 200 and 400 ms), while the server aborts the transaction.
    ///   That includes a lost write conflict: every command of the purge is
    ///   marked [`ReplayedStep::Purge`], so a plain `WriteConflict` is replayed,
    ///   not read as a lost race, because a purge means the same after the other
    ///   writer commits and the rerun decides (`NotFound` when the other writer
    ///   already purged it). A purge that is aborted until the attempts are used
    ///   up answers [`BackendError::Unavailable`] (`503`, retryable).
    /// - A failed attempt's transaction is aborted before the next starts
    ///   ([`abort_failed_write`], #2307), except after a commit was sent.
    /// - A refused transaction and a missing server answer `Unavailable`
    ///   ([`Self::unavailable_write_error`]).
    ///
    /// Two failures are not left to the replay. They are recognised on the
    /// attempt's own error, after its transaction was aborted, and returned as
    /// [`PurgeAttempt::Refused`], so the caller can purge without a transaction or
    /// with a smaller one. A 388 ([`is_too_large_for_cache_failure`]) comes first,
    /// even when the server labelled it a transient abort: the same writes meet the
    /// same cache, as the Bundle path decides too. A rollback under cache pressure
    /// ([`rolled_back_for_eviction`]) is handed back for every scope, not only a
    /// batch of many: the replay would turn it into `503` without a second
    /// attempt, and this write's callers have something else to try (a smaller
    /// batch, a second run, a purge without a transaction). Such an error raised
    /// by the commit itself means the server has rolled the transaction back, so
    /// the session kept for the next attempt ([`RefusedCommitSession`]) is dropped
    /// with the write, without another abort.
    async fn run_purge_transaction(&self, scope: &PurgeScope<'_>) -> StorageResult<PurgeAttempt> {
        let refused_commit = RefusedCommitSession::default();
        let replayed = replay_aborted_writes("purge", || async {
            let mut session = refused_commit.take();
            let attempt = self.purge_attempt(scope, &mut session).await;
            let attempt = abort_failed_write(&mut session, attempt, aborts_failed_write).await;
            refused_commit.keep_after(&attempt, &mut session);
            match attempt {
                Err(cause) if is_too_large_for_cache_failure(&cause) => {
                    Ok(PurgeAttempt::Refused(PurgeRefusal::TooLargeForCache(cause)))
                }
                Err(cause) if rolled_back_for_eviction(&cause).is_some() => {
                    Ok(PurgeAttempt::Refused(PurgeRefusal::CachePressure(cause)))
                }
                attempt => attempt,
            }
        });
        commit_deadline::single_write_scope(self.config().single_write_deadline, replayed)
            .await
            .map_err(|err| self.unavailable_write_error("purge", err))
    }

    /// One attempt at [`Self::run_purge_transaction`]: the transaction, the count
    /// of the scope's versions, the six writes and the commit.
    ///
    /// The count is the transaction's first command. Over
    /// `purge_transaction_max_versions` the transaction is aborted here, before it
    /// writes anything, and the attempt answers [`PurgeRefusal::TooManyVersions`]:
    /// the REST layer drops a request after `HFS_REQUEST_TIMEOUT`, and dropping it
    /// aborts the transaction, so a purge that needs longer than that would be
    /// rolled back on every call. The count serves `idx_history_identity` and
    /// reads no documents. A purge of one resource whose six writes changed
    /// nothing answers `NotFound`, and its transaction is aborted like any failed
    /// attempt's.
    ///
    /// `session` receives the attempt's session, so its caller can abort a failed
    /// attempt's transaction before anything runs next ([`abort_failed_write`]).
    /// On a standalone server nothing runs and the answer is
    /// [`PurgeAttempt::NoTransactions`].
    async fn purge_attempt(
        &self,
        scope: &PurgeScope<'_>,
        session: &mut Option<ClientSession>,
    ) -> StorageResult<PurgeAttempt> {
        let db = self.get_database().await?;
        let (begun, transaction_active) = self
            .begin_single_write_session(&db, "purge", session.take())
            .await?;
        *session = begun;
        if !transaction_active {
            return Ok(PurgeAttempt::NoTransactions);
        }

        let history = db.collection::<Document>(MongoBackend::RESOURCE_HISTORY_COLLECTION);
        let versions = purge_count(&history, scope.resources_filter(), session)
            .await
            .map_err(|e| purge_error(true, "Failed to count resource history", e))?;
        let limit = self.config().purge_transaction_max_versions;
        if versions > limit {
            abort_attempt_transaction(session).await;
            return Ok(PurgeAttempt::Refused(PurgeRefusal::TooManyVersions {
                versions,
                limit,
            }));
        }

        let changes = self.purge_writes(&db, scope, session).await?;
        if let Some(id) = scope.single_id()
            && changes.is_empty()
        {
            return Err(StorageError::Resource(ResourceError::NotFound {
                resource_type: scope.resource_type.to_string(),
                id: id.to_string(),
            }));
        }
        self.commit_purge(&db, scope, session).await?;
        Ok(PurgeAttempt::Committed {
            resources: changes.resources,
        })
    }

    /// Commits a purge, and settles a commit whose outcome stayed unknown with
    /// reads of what the purge removed (#2146).
    ///
    /// The commit is the helper every single-resource write uses
    /// ([`try_commit_best_effort_multi_write_session`], with its re-sends of an
    /// unknown commit and its deadline window), and a commit that applied
    /// nothing is mapped like theirs ([`replayed_commit_error`]). What differs is
    /// the settling read: [`Self::commit_single_write`] looks for the history row a
    /// write stamped, and a purge writes none, so [`Self::purge_is_settled`]
    /// looks for the documents it removed. If none is left the purge committed
    /// (`Ok`); otherwise the answer is the same
    /// [`TransactionError::CommitOutcomeUnknown`] the other writes return.
    async fn commit_purge(
        &self,
        db: &mongodb::Database,
        scope: &PurgeScope<'_>,
        session: &mut Option<ClientSession>,
    ) -> StorageResult<()> {
        let window = ResendWindow::until(
            commit_deadline::single_write_deadline_at(),
            settle_read_max_time(self.config().settle_read_max_time_ms),
        );
        let committed =
            try_commit_best_effort_multi_write_session(session, true, "purge", window).await;
        if let Err(SingleWriteCommitError::OutcomeUnknown(_)) = &committed
            && self.purge_is_settled(db, scope, session.as_ref()).await
        {
            return Ok(());
        }
        committed.map_err(|err| replayed_commit_error("purge", err))
    }

    /// Whether nothing of `scope` is left to remove, read with
    /// `readConcern: majority` that waits for the majority to reach the failed
    /// commit, as [`Self::written_version_is_stored`] does for a version (#2146).
    /// That is the proof a purge committed: before it the documents were there, and
    /// a read that is causally after the commit finds them again only if the commit
    /// applied nothing. It looks at the four collections the purge deletes from and
    /// at the change rows that still hold a prior body
    /// ([`PurgeScope::settled_documents`], each served by an index).
    ///
    /// It does not look at the sync-failure ledger: no index serves a probe of it,
    /// so that would be a scan of the whole ledger. A purge that had only a sync
    /// failure to remove therefore settles as committed even if its commit never
    /// applied; a repeated purge removes it.
    ///
    /// `false` means unknown, not "not committed": a read that finds a document,
    /// one that waited out its bound (code 50) and one that failed prove nothing
    /// about the commit. A purge whose commit applied while an `$reindex` page
    /// wrote rows for it after the transaction's snapshot also reads `false`, which
    /// only costs a retryable answer: a repeated purge removes them.
    async fn purge_is_settled(
        &self,
        db: &mongodb::Database,
        scope: &PurgeScope<'_>,
        failed: Option<&ClientSession>,
    ) -> bool {
        let max_time = settle_read_max_time(self.config().settle_read_max_time_ms);
        let left = async {
            let mut settling = settling_session(db.client(), failed).await?;
            for (collection, filter) in scope.settled_documents() {
                let found = db
                    .collection::<Document>(collection)
                    .find_one(filter)
                    .projection(doc! { "_id": 1_i32 })
                    .read_concern(mongodb::options::ReadConcern::majority())
                    .selection_criteria(mongodb::options::SelectionCriteria::ReadPreference(
                        mongodb::options::ReadPreference::PrimaryPreferred { options: None },
                    ))
                    .max_time(max_time)
                    .session(&mut settling)
                    .await?;
                if found.is_some() {
                    return Ok::<_, MongoError>(Some(collection));
                }
            }
            Ok(None)
        }
        .await;
        match left {
            Ok(None) => {
                tracing::info!(
                    tenant = %scope.tenant_id,
                    resource_type = %scope.resource_type,
                    id = scope.lone_id(),
                    "mongodb purge commit outcome resolved by a read: nothing is left; \
                     answering as committed"
                );
                true
            }
            Ok(Some(collection)) => {
                tracing::warn!(
                    tenant = %scope.tenant_id,
                    resource_type = %scope.resource_type,
                    id = scope.lone_id(),
                    collection,
                    "mongodb purge commit outcome still unknown: the collection still holds a \
                     document of the purge"
                );
                false
            }
            Err(e) if driver_error_code(&e) == Some(MAX_TIME_MS_EXPIRED_CODE) => {
                tracing::warn!(
                    tenant = %scope.tenant_id,
                    resource_type = %scope.resource_type,
                    id = scope.lone_id(),
                    "mongodb purge commit outcome still unknown: the majority did not reach the \
                     commit within {max_time:?}"
                );
                false
            }
            Err(e) => {
                tracing::warn!(
                    tenant = %scope.tenant_id,
                    resource_type = %scope.resource_type,
                    id = scope.lone_id(),
                    error = %e,
                    "mongodb purge commit outcome still unknown: the settling read failed"
                );
                false
            }
        }
    }

    /// The six writes of a purge, in this order, through `session` when there is
    /// one; returns what they changed ([`PurgeChanges`]).
    ///
    /// `resources` goes first, in a transaction and in a sessionless run alike, for
    /// the `$reindex` page's protocol described above `impl PurgableStorage`. Then
    /// the history, the rows of both row collections, the prior bodies of the
    /// bulk-submit change log (blanked, so no content survives the purge, #2279;
    /// the change row stays so submission counters remain coherent), and, for a
    /// purge of one resource, the sync failures ([`PurgeScope::removes_sync_failures`]).
    ///
    /// The protocol does not cover a bulk-submit batch. It checks its manifest, not
    /// the resources it wrote, so a batch that writes the same id while it is
    /// purged can leave rows behind a purge that answered `Ok`.
    async fn purge_writes(
        &self,
        db: &mongodb::Database,
        scope: &PurgeScope<'_>,
        session: &mut Option<ClientSession>,
    ) -> StorageResult<PurgeChanges> {
        let in_session = session.is_some();
        let mut changes = PurgeChanges::default();

        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        changes.resources = purge_delete_many(&resources, scope.resources_filter(), session)
            .await
            .map_err(|e| purge_error(in_session, "Failed to purge resource", e))?;
        changes.add(changes.resources);

        let history = db.collection::<Document>(MongoBackend::RESOURCE_HISTORY_COLLECTION);
        changes.add(
            purge_delete_many(&history, scope.resources_filter(), session)
                .await
                .map_err(|e| purge_error(in_session, "Failed to purge resource history", e))?,
        );

        // The search_index collection keys the resource as `resource_id`.
        let search_index = db.collection::<Document>(MongoBackend::SEARCH_INDEX_COLLECTION);
        changes.add(
            purge_delete_many(&search_index, scope.rows_filter(), session)
                .await
                .map_err(|e| purge_error(in_session, "Failed to purge search index", e))?,
        );

        // Contained rows share the container's (tenant_id, resource_type,
        // resource_id), so they key the same way.
        let contained = db.collection::<Document>(MongoBackend::SEARCH_INDEX_CONTAINED_COLLECTION);
        changes.add(
            purge_delete_many(&contained, scope.rows_filter(), session)
                .await
                .map_err(|e| {
                    purge_error(in_session, "Failed to purge contained search index", e)
                })?,
        );

        let change_log = db.collection::<Document>(super::bulk_submit::CHANGES_COLLECTION);
        let blank = doc! { "$set": { "previous_content": Bson::Null } };
        let blanked = match session.as_mut() {
            Some(session) => {
                change_log
                    .update_many(scope.rows_filter(), blank)
                    .session(session)
                    .await
            }
            None => change_log.update_many(scope.rows_filter(), blank).await,
        }
        .map_err(|e| {
            purge_error(
                in_session,
                "Failed to clear bulk submission previous content",
                e,
            )
        })?;
        changes.add(blanked.modified_count);

        if scope.removes_sync_failures() {
            let failures =
                db.collection::<Document>(super::sync_failures::SYNC_FAILURES_COLLECTION);
            changes.add(
                purge_delete_many(&failures, scope.sync_failures_filter(), session)
                    .await
                    .map_err(|e| purge_error(in_session, "Failed to purge sync failures", e))?,
            );
        }

        Ok(changes)
    }

    /// A purge of `scope` without a transaction: the six writes, one command at a
    /// time, in the order of [`Self::purge_writes`], and for a purge of one
    /// resource `NotFound` when they changed nothing. It is not atomic: a crash or a
    /// failed command between two of them leaves what the later ones would have
    /// removed, and a repeated purge finishes it, because it is only `NotFound` when
    /// nothing at all was left. It is the whole of a purge on a standalone server,
    /// and the fallback of one whose transaction is too large (388), was rolled
    /// back under cache pressure twice, or whose resource has too many versions.
    /// Nothing is counted first: it needs no guard, since a command that outlives
    /// the request timeout still made progress.
    async fn purge_without_transaction(
        &self,
        scope: &PurgeScope<'_>,
    ) -> StorageResult<PurgeChanges> {
        let db = self.get_database().await?;
        let mut no_session = None;
        let changes = self.purge_writes(&db, scope, &mut no_session).await?;
        if let Some(id) = scope.single_id()
            && changes.is_empty()
        {
            return Err(StorageError::Resource(ResourceError::NotFound {
                resource_type: scope.resource_type.to_string(),
                id: id.to_string(),
            }));
        }
        Ok(changes)
    }

    /// Removes the rows of a purged resource once more, sessionless, after the
    /// purge committed (#2146).
    ///
    /// The transaction read one snapshot, so its deletes of the rows did not see
    /// a row a `$reindex` page inserted after that snapshot. Such a page ends
    /// with a read of `resources` (`resource_states`, `reindex_pipeline.rs`); if
    /// that read ran before the commit it found the resource and kept its rows,
    /// and the rows were inserted before the read, so they are there when this
    /// runs after the commit. A page whose read ran after the commit finds the
    /// resource gone and removes its own rows. The sessionless purge got the same
    /// result from its order: its row deletes ran after its `resources` delete.
    /// This does not cover a bulk-submit batch, which does not read the resource.
    ///
    /// Between the commit and this, a client can create the same id again, and the
    /// delete would take the new resource's rows. So the primary is asked first
    /// (`primary_selection`, read concern `local`, as the other "is it gone" reads
    /// are), and the sweep is skipped when the resource exists. That narrows the
    /// window to the time between that read and the delete; it does not close it.
    ///
    /// The purge has committed, so a failure here is not the purge's: it logs one
    /// WARN naming the tenant, the type and the id, and the purge answers `Ok`. That
    /// includes a failed read, which skips the sweep. A repeated purge finds any row
    /// left and removes it.
    async fn sweep_purged_rows(&self, scope: &PurgeScope<'_>) {
        let swept = async {
            let db = self.get_database().await?;
            let exists_again = db
                .collection::<Document>(MongoBackend::RESOURCES_COLLECTION)
                .find_one(scope.resources_filter())
                .projection(doc! { "_id": 1_i32 })
                .selection_criteria(super::bulk_submit::primary_selection())
                .read_concern(mongodb::options::ReadConcern::local())
                .await
                .map_err(|e| {
                    purge_error(false, "Failed to check that the purged resource is gone", e)
                })?;
            if exists_again.is_some() {
                tracing::debug!(
                    tenant = %scope.tenant_id,
                    resource_type = %scope.resource_type,
                    id = scope.lone_id(),
                    "mongodb purge: the resource exists again; not removing its rows"
                );
                return Ok(());
            }
            for collection in [
                MongoBackend::SEARCH_INDEX_COLLECTION,
                MongoBackend::SEARCH_INDEX_CONTAINED_COLLECTION,
            ] {
                purge_delete_many(
                    &db.collection::<Document>(collection),
                    scope.rows_filter(),
                    &mut None,
                )
                .await
                .map_err(|e| purge_error(false, "Failed to sweep the purged search rows", e))?;
            }
            Ok::<(), StorageError>(())
        }
        .await;
        if let Err(err) = swept {
            tracing::warn!(
                tenant = %scope.tenant_id,
                resource_type = %scope.resource_type,
                id = scope.lone_id(),
                "mongodb purge committed, but removing its search rows once more failed; a \
                 repeated purge removes any row left: {err}"
            );
        }
    }

    /// Reads up to `limit` ids of the resources of `resource_type` in `tenant_id`
    /// from `resources`, in `id` order, for a `purge_all` batch (#2146). The read
    /// is hinted to the identity index, which serves the filter and the order with
    /// no sort, as `purge_tenant_data`'s delete is. It reads the primary with read
    /// concern `local`: with a URI-level `readConcernLevel=majority` it could
    /// otherwise return the ids of the batch that just committed, and trip the
    /// no-progress guard. Sessionless: the batch's transaction takes its own
    /// snapshot, and an id removed in between is simply not removed again.
    async fn next_purge_ids(
        &self,
        resources: &Collection<Document>,
        tenant_id: &str,
        resource_type: &str,
        limit: usize,
    ) -> StorageResult<Vec<String>> {
        let cursor = resources
            .find(doc! { "tenant_id": tenant_id, "resource_type": resource_type })
            .projection(doc! { "_id": 0_i32, "id": 1_i32 })
            .sort(doc! { "id": 1_i32 })
            .limit(i64::try_from(limit).unwrap_or(i64::MAX))
            .hint(Hint::Name(RESOURCES_IDENTITY_INDEX.to_string()))
            .selection_criteria(super::bulk_submit::primary_selection())
            .read_concern(mongodb::options::ReadConcern::local())
            .await
            .map_err(|e| read_driver_error("Failed to read the resources to purge", e))?;
        collect_documents(cursor)
            .await?
            .iter()
            .map(|document| {
                document
                    .get_str("id")
                    .map(str::to_string)
                    .map_err(|e| internal_error(format!("A resource to purge has no id: {e}")))
            })
            .collect()
    }

    /// The type-wide deletes of `purge_all`, sessionless, in the order of
    /// [`Self::purge_writes`] (#2146): `resources` first, then `resource_history`,
    /// `search_index`, `search_index_contained`, the bulk-submit prior bodies and
    /// the sync failures. They are the whole of a `purge_all` on a standalone
    /// server, and the sweep after the batches otherwise. The sweep removes what no
    /// batch named: a `resources` document of an id the batches did not read (one
    /// created after the last read, which is then purged whole), the history, the
    /// rows and the prior bodies of an id that is no longer in `resources`, and the
    /// sync failures of the whole type, which no batch deletes. Returns how many
    /// `resources` documents it counted before removing them: the figure is
    /// "resources purged", not "versions purged".
    async fn purge_type_wide(
        &self,
        db: &mongodb::Database,
        tenant_id: &str,
        resource_type: &str,
    ) -> StorageResult<u64> {
        let key = doc! { "tenant_id": tenant_id, "resource_type": resource_type };
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        let count = resources
            .count_documents(key.clone())
            .await
            .or_query_error("Failed to count resources")?;
        resources
            .delete_many(key.clone())
            .await
            .or_query_error("Failed to purge resources")?;
        db.collection::<Document>(MongoBackend::RESOURCE_HISTORY_COLLECTION)
            .delete_many(key.clone())
            .await
            .or_query_error("Failed to purge resource history")?;
        db.collection::<Document>(MongoBackend::SEARCH_INDEX_COLLECTION)
            .delete_many(key.clone())
            .await
            .or_query_error("Failed to purge search index")?;
        // Contained rows share the container's (tenant_id, resource_type),
        // so a type-level purge keys the same way (#1160 Task 4).
        db.collection::<Document>(MongoBackend::SEARCH_INDEX_CONTAINED_COLLECTION)
            .delete_many(key.clone())
            .await
            .or_query_error("Failed to purge contained search index")?;
        db.collection::<Document>(super::bulk_submit::CHANGES_COLLECTION)
            .update_many(key, doc! { "$set": { "previous_content": Bson::Null } })
            .await
            .or_query_error("Failed to clear bulk submission previous content")?;
        db.collection::<Document>(super::sync_failures::SYNC_FAILURES_COLLECTION)
            .delete_many(doc! { "_id.tenant_id": tenant_id, "_id.resource_type": resource_type })
            .await
            .or_query_error("Failed to purge sync failures")?;
        Ok(count)
    }
}

// ============================================================================
// ReindexSource / ReindexTarget
//
// MongoDB is a full primary with its own `search_index` collection, so it is
// both — it can reindex itself standalone.
// ============================================================================

/// Whether a reindex page that already holds `taken` rows totalling `bytes_taken`
/// admits a next row of `row_bytes` under `max_bytes` (`0` = no cap, #1499). The
/// first row is always admitted, so a page always advances; after it the page
/// never grows past the cap (PostgreSQL's rule, `PostgresBackend::fetch_resources_page_capped`).
fn reindex_page_admits(taken: usize, bytes_taken: u64, row_bytes: u64, max_bytes: u64) -> bool {
    max_bytes == 0 || taken == 0 || bytes_taken.saturating_add(row_bytes) <= max_bytes
}

/// What [`MongoBackend::reindex_find_page`] read (#1499): the rows it took, in scan
/// order, their raw BSON bytes, and whether the byte cap stopped it before `limit`.
struct ReindexFoundPage {
    docs: Vec<Document>,
    bytes: u64,
    capped: bool,
}

/// Logs a byte-capped reindex page read (#1499), in [`MongoBackend::fetch_reindex_page`]'s
/// id-phase and catch-up-round arms alike, so the two call sites share one log
/// line, one target and one field order instead of pasting the block twice.
fn log_capped_page_read(tenant_id: &str, resource_type: &str, found: &ReindexFoundPage) {
    tracing::debug!(
        tenant = %tenant_id,
        resource_type = %resource_type,
        rows = found.docs.len(),
        bytes = found.bytes,
        capped = found.capped,
        "mongodb reindex capped page read"
    );
}

impl MongoBackend {
    /// The newest-live probe (#1403): a covered reverse scan of
    /// `idx_resources_type_scan` for the `last_updated` of the newest live
    /// resource of `resource_type`, or `None` if it has no live resource.
    async fn reindex_newest_live_last_updated(
        &self,
        resources: &Collection<Document>,
        tenant_id: &str,
        resource_type: &str,
    ) -> StorageResult<Option<DateTime<Utc>>> {
        let found = resources
            .find_one(doc! {
                "tenant_id": tenant_id,
                "resource_type": resource_type,
                "is_deleted": false,
            })
            .sort(doc! { "last_updated": -1, "id": -1 })
            .projection(doc! { "_id": 0, "last_updated": 1 })
            .hint(Hint::Name(RESOURCES_TYPE_SCAN_INDEX.to_string()))
            .await
            .map_err(|e| reindex_read_error("Failed to probe newest resource", e))?;
        match found {
            Some(doc) => {
                let ts = doc
                    .get_datetime("last_updated")
                    .map_err(|e| internal_error(format!("Missing last_updated: {e}")))?;
                Ok(Some(bson_to_chrono(ts)))
            }
            None => Ok(None),
        }
    }

    /// The oldest-live probe (#945): the forward mirror of
    /// [`Self::reindex_newest_live_last_updated`], a covered scan of
    /// `idx_resources_type_scan` for the `last_updated` of the oldest live
    /// resource of `resource_type`, or `None` if it has no live resource.
    async fn reindex_oldest_live_last_updated(
        &self,
        resources: &Collection<Document>,
        tenant_id: &str,
        resource_type: &str,
    ) -> StorageResult<Option<DateTime<Utc>>> {
        let found = resources
            .find_one(doc! {
                "tenant_id": tenant_id,
                "resource_type": resource_type,
                "is_deleted": false,
            })
            .sort(doc! { "last_updated": 1, "id": 1 })
            .projection(doc! { "_id": 0, "last_updated": 1 })
            .hint(Hint::Name(RESOURCES_TYPE_SCAN_INDEX.to_string()))
            .await
            .map_err(|e| reindex_read_error("Failed to probe oldest resource", e))?;
        match found {
            Some(doc) => {
                let ts = doc
                    .get_datetime("last_updated")
                    .map_err(|e| internal_error(format!("Missing last_updated: {e}")))?;
                Ok(Some(bson_to_chrono(ts)))
            }
            None => Ok(None),
        }
    }

    /// One hinted, sorted, limited find (#1403). The page is drained up to
    /// `limit` rows, or until `max_bytes` (`0` = no cap, #1499) rejects the
    /// next row — the first row is always admitted.
    async fn reindex_find_page(
        &self,
        resources: &Collection<Document>,
        filter: Document,
        sort: Document,
        hint: &str,
        limit: u32,
        max_bytes: u64,
    ) -> StorageResult<ReindexFoundPage> {
        let mut stream = resources
            .find(filter)
            .sort(sort)
            .limit(limit as i64)
            .hint(Hint::Name(hint.to_string()))
            .await
            .map_err(|e| reindex_read_error("Failed to fetch resources", e))?;
        let mut docs: Vec<Document> = Vec::new();
        let mut bytes: u64 = 0;
        let mut capped = false;
        while stream
            .advance()
            .await
            .map_err(|e| reindex_read_error("Failed to advance cursor", e))?
        {
            let row_bytes = stream.current().as_bytes().len() as u64;
            if !reindex_page_admits(docs.len(), bytes, row_bytes, max_bytes) {
                capped = true;
                break;
            }
            bytes = bytes.saturating_add(row_bytes);
            docs.push(
                stream
                    .deserialize_current()
                    .map_err(|e| internal_error(format!("Failed to read resource: {e}")))?,
            );
        }
        drop(stream); // a capped read leaves server-side results; dropping kills the cursor
        Ok(ReindexFoundPage {
            docs,
            bytes,
            capped,
        })
    }

    /// Runs only the id-phase continuation query, for both the serial walk
    /// and the driver's ahead-of-time prefetch — so both paths build the same
    /// page from the same query (#1403). `Ok(None)` means the id phase is
    /// over; it logs nothing at all in that case (the empty check runs
    /// before the capped-page debug line, so that line is never emitted for
    /// an empty read, by either caller), per
    /// [`ReindexSource::fetch_resources_page_ahead`]'s doc contract that a
    /// source must not log or change state when it returns `Ok(None)`. The
    /// phase transition itself is left to whichever caller runs the query
    /// when it is *not* prefetched.
    #[allow(clippy::too_many_arguments)]
    async fn reindex_id_page(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        floor: DateTime<Utc>,
        after_id: Option<&str>,
        limit: u32,
        max_bytes: u64,
        range: Option<&ReindexIdRange>,
    ) -> StorageResult<Option<ResourcePage>> {
        let db = self.get_database().await?;
        let resources = db.collection::<Document>(Self::RESOURCES_COLLECTION);
        let tenant_id = tenant.tenant_id().as_str();
        let found = self
            .reindex_find_page(
                &resources,
                reindex_id_page_filter(tenant_id, resource_type, floor, after_id, range),
                doc! { "id": 1 },
                RESOURCES_IDENTITY_INDEX,
                limit,
                max_bytes,
            )
            .await?;
        if found.docs.is_empty() {
            return Ok(None);
        }
        if max_bytes > 0 {
            log_capped_page_read(tenant_id, resource_type, &found);
        }
        let last_id = found
            .docs
            .last()
            .and_then(|d| d.get_str("id").ok())
            .map(str::to_string)
            .ok_or_else(|| {
                internal_error("Missing id on the last row of an id-phase page".to_string())
            })?;
        reindex_page_from_docs(
            &found.docs,
            resource_type,
            tenant,
            ReindexWalkCursor::Id {
                floor,
                after_id: last_id,
            },
        )
        .map(Some)
    }

    /// Pages `resource_type` in id order with catch-up rounds (#1403), bounded
    /// by `max_bytes` as well as by `limit` (`max_bytes == 0` is the id-order
    /// walk's uncapped page, #1499). A page the byte cap stops before `limit` is still non-empty
    /// (the first row is always admitted), so it continues its current walk phase
    /// exactly as a full page would — it never ends a phase and never returns
    /// `None` on its own account. `fetch_resources_page` and
    /// `fetch_resources_page_capped` are both thin calls to this method.
    /// `range` bounds the ids of every id-phase page and catch-up round
    /// (#1739). `since` (#945 L3) skips the id phase: the walk
    /// starts at the first catch-up round with `since` as its floor, so it
    /// reads `[since, ceiling)` in `(last_updated, id)` order on
    /// `idx_resources_type_scan` — exactly the round a whole-type walk runs
    /// for what was written during it, now over the manifest's window — and
    /// the usual rounds then catch what lands while it runs. When no live
    /// row of the type is older than `since` (a fresh load), the window is
    /// the whole type, so the walk is the unscoped one instead (id phase,
    /// prefetch, then the same catch-up rounds): it reads the same rows,
    /// but in id order, which keeps the `search_index` inserts sequential.
    #[allow(clippy::too_many_arguments)]
    async fn fetch_reindex_page(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        cursor: Option<&str>,
        limit: u32,
        max_bytes: u64,
        range: Option<&ReindexIdRange>,
        since: Option<DateTime<Utc>>,
    ) -> StorageResult<ResourcePage> {
        let db = self.get_database().await?;
        let resources: Collection<Document> = db.collection(MongoBackend::RESOURCES_COLLECTION);
        let tenant_id = tenant.tenant_id().as_str();
        let limit = limit.max(1); // MongoDB treats limit(0) as "no limit"
        let margin = reindex_catch_up_margin(self.config().reindex_catch_up_margin_ms);

        let mut step = match (cursor, since) {
            (None, Some(since)) => {
                let floor = truncate_to_millis(since);
                let oldest_live = self
                    .reindex_oldest_live_last_updated(&resources, tenant_id, resource_type)
                    .await?;
                // Every live row is inside the window, so the window is the
                // whole type: walk it in id order (sequential `search_index`
                // inserts, prefetch) exactly as an unscoped walk does, instead
                // of in `(last_updated, id)` order, which visits ids at
                // random. The id phase only reads rows older than the
                // catch-up margin, so a type written within that margin would
                // leave its id phase empty and fall back to the slow walk:
                // wait out the rest of the margin when the writes have
                // stopped, and keep the time walk while they are still landing.
                let settle = if reindex_time_floor_covers_whole_type(oldest_live, floor) {
                    let newest_live = self
                        .reindex_newest_live_last_updated(&resources, tenant_id, resource_type)
                        .await?;
                    reindex_settle_wait(newest_live, Utc::now(), margin)
                } else {
                    SettleWait::Active
                };
                if !matches!(settle, SettleWait::Active) {
                    if let SettleWait::Wait(wait) = settle {
                        tracing::info!(
                            tenant = %tenant_id,
                            resource_type = %resource_type,
                            wait_ms = wait.as_millis() as u64,
                            "mongodb reindex waiting for the newest write to leave the catch-up margin"
                        );
                        tokio::time::sleep(wait).await;
                    }
                    tracing::info!(
                        tenant = %tenant_id,
                        resource_type = %resource_type,
                        floor = %format_walk_instant(floor),
                        oldest_live = %oldest_live.map(format_walk_instant).unwrap_or_else(|| "none".to_string()),
                        "mongodb reindex time floor covers the whole type; walking by id"
                    );
                    WalkStep::Start
                } else {
                    tracing::info!(
                        tenant = %tenant_id,
                        resource_type = %resource_type,
                        floor = %format_walk_instant(floor),
                        oldest_live = %oldest_live.map(format_walk_instant).unwrap_or_else(|| "none".to_string()),
                        "mongodb reindex walk started at a time floor"
                    );
                    WalkStep::RoundStart { round: 1, floor }
                }
            }
            (None, None) => WalkStep::Start,
            (Some(c), _) => WalkStep::from(ReindexWalkCursor::parse(c)?),
        };

        loop {
            step = match step {
                WalkStep::Start => {
                    let t0 = Utc::now();
                    let newest_live = self
                        .reindex_newest_live_last_updated(&resources, tenant_id, resource_type)
                        .await?;
                    let floor = reindex_catch_up_floor(t0, newest_live, margin);
                    tracing::info!(
                        tenant = %tenant_id,
                        resource_type = %resource_type,
                        t0 = %format_walk_instant(t0),
                        newest_live = %newest_live.map(format_walk_instant).unwrap_or_else(|| "none".to_string()),
                        floor = %format_walk_instant(floor),
                        "mongodb reindex walk started"
                    );
                    WalkStep::IdPhase {
                        floor,
                        after_id: None,
                    }
                }
                WalkStep::IdPhase { floor, after_id } => {
                    if let Some(page) = self
                        .reindex_id_page(
                            tenant,
                            resource_type,
                            floor,
                            after_id.as_deref(),
                            limit,
                            max_bytes,
                            range,
                        )
                        .await?
                    {
                        return Ok(page);
                    }
                    tracing::info!(
                        tenant = %tenant_id,
                        resource_type = %resource_type,
                        floor = %format_walk_instant(floor),
                        "mongodb reindex id phase finished"
                    );
                    WalkStep::RoundStart { round: 1, floor }
                }
                WalkStep::RoundStart { round, floor } => {
                    let now = Utc::now();
                    match reindex_round_start_decision(round, floor, now, margin) {
                        RoundStartDecision::Complete => {
                            tracing::debug!(
                                tenant = %tenant_id,
                                resource_type = %resource_type,
                                rounds = round - 1,
                                "mongodb reindex catch-up complete"
                            );
                            return Ok(ResourcePage {
                                resources: Vec::new(),
                                next_cursor: None,
                                skipped: Vec::new(),
                            });
                        }
                        RoundStartDecision::CapReached => {
                            tracing::warn!(
                                tenant = %tenant_id,
                                resource_type = %resource_type,
                                rounds = round - 1,
                                last_ceiling = %format_walk_instant(floor),
                                "mongodb reindex catch-up stopped at its round limit"
                            );
                            return Ok(ResourcePage {
                                resources: Vec::new(),
                                next_cursor: None,
                                skipped: Vec::new(),
                            });
                        }
                        RoundStartDecision::Run => {
                            let newest_live = self
                                .reindex_newest_live_last_updated(
                                    &resources,
                                    tenant_id,
                                    resource_type,
                                )
                                .await?;
                            let ceiling = reindex_catch_up_ceiling(now, newest_live, margin);
                            if let Some(newest_live) = newest_live {
                                let by_margin_only = truncate_to_millis(now + margin);
                                if ceiling > by_margin_only {
                                    tracing::warn!(
                                        tenant = %tenant_id,
                                        resource_type = %resource_type,
                                        round,
                                        newest_live = %format_walk_instant(newest_live),
                                        ceiling = %format_walk_instant(ceiling),
                                        "mongodb reindex found live resources stamped in the future"
                                    );
                                }
                            }
                            tracing::info!(
                                tenant = %tenant_id,
                                resource_type = %resource_type,
                                round,
                                floor = %format_walk_instant(floor),
                                ceiling = %format_walk_instant(ceiling),
                                "mongodb reindex catch-up round started"
                            );
                            WalkStep::Round {
                                round,
                                floor,
                                ceiling,
                                walked: 0,
                                after: None,
                            }
                        }
                    }
                }
                WalkStep::Round {
                    round,
                    floor,
                    ceiling,
                    walked,
                    after,
                } => {
                    let filter = reindex_catch_up_page_filter(
                        tenant_id,
                        resource_type,
                        floor,
                        ceiling,
                        after.as_ref().map(|(lu, id)| (*lu, id.as_str())),
                        range,
                    );
                    let found = self
                        .reindex_find_page(
                            &resources,
                            filter,
                            doc! { "last_updated": 1, "id": 1 },
                            RESOURCES_TYPE_SCAN_INDEX,
                            limit,
                            max_bytes,
                        )
                        .await?;
                    if max_bytes > 0 {
                        log_capped_page_read(tenant_id, resource_type, &found);
                    }
                    let scanned = found.docs;
                    if scanned.is_empty() {
                        tracing::info!(
                            tenant = %tenant_id,
                            resource_type = %resource_type,
                            round,
                            floor = %format_walk_instant(floor),
                            ceiling = %format_walk_instant(ceiling),
                            walked,
                            "mongodb reindex catch-up round finished"
                        );
                        WalkStep::RoundStart {
                            round: round + 1,
                            floor: ceiling,
                        }
                    } else {
                        let last = scanned.last().expect("non-empty");
                        let scanned_lu = last
                            .get_datetime("last_updated")
                            .map_err(|e| internal_error(format!("Missing last_updated: {e}")))?;
                        let scanned_id = last
                            .get_str("id")
                            .map_err(|e| internal_error(format!("Missing id: {e}")))?
                            .to_string();
                        let scanned_last_updated = bson_to_chrono(scanned_lu);
                        let docs = dedupe_reindex_page_keep_last(scanned);
                        let walked = walked + docs.len() as u64;
                        return reindex_page_from_docs(
                            &docs,
                            resource_type,
                            tenant,
                            ReindexWalkCursor::Round {
                                round,
                                floor,
                                ceiling,
                                walked,
                                after_last_updated: scanned_last_updated,
                                after_id: scanned_id,
                            },
                        );
                    }
                }
            };
        }
    }

    /// [`ReindexSource::fetch_resources_page_ahead`] for both the whole type
    /// and an id-range view of it (#1739). Only an id continuation runs
    /// ahead. Everything else, including the end of the id phase, is fetched
    /// serially after the page in flight is written.
    async fn fetch_reindex_page_ahead(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        cursor: &str,
        limit: u32,
        max_bytes: u64,
        range: Option<&ReindexIdRange>,
    ) -> StorageResult<Option<ResourcePage>> {
        let Ok(ReindexWalkCursor::Id { floor, after_id }) = ReindexWalkCursor::parse(cursor) else {
            return Ok(None);
        };
        self.reindex_id_page(
            tenant,
            resource_type,
            floor,
            Some(&after_id),
            limit.max(1),
            max_bytes,
            range,
        )
        .await
    }

    /// Live resources of `resource_type` with an id in `range` (#1739).
    async fn count_reindex_range(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        range: &ReindexIdRange,
    ) -> StorageResult<u64> {
        let db = self.get_database().await?;
        let mut filter = doc! {
            "tenant_id": tenant.tenant_id().as_str(),
            "resource_type": resource_type,
            "is_deleted": false,
        };
        if let Some(bounds) = reindex_id_bounds(None, Some(range)) {
            filter.insert("id", bounds);
        }
        db.collection::<Document>(Self::RESOURCES_COLLECTION)
            .count_documents(filter)
            .await
            .map_err(|e| reindex_read_error("Failed to count resources", e))
    }

    /// Live resources of `resource_type` stored at or after `since`
    /// (#945 L3): a range of `idx_resources_type_scan`, whose keys are
    /// `(tenant_id, resource_type, is_deleted, last_updated, id)`.
    async fn count_reindex_since(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        since: DateTime<Utc>,
    ) -> StorageResult<u64> {
        let db = self.get_database().await?;
        let filter = doc! {
            "tenant_id": tenant.tenant_id().as_str(),
            "resource_type": resource_type,
            "is_deleted": false,
            "last_updated": { "$gte": chrono_to_bson(truncate_to_millis(since)) },
        };
        db.collection::<Document>(Self::RESOURCES_COLLECTION)
            .count_documents(filter)
            .hint(Hint::Name(RESOURCES_TYPE_SCAN_INDEX.to_string()))
            .await
            .map_err(|e| reindex_read_error("Failed to count resources", e))
    }
}

/// A time-scoped view of a [`MongoBackend`] (#945 L3): its count and pages
/// read only resources whose `last_updated` is at or after `since`. The walk
/// is the backend's own catch-up walk from that floor, with the backend's
/// own cursors — or, when no live row of the type predates the floor, the
/// backend's whole-type id walk, which reads the same rows.
struct SinceMongoReindexSource {
    backend: std::sync::Arc<MongoBackend>,
    since: DateTime<Utc>,
}

#[async_trait]
impl ReindexSource for SinceMongoReindexSource {
    async fn list_resource_types(&self, tenant: &TenantContext) -> StorageResult<Vec<String>> {
        self.backend.list_resource_types(tenant).await
    }

    async fn count_resources(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
    ) -> StorageResult<u64> {
        self.backend
            .count_reindex_since(tenant, resource_type, self.since)
            .await
    }

    async fn fetch_resources_page(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        cursor: Option<&str>,
        limit: u32,
    ) -> StorageResult<ResourcePage> {
        self.fetch_resources_page_capped(tenant, resource_type, cursor, limit, 0)
            .await
    }

    async fn fetch_resources_page_capped(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        cursor: Option<&str>,
        limit: u32,
        max_bytes: u64,
    ) -> StorageResult<ResourcePage> {
        self.backend
            .fetch_reindex_page(
                tenant,
                resource_type,
                cursor,
                limit,
                max_bytes,
                None,
                Some(self.since),
            )
            .await
    }

    /// A time-scoped walk holds catch-up round cursors, which the backend
    /// never runs ahead of the write in flight — unless its window covers
    /// the whole type, where it runs the unscoped walk and its id-phase
    /// cursors prefetch exactly as they do there.
    fn may_prefetch_page(&self, cursor: &str) -> bool {
        self.backend.may_prefetch_page(cursor)
    }

    async fn fetch_resources_page_ahead(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        cursor: &str,
        limit: u32,
        max_bytes: u64,
    ) -> StorageResult<Option<ResourcePage>> {
        self.backend
            .fetch_reindex_page_ahead(tenant, resource_type, cursor, limit, max_bytes, None)
            .await
    }

    async fn fetch_resources_by_ids(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        ids: &[String],
    ) -> StorageResult<Vec<StoredResource>> {
        self.backend
            .fetch_resources_by_ids(tenant, resource_type, ids)
            .await
    }
}

/// An id-range view of a [`MongoBackend`] (#1739): every count, page,
/// prefetched page and catch-up round reads only ids in `range`. The walk and
/// its cursors are the backend's own.
struct RangedMongoReindexSource {
    backend: std::sync::Arc<MongoBackend>,
    range: ReindexIdRange,
}

#[async_trait]
impl ReindexSource for RangedMongoReindexSource {
    async fn list_resource_types(&self, tenant: &TenantContext) -> StorageResult<Vec<String>> {
        self.backend.list_resource_types(tenant).await
    }

    async fn count_resources(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
    ) -> StorageResult<u64> {
        self.backend
            .count_reindex_range(tenant, resource_type, &self.range)
            .await
    }

    async fn fetch_resources_page(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        cursor: Option<&str>,
        limit: u32,
    ) -> StorageResult<ResourcePage> {
        self.fetch_resources_page_capped(tenant, resource_type, cursor, limit, 0)
            .await
    }

    async fn fetch_resources_page_capped(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        cursor: Option<&str>,
        limit: u32,
        max_bytes: u64,
    ) -> StorageResult<ResourcePage> {
        self.backend
            .fetch_reindex_page(
                tenant,
                resource_type,
                cursor,
                limit,
                max_bytes,
                Some(&self.range),
                None,
            )
            .await
    }

    fn may_prefetch_page(&self, cursor: &str) -> bool {
        self.backend.may_prefetch_page(cursor)
    }

    async fn fetch_resources_page_ahead(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        cursor: &str,
        limit: u32,
        max_bytes: u64,
    ) -> StorageResult<Option<ResourcePage>> {
        self.backend
            .fetch_reindex_page_ahead(
                tenant,
                resource_type,
                cursor,
                limit,
                max_bytes,
                Some(&self.range),
            )
            .await
    }

    async fn fetch_resources_by_ids(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        ids: &[String],
    ) -> StorageResult<Vec<StoredResource>> {
        let in_range: Vec<String> = ids
            .iter()
            .filter(|id| self.range.contains(id))
            .cloned()
            .collect();
        self.backend
            .fetch_resources_by_ids(tenant, resource_type, &in_range)
            .await
    }
}

/// One step of the walk inside a single call (#1403); never leaves the
/// call — only `ReindexWalkCursor::Id`/`Round` do, as an encoded cursor.
enum WalkStep {
    Start,
    IdPhase {
        floor: DateTime<Utc>,
        after_id: Option<String>,
    },
    RoundStart {
        round: u8,
        floor: DateTime<Utc>,
    },
    Round {
        round: u8,
        floor: DateTime<Utc>,
        ceiling: DateTime<Utc>,
        walked: u64,
        after: Option<(DateTime<Utc>, String)>,
    },
}

impl From<ReindexWalkCursor> for WalkStep {
    fn from(cursor: ReindexWalkCursor) -> Self {
        match cursor {
            ReindexWalkCursor::Id { floor, after_id } => WalkStep::IdPhase {
                floor,
                after_id: Some(after_id),
            },
            ReindexWalkCursor::Round {
                round,
                floor,
                ceiling,
                walked,
                after_last_updated,
                after_id,
            } => WalkStep::Round {
                round,
                floor,
                ceiling,
                walked,
                after: Some((after_last_updated, after_id)),
            },
        }
    }
}

/// Converts a returned page plus its next cursor into a [`ResourcePage`],
/// exactly as HEAD's `fetch_resources_page` did (`:4851-4863` at c86d0f08b).
/// Each resource carries the local-reindex tag, so this backend's page writer
/// can tell a resource it read here and no longer finds from one it was handed
/// by another store (#2310).
fn reindex_page_from_docs(
    docs: &[Document],
    resource_type: &str,
    tenant: &TenantContext,
    next_cursor: ReindexWalkCursor,
) -> StorageResult<ResourcePage> {
    let resources = docs
        .iter()
        .map(|doc| {
            parse_history_row(doc, Some(resource_type), None)
                .map(|row| row.into_stored_resource(tenant).with_local_reindex_origin())
        })
        .collect::<StorageResult<Vec<_>>>()?;
    Ok(ResourcePage {
        resources,
        next_cursor: Some(next_cursor.encode()),
        skipped: Vec::new(),
    })
}

/// Maximum number of distinct ids bound in one `fetch_resources_by_ids`
/// `$in` lookup (#1500). Mongo has no driver-imposed bind-count ceiling like
/// SQLite's; this mirrors PostgreSQL's constant of the same name and value.
const REINDEX_IDS_QUERY_SIZE: usize = 1000;

/// Page streams this writer accepts per run at most
/// ([`ReindexTarget::max_streams`]). Measured on the 72k mix: the rebuild
/// scales almost linearly to four streams and still 2× from four to eight
/// (16.97 → 5.92 → 3.97 s); past that mongod's B-tree inserts are the bound.
const MONGO_MAX_REINDEX_STREAMS: usize = 8;

#[async_trait]
impl ReindexSource for MongoBackend {
    fn with_id_range(
        self: std::sync::Arc<Self>,
        range: ReindexIdRange,
    ) -> StorageResult<std::sync::Arc<dyn ReindexSource>> {
        Ok(std::sync::Arc::new(RangedMongoReindexSource {
            backend: self,
            range,
        }))
    }

    fn with_updated_since(
        self: std::sync::Arc<Self>,
        since: DateTime<Utc>,
    ) -> StorageResult<std::sync::Arc<dyn ReindexSource>> {
        Ok(std::sync::Arc::new(SinceMongoReindexSource {
            backend: self,
            since,
        }))
    }

    async fn list_resource_types(&self, tenant: &TenantContext) -> StorageResult<Vec<String>> {
        let db = self.get_database().await?;
        let resources: Collection<Document> = db.collection(MongoBackend::RESOURCES_COLLECTION);

        let types = resources
            .distinct(
                "resource_type",
                doc! { "tenant_id": tenant.tenant_id().as_str(), "is_deleted": false },
            )
            .await
            .map_err(|e| reindex_read_error("Failed to list resource types", e))?;

        Ok(types
            .into_iter()
            .filter_map(|b| b.as_str().map(str::to_string))
            .collect())
    }

    async fn count_resources(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
    ) -> StorageResult<u64> {
        self.count(tenant, Some(resource_type)).await
    }

    /// Split points over `idx_resources_identity`'s id order (see
    /// [`crate::search::reindex_split`]): a few bounded index walks, and a
    /// count only when the ids are not UUIDs. Each stream then walks its own
    /// range through [`Self::with_id_range`], catch-up rounds included.
    async fn id_range_boundaries(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        streams: usize,
        min_per_stream: u64,
    ) -> StorageResult<Vec<String>> {
        let tenant_id = tenant.tenant_id().as_str();
        crate::search::reindex_split::split_boundaries(
            streams,
            min_per_stream,
            |offset, limit, descending| async move {
                let db = self.get_database().await?;
                let resources = db.collection::<Document>(Self::RESOURCES_COLLECTION);
                let filter = doc! {
                    "tenant_id": tenant_id,
                    "resource_type": resource_type,
                    "is_deleted": false,
                };
                let mut cursor = resources
                    .find(filter)
                    .sort(doc! { "id": if descending { -1 } else { 1 } })
                    .skip(offset)
                    .limit(limit.min(i64::MAX as u64) as i64)
                    .projection(doc! { "id": 1, "_id": 0 })
                    .hint(Hint::Name(RESOURCES_IDENTITY_INDEX.to_string()))
                    .await
                    .map_err(|e| internal_error(format!("Failed to read resource ids: {e}")))?;
                let mut ids = Vec::new();
                while cursor
                    .advance()
                    .await
                    .map_err(|e| internal_error(format!("Failed to advance cursor: {e}")))?
                {
                    let doc: Document = cursor
                        .deserialize_current()
                        .map_err(|e| internal_error(format!("Failed to read resource id: {e}")))?;
                    if let Ok(id) = doc.get_str("id") {
                        ids.push(id.to_string());
                    }
                }
                Ok(ids)
            },
            || self.count(tenant, Some(resource_type)),
        )
        .await
    }

    /// Two phases per type (#1403): an id phase over live resources stamped
    /// before the floor, keyset on id and hinted to idx_resources_identity,
    /// then up to REINDEX_CATCH_UP_MAX_ROUNDS catch-up rounds over
    /// [floor, ceiling) in (last_updated, id) order on idx_resources_type_scan.
    /// A phase ends only on an empty query and the next phase starts in the
    /// same call, so the driver sees non-empty pages with Some(cursor) and one
    /// trailing empty page with None. The cursor is the versioned v2 grammar
    /// of ReindexWalkCursor.
    async fn fetch_resources_page(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        cursor: Option<&str>,
        limit: u32,
    ) -> StorageResult<ResourcePage> {
        self.fetch_reindex_page(tenant, resource_type, cursor, limit, 0, None, None)
            .await
    }

    /// Pages by resource count and, when `max_bytes` is set, by the raw BSON
    /// bytes of the `resources` rows the page reads: a page never exceeds
    /// `max_bytes` unless it holds exactly one resource (PostgreSQL's strict
    /// rule, not SQLite's overshoot-by-one, #1499). A byte-capped page continues
    /// the walk's current phase — it is never empty, so it never ends a phase —
    /// and its cursor names the last row it *took*, never a row the cap rejected.
    async fn fetch_resources_page_capped(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        cursor: Option<&str>,
        limit: u32,
        max_bytes: u64,
    ) -> StorageResult<ResourcePage> {
        self.fetch_reindex_page(tenant, resource_type, cursor, limit, max_bytes, None, None)
            .await
    }

    /// Only an id-phase continuation cursor may run ahead of the write in
    /// flight (#1403): its query reads the `resources` collection, which the
    /// page being written never touches (only `search_index` and
    /// `search_index_contained` do), so prefetching it changes nothing the
    /// write could observe. A catch-up round's query instead reads up to a
    /// ceiling fixed when the round started, not "now" — but prefetching a
    /// round page before the previous page's write has ended could still let
    /// a write that lands between the two reads be missed by both the
    /// current round and the next one, so rounds are excluded too. A cursor
    /// that fails to parse is rejected the same way. `reindex_prefetch` gates
    /// all of this off.
    ///
    /// Search offload does not: on a composite deployment the page being
    /// written goes to Elasticsearch, which the id-phase query reads even
    /// less of than this backend's own index collections, so the same
    /// argument holds (#1250). The gate that #1403 placed here covered only
    /// what its bench measured, standalone MongoDB.
    fn may_prefetch_page(&self, cursor: &str) -> bool {
        self.config().reindex_prefetch
            && matches!(
                ReindexWalkCursor::parse(cursor),
                Ok(ReindexWalkCursor::Id { .. })
            )
    }

    async fn fetch_resources_page_ahead(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        cursor: &str,
        limit: u32,
        max_bytes: u64,
    ) -> StorageResult<Option<ResourcePage>> {
        self.fetch_reindex_page_ahead(tenant, resource_type, cursor, limit, max_bytes, None)
            .await
    }

    /// A direct, `$in`-bounded point lookup (#1500), replacing the default's
    /// full-type scan-and-filter, which on MongoDB re-runs the whole #1403
    /// walk (newest-live probe, id phase, catch-up rounds) from the start on
    /// every call because its cursor starts at `None`. Unordered per the
    /// trait contract, so no sort and no cursor; ids are deduped and chunked
    /// to keep each `$in` bounded, and the lookup is hinted to the same
    /// unique identity index the id phase uses. A row that fails to decode
    /// is skipped with a warning rather than failing the whole batch
    /// (mirrors SQLite's `fetch_resources_by_ids`) — a
    /// `GenerationScope::Resources` batch is never retried, so one bad row
    /// must not cost the other requested ids their reindex.
    async fn fetch_resources_by_ids(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        ids: &[String],
    ) -> StorageResult<Vec<StoredResource>> {
        let mut unique: Vec<&str> = ids.iter().map(String::as_str).collect();
        unique.sort_unstable();
        unique.dedup();
        if unique.is_empty() {
            return Ok(Vec::new());
        }

        let db = self.get_database().await?;
        let resources = db.collection::<Document>(Self::RESOURCES_COLLECTION);
        let tenant_id = tenant.tenant_id().as_str();
        let mut found = Vec::with_capacity(unique.len());
        let mut skipped = 0usize;
        for batch in unique.chunks(REINDEX_IDS_QUERY_SIZE) {
            let filter = doc! {
                "tenant_id": tenant_id,
                "resource_type": resource_type,
                "is_deleted": false,
                "id": { "$in": batch },
            };
            let mut cursor = resources
                .find(filter)
                .hint(Hint::Name(RESOURCES_IDENTITY_INDEX.to_string()))
                .await
                .map_err(|e| reindex_read_error("Failed to fetch resources by ids", e))?;
            while cursor
                .advance()
                .await
                .map_err(|e| reindex_read_error("Failed to advance cursor", e))?
            {
                let doc: Document = cursor
                    .deserialize_current()
                    .map_err(|e| internal_error(format!("Failed to read resource: {e}")))?;
                match parse_history_row(&doc, Some(resource_type), None) {
                    Ok(row) => {
                        found.push(row.into_stored_resource(tenant).with_local_reindex_origin())
                    }
                    Err(e) => {
                        skipped += 1;
                        let id = doc.get_str("id").unwrap_or("<unknown>");
                        tracing::warn!(
                            tenant = %tenant_id,
                            resource_type,
                            resource_id = %id,
                            error = %e,
                            "reindex source: stored resource row cannot be decoded; skipping it"
                        );
                    }
                }
            }
        }
        if skipped > 0 {
            tracing::warn!(
                tenant = %tenant_id,
                resource_type,
                skipped,
                requested = unique.len(),
                "reindex source: skipped undecodable rows while fetching resources by ids"
            );
        }
        Ok(found)
    }
}

#[async_trait]
impl ReindexTarget for MongoBackend {
    /// Lists the distinct `resource_id`s the type has entries for, in
    /// `search_index` and `search_index_contained` (a contained row is keyed by
    /// its container's id), in id order. The cursor is the last id returned.
    ///
    /// Both collections lead their `(tenant_id, resource_type, resource_id)`
    /// index with the `$match` keys, so each page is an index range scan.
    async fn list_indexed_resource_ids_page(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        cursor: Option<&str>,
        limit: u32,
    ) -> StorageResult<(Vec<String>, Option<String>)> {
        // Honors `is_search_offloaded()`: this backend keeps no index then.
        if self.is_search_offloaded() || limit == 0 {
            return Ok((Vec::new(), None));
        }
        let db = self.get_database().await?;
        let mut matched = doc! {
            "tenant_id": tenant.tenant_id().as_str(),
            "resource_type": resource_type,
        };
        if let Some(after) = cursor {
            matched.insert("resource_id", doc! { "$gt": after });
        }

        let mut merged: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        let mut any_full = false;
        for collection in [
            MongoBackend::SEARCH_INDEX_COLLECTION,
            MongoBackend::SEARCH_INDEX_CONTAINED_COLLECTION,
        ] {
            let pipeline = vec![
                doc! { "$match": matched.clone() },
                doc! { "$group": { "_id": "$resource_id" } },
                doc! { "$sort": { "_id": 1 } },
                doc! { "$limit": i64::from(limit) },
            ];
            let mut rows = db
                .collection::<Document>(collection)
                .aggregate(pipeline)
                .await
                .map_err(|e| internal_error(format!("Failed to list indexed ids: {e}")))?;
            let mut count = 0u32;
            while rows
                .advance()
                .await
                .map_err(|e| internal_error(format!("Failed to list indexed ids: {e}")))?
            {
                let row = rows
                    .deserialize_current()
                    .map_err(|e| internal_error(format!("Failed to read indexed id: {e}")))?;
                if let Ok(id) = row.get_str("_id") {
                    merged.insert(id.to_string());
                }
                count += 1;
            }
            any_full |= count >= limit;
        }

        // Each collection returned its smallest `limit` ids, so the smallest
        // `limit` of the union are all present; anything cut here comes back
        // on the next page.
        let ids: Vec<String> = merged.into_iter().take(limit as usize).collect();
        let next = if any_full { ids.last().cloned() } else { None };
        Ok((ids, next))
    }

    async fn delete_search_entries(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        resource_id: &str,
    ) -> StorageResult<u64> {
        // Honors `is_search_offloaded()`: when Elasticsearch owns search, this
        // backend keeps no index of its own and there is nothing to delete.
        if self.is_search_offloaded() {
            return Ok(0);
        }

        let db = self.get_database().await?;
        let filter = doc! {
            "tenant_id": tenant.tenant_id().as_str(),
            "resource_type": resource_type,
            "resource_id": resource_id,
        };

        let result = db
            .collection::<Document>(MongoBackend::SEARCH_INDEX_COLLECTION)
            .delete_many(filter.clone())
            .await
            .map_err(|e| internal_error(format!("Failed to delete search entries: {e}")))?;

        // Contained rows key the same way (#1160 Task 4), so this default
        // `ReindexTarget` per-resource delete clears both collections too —
        // keeping the invariant intact even though `write_search_entries_page`
        // below overrides the page-level caller, making this single-resource
        // path unreachable on MongoDB today.
        let contained_result = db
            .collection::<Document>(MongoBackend::SEARCH_INDEX_CONTAINED_COLLECTION)
            .delete_many(filter)
            .await
            .map_err(|e| {
                internal_error(format!(
                    "Failed to delete search_index_contained entries: {e}"
                ))
            })?;

        Ok(result.deleted_count + contained_result.deleted_count)
    }

    async fn reindex_run_completed(
        &self,
        tenant: &TenantContext,
        coverage: crate::search::ReindexCoverage<'_>,
    ) {
        if self.is_search_offloaded() {
            return;
        }
        if let Err(error) = self
            .record_composite_tuple_codes_complete(tenant.tenant_id().as_str(), coverage)
            .await
        {
            tracing::warn!(%error, "could not record the tuple_code marker");
        }
    }

    async fn write_search_entries(
        &self,
        tenant: &TenantContext,
        resource: &StoredResource,
    ) -> StorageResult<usize> {
        // Delegates to the page method (a slice of one) so the single-resource
        // and batched-reindex paths write and count identically by
        // construction, and so this no longer pays a redundant second
        // `extract()` purely to compute a count (#1064) — a count that also
        // omitted any `_contained` rows the write itself inserted.
        self.write_search_entries_page(tenant, std::slice::from_ref(resource))
            .await
            .pop()
            .unwrap_or(Ok(0))
    }

    async fn clear_search_index(&self, tenant: &TenantContext) -> StorageResult<u64> {
        self.clear_search_index_for_types(tenant, None).await
    }

    async fn clear_search_index_for_types(
        &self,
        tenant: &TenantContext,
        resource_types: Option<&[String]>,
    ) -> StorageResult<u64> {
        if resource_types.is_some_and(|types| types.is_empty()) {
            return Ok(0);
        }
        // A rebuild resumed from its checkpoint would skip the resources whose
        // rows go here (#4342). First, so a stop in between is safe, and also
        // when search is offloaded: the checkpoint then describes the secondary's
        // index, which the same run clears.
        self.discard_reindex_checkpoint(tenant.tenant_id().as_str())
            .await?;
        if self.is_search_offloaded() {
            return Ok(0);
        }

        let db = self.get_database().await?;
        let tenant_id = tenant.tenant_id().as_str();
        let mut filter = doc! { "tenant_id": tenant_id };
        if let Some(types) = resource_types {
            filter.insert("resource_type", doc! { "$in": types });
        }
        let result = db
            .collection::<Document>(MongoBackend::SEARCH_INDEX_COLLECTION)
            .delete_many(filter.clone())
            .await
            .or_query_error("Failed to clear search index")?;

        // Contained rows carry their container's `resource_type`, so the same
        // filter clears exactly the contained rows of the containers this run
        // rebuilds (#1160 Task 4: none are left behind as orphans).
        let contained_result = db
            .collection::<Document>(MongoBackend::SEARCH_INDEX_CONTAINED_COLLECTION)
            .delete_many(filter)
            .await
            .or_query_error("Failed to clear contained search index")?;

        Ok(result.deleted_count + contained_result.deleted_count)
    }

    /// Rebuilds a whole page in one row snapshot, one (possibly chunked)
    /// `insert_many` and one (possibly chunked) delete of the replaced rows by
    /// `_id`, instead of the default's two `delete_many` plus one
    /// `insert_many` PER RESOURCE — `delete_search_entries` above, then
    /// `write_search_entries` -> `index_resource`'s own delete-then-insert
    /// (#1064). For a 100-resource page that was 300 sequential round trips;
    /// this is a handful per collection (more only if a page mixes resource
    /// types, which no production caller does — see the precondition below).
    ///
    /// The page's old rows are deleted after its new rows are in, never before
    /// (#2424): the snapshot records the ids of the rows the page's resources
    /// hold, the inserts add the new generation, and the delete removes exactly
    /// the snapshotted ids. A stop at any point (a crash, a dropped future, a
    /// failed command) leaves each resource with its old rows, its new rows or
    /// both, and a search in between still finds it. Searches group the rows
    /// of a resource by resource id, so two generations of rows return the
    /// resource once; the next write of the page (a re-run snapshots both
    /// generations) or of the resource removes the surplus. A resource whose
    /// new rows did not all land keeps its old rows.
    ///
    /// Building every resource's documents through
    /// [`Self::search_index_documents_checked`] keeps a rebuild and the CRUD
    /// path (`index_resource`) indexing identically by construction, and
    /// lets one resource's bad content fall back to minimal rows (as
    /// `index_resource` already does) while still reporting that resource as
    /// failed — mirroring what the old, per-resource `write_search_entries`
    /// did, and what SQLite's `write_search_entries_on` and Elasticsearch's
    /// override still do for the same case.
    ///
    /// The count each `Ok` reports is the number of documents actually
    /// written for that resource, which — unlike the old
    /// `write_search_entries`'s `extract(..).len()` — includes any
    /// `_contained` rows. `$reindex-status.entries_created` will read higher
    /// for corpora with `contained` resources as a result; this is a more
    /// truthful count of what was written, and matches SQLite's
    /// `write_search_entries_on` (which also adds `index_contained_resources`'
    /// count).
    ///
    /// Precondition: `resources` must hold each `(resource_type, id)` at most
    /// once; unlike Elasticsearch's `_id`-keyed upsert, a repeated id here
    /// would double-insert, because the snapshot of the rows to replace is
    /// taken once per run, up front. The production caller, `fetch_resources_page`, guarantees
    /// it: an id-phase page walks the unique `idx_resources_identity` in key
    /// order, and a catch-up page is de-duplicated by id (keeping the newest
    /// version) before it is returned (#1403). The same resource in two
    /// different calls is expected — a catch-up round rewrites what the id
    /// phase wrote.
    ///
    /// A transient driver failure of the snapshot, an insert, the delete or
    /// the verification is first retried by running the whole page again from
    /// its snapshot (`write_page_with_retry`, #2290): the saved insert batch is
    /// never resent, so the rows a failed run landed are removed by the next
    /// run's delete, with the old rows, rather than duplicated.
    ///
    /// A page-level failure that survives that — getting the database handle,
    /// the snapshot, the delete of the old rows, or an insert error the driver does not attribute to
    /// a specific document — reports the same `Err` for every resource in the page,
    /// because the failure cannot be attributed to individual documents
    /// (mirroring SQLite's BEGIN/COMMIT fan-out and Elasticsearch's
    /// `ensure_index` fan-out for the same reason). An unordered
    /// `insert_many` write error IS attributed to just the document(s) it
    /// names, via the same per-op index mapping the batched bulk-submit
    /// ingest uses (`bulk_ingest.rs`'s create-batch path) and that
    /// Elasticsearch's `send_bulk_index` uses for the same purpose.
    ///
    /// A page of `REINDEX_SUBBATCH_FIRST` resources or fewer, and every page
    /// on a current-thread runtime, always runs through the serial writer:
    /// one snapshot phase, then one insert phase (own rows, then contained
    /// rows, each chunked into `SEARCH_INDEX_INSERT_CHUNK`-sized `insert_many`
    /// commands), then the delete of the old rows. The snapshot completes
    /// fully before the insert phase starts and the delete only after it
    /// ends, and a chunked insert can still leave some new rows behind even
    /// when it goes on to fail (alongside the old rows, which are then not
    /// deleted): an earlier chunk that already committed keeps its
    /// rows, and the chunk that actually errored may keep some, all, or none
    /// of its own — an unordered `insert_many` failure (for example a
    /// write-concern error reported after the documents were written, or a
    /// transport error after partial application) does not guarantee the
    /// failing chunk inserted nothing. A larger page on a multi-thread
    /// runtime with the overlap
    /// configuration on instead runs through the overlapped writer, which
    /// splits the page into several sub-batches and inserts one while
    /// extracting the next; there too, a sub-batch insert failure reports
    /// `Err` for every resource in the page, but rows the earlier,
    /// already-completed sub-batches — and any chunk of the failing
    /// sub-batch that committed before the failure — inserted remain in the
    /// database.
    /// Up to [`MONGO_MAX_REINDEX_STREAMS`] streams, and no more than the
    /// connection pool holds: each stream keeps an `insert_many` in flight
    /// with its delete and prefetch beside it, and the driver's pool queues
    /// the rest. An offloaded writer no-ops and must not cap the writer
    /// that works.
    fn max_streams(&self) -> usize {
        if self.is_search_offloaded() {
            usize::MAX
        } else {
            (self.config().effective_max_pool_size() as usize).clamp(1, MONGO_MAX_REINDEX_STREAMS)
        }
    }

    /// Pages are plain `delete_many`/`insert_many` commands; no foreground
    /// writer waits on a process-wide lock here.
    fn wants_page_yield(&self) -> bool {
        false
    }

    async fn write_search_entries_page_timed(
        &self,
        tenant: &TenantContext,
        resources: &[StoredResource],
        stats: &mut ReindexPageStats,
    ) -> Vec<StorageResult<usize>> {
        if resources.is_empty() {
            return Vec::new();
        }
        let _page_span = crate::perf::span(crate::perf::Phase::ReindexPage);
        // Honors `is_search_offloaded()`: when Elasticsearch owns search,
        // this backend keeps no index of its own, so there is nothing to
        // delete or insert and every resource reports 0 entries written.
        if self.is_search_offloaded() {
            return resources.iter().map(|_| Ok(0)).collect();
        }
        let db = match self.get_database().await {
            Ok(db) => db,
            Err(e) => {
                return super::reindex_pipeline::PageFailure::storage(e).fan_out(resources.len());
            }
        };
        let tenant_id = tenant.tenant_id().as_str();
        let multi_thread = super::reindex_pipeline::tokio_multi_thread_runtime();
        let overlapped = self.config().reindex_overlap
            && multi_thread
            && resources.len() > super::reindex_pipeline::REINDEX_SUBBATCH_FIRST;
        if resources.len() > super::reindex_pipeline::REINDEX_SUBBATCH_FIRST {
            self.log_reindex_mode_once(multi_thread, overlapped);
        }
        let outcome = self
            .write_page_with_retry(&db, tenant_id, resources, stats, multi_thread, overlapped)
            .await;
        outcome.unwrap_or_else(|failure| failure.fan_out(resources.len()))
    }

    /// Delegates to [`Self::write_search_entries_page_timed`] with a
    /// throwaway `ReindexPageStats`, so the two cannot diverge (#1403).
    async fn write_search_entries_page(
        &self,
        tenant: &TenantContext,
        resources: &[StoredResource],
    ) -> Vec<StorageResult<usize>> {
        let mut stats = ReindexPageStats::default();
        self.write_search_entries_page_timed(tenant, resources, &mut stats)
            .await
    }

    /// `missing_params` is this backend's search metadata (#1984), and only
    /// while it owns search: an offloaded deployment never reads it.
    fn supports_search_metadata(&self) -> bool {
        !self.is_search_offloaded()
    }

    /// Backfills `missing_params` without a rebuild (#2008); see
    /// `write_metadata_page`.
    async fn write_search_metadata_page(
        &self,
        tenant: &TenantContext,
        resources: &[StoredResource],
        skip_existing: bool,
    ) -> (
        Vec<StorageResult<()>>,
        u64,
        Vec<crate::search::ExtractionFailure>,
    ) {
        if resources.is_empty() {
            return (Vec::new(), 0, Vec::new());
        }
        let n = resources.len();
        let db = match self.get_database().await {
            Ok(db) => db,
            Err(e) => return super::reindex_pipeline::PageFailure::storage(e).fan_out_metadata(n),
        };
        self.write_metadata_page(&db, tenant.tenant_id().as_str(), resources, skip_existing)
            .await
            .unwrap_or_else(|failure| failure.fan_out_metadata(n))
    }
}

/// Documents per `insert_many` when the serial or overlapped writer's
/// `insert_sub_batch` flattens a sub-batch's index documents into one
/// insert. Mirrors `bulk_ingest.rs`'s `INSERT_DOCS_PER_COMMAND` (same value,
/// same rationale: bound how much the driver serializes per command) without
/// depending on that module, since a sub-batch's `search_index` documents
/// are built the same way a batch's are. It also caps the search rows that one
/// chunk of a transaction Bundle's staged creates holds (`bundle_creates`,
/// #1977).
pub(super) const SEARCH_INDEX_INSERT_CHUNK: usize = 5_000;

/// Chunked, unordered `insert_many` of `docs` into `collection`, attributing
/// each document to the resource index at the same position in `owners`.
///
/// Called by `insert_sub_batch` once per destination collection
/// (`search_index` for a sub-batch's own rows, `search_index_contained` for
/// its contained rows, if any) so a failed contained insert attributes back
/// to its resource exactly like a failed own insert.
///
/// Returns the per-resource write failures found, each message already
/// carrying `error_context` (so a `search_index_contained` failure reads as
/// that, not as "Failed to insert search index entries" regardless of which
/// collection actually failed). A page-level error — one the driver did not
/// attribute to specific documents — is returned as `Err`, for the caller to
/// fan out to every resource in the page. Also counts each command it issues,
/// and the documents in it, into `stats` (#1403).
pub(super) async fn insert_search_entries_chunk(
    collection: &mongodb::Collection<Document>,
    owners: &[usize],
    docs: &[Document],
    error_context: &str,
    stats: &mut ReindexPageStats,
) -> Result<HashMap<usize, String>, super::reindex_pipeline::PageFailure> {
    let mut insert_failures: HashMap<usize, String> = HashMap::new();
    let mut offset = 0usize;
    for chunk in docs.chunks(SEARCH_INDEX_INSERT_CHUNK) {
        stats.insert_commands += 1;
        stats.inserted_entries += chunk.len() as u64;
        match collection.insert_many(chunk).ordered(false).await {
            Ok(_) => {}
            Err(e) => {
                if fails_insert_page(&e, &owners[offset..], error_context, &mut insert_failures) {
                    return Err(
                        super::reindex_pipeline::PageFailure::driver(error_context, e)
                            .with_permanent(insert_failures),
                    );
                }
            }
        }
        offset += chunk.len();
    }
    Ok(insert_failures)
}

/// Attributes the write errors of a failed insert to the resources in `owners`,
/// and returns whether the page fails as a whole: also when a document was only
/// refused for now, which says nothing about the document.
fn fails_insert_page(
    error: &MongoError,
    owners: &[usize],
    error_context: &str,
    insert_failures: &mut HashMap<usize, String>,
) -> bool {
    let MongoErrorKind::InsertMany(insert_many) = error.kind.as_ref() else {
        return true;
    };
    let mut refused_for_now = false;
    for write_error in insert_many.write_errors.iter().flatten() {
        if super::reindex_pipeline::is_transient_write_code(write_error.code) {
            refused_for_now = true;
            continue;
        }
        insert_failures
            .entry(owners[write_error.index])
            .or_insert_with(|| format!("{error_context}: {}", write_error.message));
    }
    refused_for_now
        || insert_many.write_concern_error.is_some()
        || insert_many.write_errors.as_ref().is_none_or(Vec::is_empty)
}

/// Most catch-up rounds one type's `$reindex` walk runs (#1403).
const REINDEX_CATCH_UP_MAX_ROUNDS: u8 = 3;
/// Smallest catch-up margin honoured: below it every round would count as
/// "needed" and a quiescent type would run all rounds.
const REINDEX_CATCH_UP_MARGIN_MIN_MS: u64 = 1_000;
/// Largest catch-up margin honoured, so `t0 - margin` stays in range.
const REINDEX_CATCH_UP_MARGIN_MAX_MS: u64 = 86_400_000;

/// The walk position handed to the driver between calls (#1403). `v2|` and a
/// tag version the grammar; anything else is a foreign or corrupt cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ReindexWalkCursor {
    Id {
        floor: DateTime<Utc>,
        after_id: String,
    },
    Round {
        round: u8,
        floor: DateTime<Utc>,
        ceiling: DateTime<Utc>,
        walked: u64,
        after_last_updated: DateTime<Utc>,
        after_id: String,
    },
}

impl ReindexWalkCursor {
    fn encode(&self) -> String {
        match self {
            ReindexWalkCursor::Id { floor, after_id } => {
                format!("v2|i|{}|{}", format_walk_instant(*floor), after_id)
            }
            ReindexWalkCursor::Round {
                round,
                floor,
                ceiling,
                walked,
                after_last_updated,
                after_id,
            } => format!(
                "v2|c|{}|{}|{}|{}|{}|{}",
                round,
                format_walk_instant(*floor),
                format_walk_instant(*ceiling),
                walked,
                format_walk_instant(*after_last_updated),
                after_id
            ),
        }
    }

    /// Anything that does not exactly match the grammar (including HEAD's
    /// `<rfc3339>|<id>` and an empty string) is `SearchError::InvalidCursor`.
    /// A cursor this process did not produce means there is a bug; restarting
    /// the type could loop forever, so the run fails instead (#1403).
    fn parse(cursor: &str) -> StorageResult<Self> {
        let invalid = || {
            StorageError::Search(SearchError::InvalidCursor {
                cursor: cursor.to_string(),
            })
        };
        let rest = cursor.strip_prefix("v2|").ok_or_else(invalid)?;
        let (tag, rest) = rest.split_once('|').ok_or_else(invalid)?;
        match tag {
            "i" => {
                let (floor, after_id) = rest.split_once('|').ok_or_else(invalid)?;
                if after_id.is_empty() {
                    return Err(invalid());
                }
                let floor = DateTime::parse_from_rfc3339(floor)
                    .map_err(|_| invalid())?
                    .with_timezone(&Utc);
                Ok(ReindexWalkCursor::Id {
                    floor,
                    after_id: after_id.to_string(),
                })
            }
            "c" => {
                let fields: Vec<&str> = rest.splitn(6, '|').collect();
                let [round, floor, ceiling, walked, after_lu, after_id] = fields[..] else {
                    return Err(invalid());
                };
                if after_id.is_empty() {
                    return Err(invalid());
                }
                let round: u8 = round.parse().map_err(|_| invalid())?;
                if !(1..=REINDEX_CATCH_UP_MAX_ROUNDS).contains(&round) {
                    return Err(invalid());
                }
                let walked: u64 = walked.parse().map_err(|_| invalid())?;
                let floor = DateTime::parse_from_rfc3339(floor)
                    .map_err(|_| invalid())?
                    .with_timezone(&Utc);
                let ceiling = DateTime::parse_from_rfc3339(ceiling)
                    .map_err(|_| invalid())?
                    .with_timezone(&Utc);
                let after_last_updated = DateTime::parse_from_rfc3339(after_lu)
                    .map_err(|_| invalid())?
                    .with_timezone(&Utc);
                if !(floor < ceiling && floor <= after_last_updated && after_last_updated < ceiling)
                {
                    return Err(invalid());
                }
                Ok(ReindexWalkCursor::Round {
                    round,
                    floor,
                    ceiling,
                    walked,
                    after_last_updated,
                    after_id: after_id.to_string(),
                })
            }
            _ => Err(invalid()),
        }
    }
}

/// Whether round-start should run the round, declare the walk complete, or
/// stop at the round cap (#1403).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RoundStartDecision {
    Run,
    Complete,
    CapReached,
}

fn truncate_to_millis(dt: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::<Utc>::from_timestamp_millis(dt.timestamp_millis()).unwrap_or(dt)
}

fn format_walk_instant(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Clamps a configured margin to `[REINDEX_CATCH_UP_MARGIN_MIN_MS,
/// REINDEX_CATCH_UP_MARGIN_MAX_MS]` (#1403).
fn reindex_catch_up_margin(configured_ms: u64) -> chrono::Duration {
    chrono::Duration::milliseconds(configured_ms.clamp(
        REINDEX_CATCH_UP_MARGIN_MIN_MS,
        REINDEX_CATCH_UP_MARGIN_MAX_MS,
    ) as i64)
}

/// `min(newest_live + 1 ms, t0 - margin)` (#1403).
fn reindex_catch_up_floor(
    t0: DateTime<Utc>,
    newest_live: Option<DateTime<Utc>>,
    margin: chrono::Duration,
) -> DateTime<Utc> {
    let fresh = truncate_to_millis(t0 - margin);
    match newest_live {
        Some(newest) => (newest + chrono::Duration::milliseconds(1)).min(fresh),
        None => fresh,
    }
}

/// `max(now + margin, newest_live + 1 ms)` (#1403).
fn reindex_catch_up_ceiling(
    now: DateTime<Utc>,
    newest_live: Option<DateTime<Utc>>,
    margin: chrono::Duration,
) -> DateTime<Utc> {
    let by_margin = truncate_to_millis(now + margin);
    match newest_live {
        Some(newest) => by_margin.max(newest + chrono::Duration::milliseconds(1)),
        None => by_margin,
    }
}

/// Whether a time-scoped walk's window `[floor, ..)` holds every live row of
/// the type (#945), so it can run as the whole-type id walk: true when the
/// type has no live row, or its oldest live `last_updated` is at or after
/// `floor`.
fn reindex_time_floor_covers_whole_type(
    oldest_live: Option<DateTime<Utc>>,
    floor: DateTime<Utc>,
) -> bool {
    oldest_live.is_none_or(|oldest| oldest >= floor)
}

/// How long a whole-type id walk waits for the type's newest write to leave
/// the catch-up margin (#945).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettleWait {
    /// The newest write is already older than the margin (or there is none):
    /// the id phase covers the whole type, start now.
    None,
    /// The writes have stopped: sleep this long, then the id phase covers the
    /// whole type.
    Wait(std::time::Duration),
    /// Writes are still landing (or are stamped in the future): keep the time
    /// walk, which handles recent rows in `(last_updated, id)` order.
    Active,
}

/// The newest write must be at least this old before a walk waits for it
/// instead of falling back to the time walk (#945).
const REINDEX_SETTLE_QUIET: chrono::Duration = chrono::Duration::seconds(10);

/// The longest a whole-type id walk sleeps for the catch-up margin to pass
/// (#945). Beyond it the walk starts at once on the time walk.
const REINDEX_SETTLE_MAX_WAIT: chrono::Duration = chrono::Duration::seconds(30);

/// Decides what a whole-type id walk does about a type written within the
/// catch-up `margin` (#945): the id phase reads rows older than
/// `t0 - margin`, so a newer row would otherwise push the whole type into the
/// slow time walk. Waiting out the remainder of the margin keeps the margin's
/// guarantee unchanged; a type still being written (newest write younger than
/// [`REINDEX_SETTLE_QUIET`] or stamped ahead of `now`) is not waited for.
fn reindex_settle_wait(
    newest_live: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    margin: chrono::Duration,
) -> SettleWait {
    let Some(newest) = newest_live else {
        return SettleWait::None;
    };
    let age = now - newest;
    if age >= margin {
        return SettleWait::None;
    }
    if age < REINDEX_SETTLE_QUIET.min(margin / 2) {
        return SettleWait::Active;
    }
    // One extra millisecond: `newest + margin` itself still counts as inside.
    let remaining = margin - age + chrono::Duration::milliseconds(1);
    // A longer wait is not worth it: the time walk is slower, but it starts
    // now and a cancelled job does not sit asleep holding its slots.
    if remaining > REINDEX_SETTLE_MAX_WAIT {
        return SettleWait::Active;
    }
    SettleWait::Wait(remaining.to_std().unwrap_or_default())
}

/// Whether the next round should run, or the walk is done (#1403).
fn reindex_round_start_decision(
    round: u8,
    floor: DateTime<Utc>,
    now: DateTime<Utc>,
    margin: chrono::Duration,
) -> RoundStartDecision {
    if round == 1 {
        return RoundStartDecision::Run;
    }
    if now < floor - margin / 2 {
        return RoundStartDecision::Complete;
    }
    if round > REINDEX_CATCH_UP_MAX_ROUNDS {
        return RoundStartDecision::CapReached;
    }
    RoundStartDecision::Run
}

/// The id phase's filter: live resources older than `floor`, keyset on `id`
/// (#1403), within `range` (#1739).
fn reindex_id_page_filter(
    tenant_id: &str,
    resource_type: &str,
    floor: DateTime<Utc>,
    after_id: Option<&str>,
    range: Option<&ReindexIdRange>,
) -> Document {
    let mut filter = doc! {
        "tenant_id": tenant_id,
        "resource_type": resource_type,
        "is_deleted": false,
        "last_updated": { "$lt": chrono_to_bson(floor) },
    };
    if let Some(bounds) = reindex_id_bounds(after_id, range) {
        filter.insert("id", bounds);
    }
    filter
}

/// The `id` condition of a reindex query: after `after_id` (the keyset) and
/// within `range` (#1739), or `None` when neither applies.
fn reindex_id_bounds(after_id: Option<&str>, range: Option<&ReindexIdRange>) -> Option<Document> {
    let mut bounds = Document::new();
    if let Some(after_id) = after_id {
        bounds.insert("$gt", after_id);
    }
    if let Some(start) = range.and_then(|range| range.start.as_deref()) {
        bounds.insert("$gte", start);
    }
    if let Some(end) = range.and_then(|range| range.end.as_deref()) {
        bounds.insert("$lt", end);
    }
    (!bounds.is_empty()).then_some(bounds)
}

/// A catch-up round's filter over `[floor, ceiling)`, keyset on
/// `(last_updated, id)` once a page has been returned (#1403), within
/// `range` (#1739).
fn reindex_catch_up_page_filter(
    tenant_id: &str,
    resource_type: &str,
    floor: DateTime<Utc>,
    ceiling: DateTime<Utc>,
    after: Option<(DateTime<Utc>, &str)>,
    range: Option<&ReindexIdRange>,
) -> Document {
    let mut filter = doc! {
        "tenant_id": tenant_id,
        "resource_type": resource_type,
        "is_deleted": false,
    };
    if let Some(bounds) = reindex_id_bounds(None, range) {
        filter.insert("id", bounds);
    }
    match after {
        None => {
            filter.insert(
                "last_updated",
                doc! { "$gte": chrono_to_bson(floor), "$lt": chrono_to_bson(ceiling) },
            );
        }
        Some((after_lu, after_id)) => {
            filter.insert(
                "$or",
                vec![
                    doc! { "last_updated": { "$gt": chrono_to_bson(after_lu), "$lt": chrono_to_bson(ceiling) } },
                    doc! { "last_updated": chrono_to_bson(after_lu), "id": { "$gt": after_id } },
                ],
            );
        }
    }
    filter
}

/// Keeps only the last (newest) occurrence of each `id` in `docs`, preserving
/// scan order otherwise; a document with no string `id` is kept in place and
/// left to fail parsing with HEAD's error (#1403).
fn dedupe_reindex_page_keep_last(docs: Vec<Document>) -> Vec<Document> {
    let mut last_index_for_id: HashMap<String, usize> = HashMap::new();
    for (i, doc) in docs.iter().enumerate() {
        if let Ok(id) = doc.get_str("id") {
            last_index_for_id.insert(id.to_string(), i);
        }
    }
    docs.into_iter()
        .enumerate()
        .filter(|(i, doc)| match doc.get_str("id").ok() {
            Some(id) => last_index_for_id.get(id) == Some(i),
            None => true,
        })
        .map(|(_, doc)| doc)
        .collect()
}

#[cfg(test)]
mod offloaded_identifier_guard_tests {
    use super::*;
    use crate::types::{SearchModifier, SearchValue};

    fn identifier_param() -> SearchParameter {
        SearchParameter {
            name: "identifier".to_string(),
            param_type: SearchParamType::Token,
            values: vec![SearchValue::eq("MRN-1")],
            ..Default::default()
        }
    }

    #[test]
    fn rejects_non_token_type() {
        let param = SearchParameter {
            param_type: SearchParamType::String,
            ..identifier_param()
        };
        let err = MongoBackend::validate_offloaded_identifier_param(&param).unwrap_err();
        assert!(
            err.to_string()
                .contains("unsupported parameter type 'string'")
        );
    }

    #[test]
    fn rejects_modifier() {
        let param = SearchParameter {
            modifier: Some(SearchModifier::Missing),
            ..identifier_param()
        };
        let err = MongoBackend::validate_offloaded_identifier_param(&param).unwrap_err();
        assert!(err.to_string().contains("missing"));
    }

    #[test]
    fn rejects_non_eq_prefix() {
        let param = SearchParameter {
            values: vec![SearchValue::new(SearchPrefix::Ne, "MRN-1")],
            ..identifier_param()
        };
        let err = MongoBackend::validate_offloaded_identifier_param(&param).unwrap_err();
        assert!(err.to_string().contains("Unsupported prefix 'ne'"));
    }

    #[test]
    fn accepts_plain_token() {
        MongoBackend::validate_offloaded_identifier_param(&identifier_param()).unwrap();
    }
}

#[cfg(test)]
mod index_date_tests {
    use super::*;

    /// A search value and the stored value it should match must never be zoned
    /// differently. Both are read by the shared `FhirDateValue` (the writer
    /// since #1315): for every value the search grammar accepts, the instant
    /// indexed must be the start of the range searched (both are then cut to
    /// the millisecond a BSON date holds).
    ///
    /// That includes what a resource cannot validly carry but real data does —
    /// `hh:mm` without seconds — and a `:60` leap second, which the search
    /// side reads as the next second.
    #[test]
    fn search_and_index_agree_on_every_valid_value() {
        for value in [
            "2013",
            "2013-04",
            "2013-12",
            "2013-04-05",
            "2024-02-29",
            "2013-04-05T09:20:00",
            "2013-04-05T09:20:00Z",
            "2013-04-05T09:20:00-04:00",
            "2013-04-05T18:50:00+05:30",
            "2013-04-05T09:20:00-00:00",
            "2013-04-05T23:20:00+14:00",
            "2013-04-05T09:20:00.5Z",
            "2013-04-05T23:30:00.123-04:00",
            "2021-11-10T16:48:57.246958-08:00",
            // Minutes without seconds (#1315).
            "2013-04-05T09:20",
            "2013-04-05T09:20Z",
            "2013-04-05T09:20-04:00",
            "2013-04-05T18:50+05:30",
            "2013-04-05T09:20-00:00",
            "2013-04-05T23:59-14:00",
            // A leap second is the first instant of the next second.
            "2016-12-31T23:59:60Z",
            "2013-04-05T09:20:60",
            "2016-12-31T18:59:60-05:00",
            "2016-12-31T23:59:60.5Z",
            // Nine fraction digits, and digits past the ninth.
            "2013-04-05T09:20:00.123456789Z",
            "2013-04-05T09:20:00.1234567891Z",
            "2013-04-05T09:20:00.12345678912345-04:00",
            // The edges of the supported years.
            "0001",
            "0001-01-01T00:00:00Z",
            "0001-01-01T14:00:00+14:00",
            "9999",
            "9999-12-31",
            "9999-12-31T23:59",
            "9999-12-31T23:59:59Z",
            "9999-12-31T09:59:59-14:00",
        ] {
            let searched = crate::search::FhirDateValue::parse(value)
                .unwrap_or_else(|e| panic!("{value} is a valid search value: {e}"));
            assert_eq!(
                normalize_date_for_mongo(value),
                Some(searched.start),
                "{value}"
            );
            let (start, _) = searched.range_at(crate::search::StorageResolution::Millis);
            assert_eq!(
                normalize_date_for_mongo(value).map(chrono_to_bson),
                Some(chrono_to_bson(start)),
                "{value} at BSON resolution"
            );
        }
    }

    /// #1315 itself: minutes without seconds are not RFC 3339, so the lenient
    /// reading — all there was — dropped the value and the index document was
    /// skipped.
    #[test]
    fn minute_precision_values_are_indexed() {
        for (value, expected) in [
            ("2013-04-05T09:20", "2013-04-05T09:20:00+00:00"),
            ("2013-04-05T09:20Z", "2013-04-05T09:20:00+00:00"),
            ("2013-04-05T09:20-04:00", "2013-04-05T13:20:00+00:00"),
            ("2013-04-05T18:50+05:30", "2013-04-05T13:20:00+00:00"),
        ] {
            assert_eq!(
                normalize_date_for_mongo_lenient(value),
                None,
                "{value} before"
            );
            assert_eq!(
                normalize_date_for_mongo(value).map(|t| t.to_rfc3339()),
                Some(expected.to_string()),
                "{value}"
            );
        }
    }

    /// The only value both readings accept and disagree on. Chrono keeps a
    /// leap second as `:59` plus a second of nanoseconds, which a BSON date
    /// holds as `:59.999`-and-a-bit at best; the search side looks for it *at*
    /// the next second.
    #[test]
    fn leap_second_is_indexed_where_the_search_side_looks_for_it() {
        let lenient =
            normalize_date_for_mongo_lenient("2016-12-31T23:59:60Z").expect("chrono reads it");
        assert_eq!(lenient.timestamp(), 1_483_228_799, "lenient: still :59");
        let indexed = normalize_date_for_mongo("2016-12-31T23:59:60Z").expect("indexed");
        assert_eq!(indexed.to_rfc3339(), "2017-01-01T00:00:00+00:00");
    }

    /// The search side trims a value and reads a space in the zone-sign
    /// position as a form-decoded `+` (#1296). Neither applies to a stored
    /// value: there a space is not part of a date, and the value is skipped as
    /// it always was rather than indexed at a zone nobody wrote.
    #[test]
    fn search_side_repairs_do_not_apply_to_stored_values() {
        for value in [
            "2013-04-05T18:50:00 05:30",
            "2013-04-05T18:50 05:30",
            " 2013-04-05T09:20",
            "2013-04-05T09:20 ",
            " 2013-04-05 ",
        ] {
            assert!(
                crate::search::FhirDateValue::parse(value).is_ok(),
                "{value:?} is accepted as a search value"
            );
            assert_eq!(normalize_date_for_mongo(value), None, "{value:?}");
        }
    }

    fn date_document(value: IndexValue) -> Option<Document> {
        let backend = MongoBackend::new(super::super::backend::MongoBackendConfig::default())
            .expect("backend without a connection");
        let extracted = ExtractedValue::new(
            "date",
            "http://hl7.org/fhir/SearchParameter/clinical-date",
            crate::types::SearchParamType::Date,
            value,
        );
        backend.build_search_index_document("t1", "Encounter", "e1", &extracted)
    }

    fn stored(doc: &Document, field: &str) -> String {
        bson_to_chrono(doc.get_datetime(field).expect(field)).to_rfc3339()
    }

    /// #1391: every date row stores the range it covers — a point to the end
    /// of its precision, a `Period` to the end of its own `end`, and an open
    /// side at the edge of the supported years.
    #[test]
    fn date_rows_store_the_range_they_cover() {
        let point = date_document(IndexValue::date("2020-06")).expect("point");
        assert_eq!(stored(&point, "value_date"), "2020-06-01T00:00:00+00:00");
        assert_eq!(
            stored(&point, "value_date_end"),
            "2020-07-01T00:00:00+00:00"
        );

        let period = date_document(
            IndexValue::date_range(Some("2019-06-15"), Some("2020-03")).expect("period"),
        )
        .expect("period row");
        assert_eq!(stored(&period, "value_date"), "2019-06-15T00:00:00+00:00");
        assert_eq!(
            stored(&period, "value_date_end"),
            "2020-04-01T00:00:00+00:00"
        );

        let open_end = date_document(IndexValue::date_range(Some("2019"), None).expect("open"))
            .expect("open-ended row");
        assert_eq!(stored(&open_end, "value_date"), "2019-01-01T00:00:00+00:00");
        assert_eq!(
            *open_end.get_datetime("value_date_end").unwrap(),
            chrono_to_bson(crate::search::open_end(
                crate::search::StorageResolution::Millis
            ))
        );

        let open_start = date_document(IndexValue::date_range(None, Some("2020")).expect("open"))
            .expect("open-started row");
        assert_eq!(
            *open_start.get_datetime("value_date").unwrap(),
            chrono_to_bson(crate::search::open_start())
        );
        assert_eq!(
            stored(&open_start, "value_date_end"),
            "2021-01-01T00:00:00+00:00"
        );
    }

    /// A `Period` whose `end` is not a date is skipped whole, like any other
    /// unparseable date: indexing it as open would over-match.
    #[test]
    fn a_period_with_a_bad_end_is_skipped() {
        let bad = IndexValue::date_range(Some("2020-01-01"), Some("not-a-date")).expect("period");
        assert!(date_document(bad).is_none());
    }

    /// What the strict grammar rejects still goes through the lenient reading,
    /// exactly as before: the strict pass only ever adds index documents.
    #[test]
    fn values_outside_the_grammar_keep_the_lenient_reading() {
        for value in [
            // Offset beyond ±14:00.
            "2013-04-05T09:20:00+14:30",
            // Valid text whose UTC instant is past the year 9999.
            "9999-12-31T23:59:59-01:00",
            // Its range would have no width left inside the supported years.
            "9999-12-31T23:59:59.999999999Z",
        ] {
            assert!(
                crate::search::FhirDateValue::parse(value).is_err(),
                "{value} is outside the search grammar"
            );
            assert!(normalize_date_for_mongo_lenient(value).is_some(), "{value}");
            assert_eq!(
                normalize_date_for_mongo(value),
                normalize_date_for_mongo_lenient(value),
                "{value}"
            );
        }
    }

    /// Never a timestamp for something that is not a date.
    #[test]
    fn unparseable_values_are_dropped_not_substituted() {
        for value in ["", "not-a-date", "2024-13-45T99:99:99", "T00:00:00"] {
            assert_eq!(normalize_date_for_mongo(value), None, "{value:?}");
        }
    }
}

#[cfg(test)]
mod history_query_tests {
    //! Docker-free unit tests for the pure query builders behind #1053's
    //! fix: the server-side cursor predicate, sort, and fetch-limit that
    //! `history_type`/`history_system` now push to MongoDB instead of
    //! draining the whole history corpus into Rust before paging.

    use super::*;
    use crate::types::Pagination;

    fn cursor_params(sort_values: Vec<CursorValue>, resource_id: &str) -> HistoryParams {
        let cursor = PageCursor::new(sort_values, resource_id);
        HistoryParams {
            pagination: Pagination::with_cursor(10, cursor.encode()),
            ..HistoryParams::default()
        }
    }

    #[test]
    fn type_history_cursor_or_matches_expected_shape() {
        let ts = DateTime::parse_from_rfc3339("2024-01-01T00:00:10Z")
            .unwrap()
            .with_timezone(&Utc);
        let params = cursor_params(
            vec![
                CursorValue::String(ts.to_rfc3339()),
                CursorValue::String("obs-5".to_string()),
            ],
            "Observation",
        );

        let or_branches = type_history_cursor_or(&params).expect("expected a cursor predicate");
        let expected_ts = chrono_to_bson(ts);
        assert_eq!(
            or_branches,
            vec![
                doc! { "last_updated": { "$lt": expected_ts } },
                doc! { "last_updated": expected_ts, "id": { "$lt": "obs-5" } },
            ]
        );
    }

    #[test]
    fn system_history_cursor_or_matches_expected_3_branch_shape() {
        let ts = DateTime::parse_from_rfc3339("2024-01-01T00:00:10Z")
            .unwrap()
            .with_timezone(&Utc);
        let params = cursor_params(
            vec![
                CursorValue::String(ts.to_rfc3339()),
                CursorValue::String("Observation".to_string()),
                CursorValue::String("obs-5".to_string()),
            ],
            "system",
        );

        let or_branches = system_history_cursor_or(&params).expect("expected a cursor predicate");
        let expected_ts = chrono_to_bson(ts);
        assert_eq!(
            or_branches,
            vec![
                doc! { "last_updated": { "$lt": expected_ts } },
                doc! {
                    "last_updated": expected_ts,
                    "resource_type": { "$lt": "Observation" },
                },
                doc! {
                    "last_updated": expected_ts,
                    "resource_type": "Observation",
                    "id": { "$lt": "obs-5" },
                },
            ]
        );
    }

    #[test]
    fn cursor_or_is_none_for_absent_cursor() {
        let params = HistoryParams::default();
        assert!(type_history_cursor_or(&params).is_none());
        assert!(system_history_cursor_or(&params).is_none());
    }

    #[test]
    fn cursor_or_is_none_for_malformed_cursor() {
        // Only one sort value: type history needs 2, system needs 3.
        let ts = Utc::now();
        let params = cursor_params(vec![CursorValue::String(ts.to_rfc3339())], "Observation");
        assert!(type_history_cursor_or(&params).is_none());
        assert!(system_history_cursor_or(&params).is_none());

        // Two sort values: enough for type history, not for system history.
        let params2 = cursor_params(
            vec![
                CursorValue::String(ts.to_rfc3339()),
                CursorValue::String("obs-5".to_string()),
            ],
            "Observation",
        );
        assert!(type_history_cursor_or(&params2).is_some());
        assert!(system_history_cursor_or(&params2).is_none());
    }

    #[test]
    fn cursor_or_is_none_for_offset_mode_pagination() {
        let params = HistoryParams {
            pagination: Pagination::offset(5),
            ..HistoryParams::default()
        };
        assert!(type_history_cursor_or(&params).is_none());
        assert!(system_history_cursor_or(&params).is_none());
    }

    #[test]
    fn since_before_range_coexists_with_cursor_or_without_key_collision() {
        let since = DateTime::parse_from_rfc3339("2024-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let before = DateTime::parse_from_rfc3339("2024-06-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let cursor_ts = DateTime::parse_from_rfc3339("2024-03-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        let mut params = cursor_params(
            vec![
                CursorValue::String(cursor_ts.to_rfc3339()),
                CursorValue::String("obs-5".to_string()),
            ],
            "Observation",
        );
        params.since = Some(since);
        params.before = Some(before);

        let mut filter = doc! { "tenant_id": "tenant-1", "resource_type": "Observation" };
        apply_history_params_filter(&mut filter, &params);
        let or_branches = type_history_cursor_or(&params).expect("expected a cursor predicate");
        filter.insert("$or", or_branches);

        // Both the range (under "last_updated") and the cursor predicate
        // (under the distinct top-level "$or" key) are present — they AND
        // together implicitly rather than colliding on the same key.
        let range = filter
            .get_document("last_updated")
            .expect("expected the since/before range to remain under last_updated");
        assert_eq!(range.get("$gte"), Some(&Bson::from(chrono_to_bson(since))));
        assert_eq!(range.get("$lt"), Some(&Bson::from(chrono_to_bson(before))));
        assert!(filter.contains_key("$or"));
        // include_deleted defaults to false, so the filter also carries it.
        assert_eq!(filter.get_bool("is_deleted").ok(), Some(false));
    }

    #[test]
    fn history_fetch_limit_is_count_plus_one_and_never_zero() {
        assert_eq!(history_fetch_limit(10), 11);
        assert_eq!(history_fetch_limit(0), 1);
        assert_eq!(history_fetch_limit(99), 100);
    }

    #[test]
    fn sorts_match_the_serving_index_key_order() {
        // idx_history_type_updated = {tenant_id, resource_type, last_updated: -1, id: -1}
        assert_eq!(
            type_history_sort(),
            doc! { "last_updated": -1_i32, "id": -1_i32 }
        );
        // idx_history_system_updated = {tenant_id, last_updated: -1, resource_type: -1, id: -1}
        assert_eq!(
            system_history_sort(),
            doc! { "last_updated": -1_i32, "resource_type": -1_i32, "id": -1_i32 }
        );
    }

    // --- #2375: instance history pages ---

    fn ids(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    fn history_row_at(version_id: &str, last_updated: &str) -> ParsedHistoryRow {
        ParsedHistoryRow {
            resource_type: "Patient".to_string(),
            id: "p1".to_string(),
            version_id: version_id.to_string(),
            content: serde_json::json!({}),
            last_updated: DateTime::parse_from_rfc3339(last_updated)
                .unwrap()
                .with_timezone(&Utc),
            is_deleted: false,
            deleted_at: None,
            fhir_version: FhirVersion::default_enabled(),
        }
    }

    #[test]
    fn instance_history_candidates_follow_the_total_order_and_the_cursor() {
        let stored = ids(&["9", "10", "1", "100", "x", "2", "07", "7", "9", "-3"]);
        let versions = |candidates: &[(i64, String)]| -> Vec<String> {
            candidates.iter().map(|(_, v)| v.clone()).collect()
        };

        let all = instance_history_candidates(stored.clone(), None);
        assert_eq!(
            versions(&all),
            ["100", "10", "9", "7", "07", "2", "1", "x", "-3"],
            "number descending, ties by id descending, duplicates removed"
        );
        assert_eq!(
            all.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
            [100, 10, 9, 7, 7, 2, 1, 0, -3]
        );

        // The cursor keeps the versions strictly below its key (number, id).
        let below =
            |cursor: &str| versions(&instance_history_candidates(stored.clone(), Some(cursor)));
        assert_eq!(
            below("10"),
            ["9", "7", "07", "2", "1", "x", "-3"],
            "a numeric cursor"
        );
        assert_eq!(
            below("7"),
            ["07", "2", "1", "x", "-3"],
            "the sibling with the same number is kept"
        );
        assert_eq!(below("07"), ["2", "1", "x", "-3"]);
        assert_eq!(below("x"), ["-3"], "a non-numeric cursor is a position");
        assert_eq!(below("0"), ["-3"]);
        assert_eq!(
            below("y"),
            ["x", "-3"],
            "an id that is not stored is a position too"
        );
        assert!(below("-3").is_empty());
    }

    #[test]
    fn instance_history_batch_end_never_splits_equal_numbers() {
        let candidates = vec![
            (5, "5".to_string()),
            (0, "a".to_string()),
            (0, "b".to_string()),
            (0, "c".to_string()),
            (-1, "-1".to_string()),
        ];
        assert_eq!(instance_history_batch_end(&candidates, 0, 1), 1);
        // The run of three zeros is taken whole.
        assert_eq!(instance_history_batch_end(&candidates, 0, 2), 4);
        assert_eq!(instance_history_batch_end(&candidates, 1, 1), 4);
        assert_eq!(instance_history_batch_end(&candidates, 0, 10), 5);
        assert_eq!(instance_history_batch_end(&candidates, 4, 1), 5);
        // A length of 0 still advances.
        assert_eq!(instance_history_batch_end(&candidates, 0, 0), 1);
    }

    #[test]
    fn next_instance_history_batch_grows_by_match_rate_and_doubles_on_no_match() {
        // One short of a page after a nearly full batch: a couple more candidates.
        assert_eq!(next_instance_history_batch(1, 51, 50), 2);
        // Nothing matched: double.
        assert_eq!(next_instance_history_batch(51, 51, 0), 102);
        // Capped.
        assert_eq!(next_instance_history_batch(10, 600, 0), 1_024);
        assert_eq!(next_instance_history_batch(2_000, 10, 10), 1_024);
        // By the match rate: half matched, so twice what is needed.
        assert_eq!(next_instance_history_batch(5, 8, 4), 10);
        // Never 0.
        assert_eq!(next_instance_history_batch(0, 0, 0), 1);
    }

    #[test]
    fn instance_history_batch_filter_names_the_batch_and_the_history_filters() {
        let identity = doc! { "tenant_id": "t1", "resource_type": "Patient", "id": "p1" };
        let batch = vec![
            (10, "10".to_string()),
            (9, "9".to_string()),
            (8, "8".to_string()),
        ];

        let since = DateTime::parse_from_rfc3339("2024-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let before = DateTime::parse_from_rfc3339("2024-06-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let params = HistoryParams::new().since(since).before(before);
        let filter = instance_history_batch_filter(&identity, &batch, &params);
        assert_eq!(
            filter.keys().map(String::as_str).collect::<Vec<_>>(),
            [
                "tenant_id",
                "resource_type",
                "id",
                "version_id",
                "is_deleted",
                "last_updated"
            ]
        );
        assert_eq!(
            filter.get_document("version_id").unwrap(),
            &doc! { "$in": ["10", "9", "8"] }
        );
        assert_eq!(filter.get_bool("is_deleted").ok(), Some(false));
        let range = filter.get_document("last_updated").unwrap();
        assert_eq!(range.get("$gte"), Some(&Bson::from(chrono_to_bson(since))));
        assert_eq!(range.get("$lt"), Some(&Bson::from(chrono_to_bson(before))));

        // Deleted versions included and no window: only the identity and the batch.
        let params = HistoryParams::new().include_deleted(true);
        let filter = instance_history_batch_filter(&identity, &batch, &params);
        assert_eq!(
            filter.keys().map(String::as_str).collect::<Vec<_>>(),
            ["tenant_id", "resource_type", "id", "version_id"]
        );
        // The identity document is not changed.
        assert_eq!(identity.len(), 3);
    }

    #[test]
    fn instance_history_version_projection_names_only_version_id() {
        // idx_history_identity = {tenant_id, resource_type, id, version_id}: the
        // read names only its last field and drops `_id`. This pins the
        // projection only. Coverage itself (0 documents, no FETCH stage) is
        // checked by `instance_history_page_examines_about_one_page_of_documents`
        // and by the `history_index_plans` probe.
        assert_eq!(
            instance_history_version_projection(),
            doc! { "_id": 0, "version_id": 1 }
        );
    }

    #[test]
    fn sort_instance_history_rows_breaks_number_ties_by_version_id() {
        // '7' and '07' are both 7, and '07' is the newer: the id decides, not the
        // timestamp ('7' first). 'c' and 'a' are both 0 and 'a' is the newest:
        // 'c' first. '8' is above both groups.
        let mut rows = vec![
            history_row_at("7", "2024-01-01T00:00:01Z"),
            history_row_at("07", "2024-01-01T00:00:02Z"),
            history_row_at("8", "2024-01-01T00:00:00Z"),
            history_row_at("c", "2024-01-01T00:00:03Z"),
            history_row_at("a", "2024-01-01T00:00:05Z"),
        ];
        sort_instance_history_rows(&mut rows);
        assert_eq!(
            rows.iter()
                .map(|row| row.version_id.as_str())
                .collect::<Vec<_>>(),
            ["8", "7", "07", "c", "a"]
        );
    }

    #[test]
    fn instance_history_cursor_version_reads_one_string_of_this_instance() {
        // No cursor, and offset pagination: the first page.
        assert_eq!(
            instance_history_cursor_version(&HistoryParams::default(), "p1").unwrap(),
            None
        );
        let offset = HistoryParams {
            pagination: Pagination::offset(5),
            ..HistoryParams::default()
        };
        assert_eq!(
            instance_history_cursor_version(&offset, "p1").unwrap(),
            None
        );

        // One string of this instance is a position, whatever the string.
        for version in ["7", "07", "c", ""] {
            let params = cursor_params(vec![CursorValue::String(version.to_string())], "p1");
            assert_eq!(
                instance_history_cursor_version(&params, "p1").unwrap(),
                Some(version),
                "cursor {version:?}"
            );
        }

        // The direction is not read.
        let previous = HistoryParams {
            pagination: Pagination::with_cursor(
                10,
                PageCursor::previous(vec![CursorValue::String("7".to_string())], "p1").encode(),
            ),
            ..HistoryParams::default()
        };
        assert_eq!(
            instance_history_cursor_version(&previous, "p1").unwrap(),
            Some("7")
        );
    }

    #[test]
    fn instance_history_cursor_version_refuses_other_shapes_and_instances() {
        let string = |version: &str| CursorValue::String(version.to_string());
        let cases: Vec<(&str, Vec<CursorValue>, &str)> = vec![
            ("empty", vec![], "p1"),
            ("Number", vec![CursorValue::Number(7)], "p1"),
            ("Decimal", vec![CursorValue::Decimal(7.0)], "p1"),
            ("Null", vec![CursorValue::Null], "p1"),
            ("Boolean", vec![CursorValue::Boolean(true)], "p1"),
            ("two values", vec![string("7"), string("6")], "p1"),
            ("another instance", vec![string("7")], "p2"),
        ];
        for (label, values, resource_id) in cases {
            // The cursor is set directly, not through `Pagination::with_cursor`:
            // with serde_json's `arbitrary_precision` (on in this build) an encoded
            // `Decimal` does not decode, and an undecodable cursor is no cursor.
            let params = HistoryParams {
                pagination: Pagination {
                    count: 10,
                    mode: crate::types::PaginationMode::Cursor(Some(PageCursor::new(
                        values.clone(),
                        resource_id,
                    ))),
                },
                ..HistoryParams::default()
            };
            match instance_history_cursor_version(&params, "p1") {
                Err(StorageError::Search(SearchError::InvalidCursor { cursor })) => {
                    assert_eq!(
                        cursor,
                        PageCursor::new(values, resource_id).encode(),
                        "{label}: the error carries the encoded cursor"
                    );
                }
                other => panic!("{label}: expected InvalidCursor, got {other:?}"),
            }
        }
    }
}

#[cfg(test)]
mod reindex_walk_tests {
    //! Docker-free unit tests for #1403's id-order `$reindex` walk: the
    //! cursor grammar, the pure floor/ceiling/round-decision rules, the
    //! filter builders, and the round-page dedupe. The walk itself
    //! (`fetch_resources_page`) is covered by the MongoDB integration suite
    //! in `tests/mongodb/reindex_id_walk.rs`, since it needs a live server.

    use super::*;

    fn ts(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    // --- Cursor grammar ---

    #[test]
    fn cursor_round_trips_every_state() {
        let id_cursor = ReindexWalkCursor::Id {
            floor: ts("2026-01-01T00:00:00.123Z"),
            after_id: "A-1.b".to_string(),
        };
        assert_eq!(
            ReindexWalkCursor::parse(&id_cursor.encode()).unwrap(),
            id_cursor
        );

        for round in [1u8, REINDEX_CATCH_UP_MAX_ROUNDS] {
            for walked in [0u64, u64::MAX] {
                let round_cursor = ReindexWalkCursor::Round {
                    round,
                    floor: ts("2026-01-01T00:00:00.000Z"),
                    ceiling: ts("2026-01-01T00:02:00.000Z"),
                    walked,
                    after_last_updated: ts("2026-01-01T00:01:00.500Z"),
                    after_id: "obs-017".to_string(),
                };
                assert_eq!(
                    ReindexWalkCursor::parse(&round_cursor.encode()).unwrap(),
                    round_cursor
                );
            }
        }
    }

    #[test]
    fn cursor_id_is_the_verbatim_remainder() {
        let id_cursor = ReindexWalkCursor::Id {
            floor: ts("2026-01-01T00:00:00.000Z"),
            after_id: "a|b".to_string(),
        };
        assert_eq!(
            ReindexWalkCursor::parse(&id_cursor.encode()).unwrap(),
            id_cursor
        );

        let round_cursor = ReindexWalkCursor::Round {
            round: 1,
            floor: ts("2026-01-01T00:00:00.000Z"),
            ceiling: ts("2026-01-01T00:02:00.000Z"),
            walked: 3,
            after_last_updated: ts("2026-01-01T00:01:00.000Z"),
            after_id: "a|b".to_string(),
        };
        assert_eq!(
            ReindexWalkCursor::parse(&round_cursor.encode()).unwrap(),
            round_cursor
        );
    }

    #[test]
    fn cursor_rejects_foreign_and_malformed_tokens() {
        let instant = "2026-01-01T00:00:00.000Z";
        let ceiling = "2026-01-01T00:02:00.000Z";
        let bad: Vec<String> = vec![
            "".to_string(),
            "2026-09-19T04:43:29.668+00:00|e357ce58-f379-216d-a369-99da40ff76ae".to_string(),
            format!("v1|i|{instant}|a"),
            format!("v3|i|{instant}|a"),
            format!("v2|x|{instant}|a"),
            format!("v2|s|1|{instant}"),
            format!("v2|i|{instant}|"),
            "v2|i|not-a-time|a".to_string(),
            // round 0 (below the 1..=MAX range)
            format!("v2|c|0|{instant}|{ceiling}|0|{instant}|a"),
            // round MAX + 1 (above the range)
            format!(
                "v2|c|{}|{instant}|{ceiling}|0|{instant}|a",
                REINDEX_CATCH_UP_MAX_ROUNDS + 1
            ),
            // five fields instead of six (missing after_lu)
            format!("v2|c|1|{instant}|{ceiling}|0|a"),
            // walked = -1
            format!("v2|c|1|{instant}|{ceiling}|-1|{instant}|a"),
            // floor == ceiling
            format!("v2|c|1|{instant}|{instant}|0|{instant}|a"),
            // after_lu < floor
            format!("v2|c|1|{instant}|{ceiling}|0|2025-12-31T23:59:59.000Z|a"),
            // after_lu == ceiling
            format!("v2|c|1|{instant}|{ceiling}|0|{ceiling}|a"),
        ];
        for cursor in bad {
            match ReindexWalkCursor::parse(&cursor) {
                Err(StorageError::Search(SearchError::InvalidCursor { .. })) => {}
                other => panic!("expected InvalidCursor for {cursor:?}, got {other:?}"),
            }
        }
    }

    // --- Floor / ceiling / margin / round decision ---

    #[test]
    fn floor_is_newest_plus_one_ms_for_old_data() {
        let t0 = ts("2026-01-01T01:00:00.000Z");
        let newest = ts("2026-01-01T00:00:00.000Z"); // far older than t0 - margin
        let margin = chrono::Duration::seconds(120);
        assert_eq!(
            reindex_catch_up_floor(t0, Some(newest), margin),
            newest + chrono::Duration::milliseconds(1)
        );
    }

    #[test]
    fn floor_is_t0_minus_margin_for_fresh_data() {
        let t0 = ts("2026-01-01T01:00:00.000Z");
        let newest = t0 - chrono::Duration::seconds(1); // inside the margin
        let margin = chrono::Duration::seconds(120);
        assert_eq!(
            reindex_catch_up_floor(t0, Some(newest), margin),
            t0 - margin
        );
    }

    #[test]
    fn floor_without_live_resources_is_t0_minus_margin() {
        let t0 = ts("2026-01-01T01:00:00.000Z");
        let margin = chrono::Duration::seconds(120);
        assert_eq!(reindex_catch_up_floor(t0, None, margin), t0 - margin);
    }

    #[test]
    fn floor_truncates_to_milliseconds() {
        let t0 = Utc::now(); // sub-millisecond precision on most platforms
        let margin = chrono::Duration::seconds(120);
        let floor = reindex_catch_up_floor(t0, None, margin);
        assert_eq!(floor.timestamp_subsec_nanos() % 1_000_000, 0);
    }

    #[test]
    fn ceiling_is_now_plus_margin_for_past_stamps() {
        let now = ts("2026-01-01T01:00:00.000Z");
        let margin = chrono::Duration::seconds(120);
        assert_eq!(
            reindex_catch_up_ceiling(now, Some(now - chrono::Duration::seconds(1)), margin),
            now + margin
        );
        assert_eq!(reindex_catch_up_ceiling(now, None, margin), now + margin);
    }

    #[test]
    fn ceiling_passes_a_future_stamp() {
        let now = ts("2026-01-01T01:00:00.000Z");
        let margin = chrono::Duration::seconds(120);
        let newest = now + margin + chrono::Duration::seconds(5);
        assert_eq!(
            reindex_catch_up_ceiling(now, Some(newest), margin),
            newest + chrono::Duration::milliseconds(1)
        );
    }

    #[test]
    fn time_floor_covers_whole_type_only_when_no_live_row_predates_it() {
        let floor = ts("2026-01-01T00:00:00.000Z");
        let ms = chrono::Duration::milliseconds(1);
        assert!(reindex_time_floor_covers_whole_type(None, floor));
        assert!(reindex_time_floor_covers_whole_type(Some(floor), floor));
        assert!(reindex_time_floor_covers_whole_type(
            Some(floor + ms),
            floor
        ));
        assert!(!reindex_time_floor_covers_whole_type(
            Some(floor - ms),
            floor
        ));
    }

    #[test]
    fn settle_wait_starts_at_once_when_the_newest_write_left_the_margin() {
        let now = ts("2026-01-01T01:00:00.000Z");
        let margin = chrono::Duration::seconds(120);
        assert_eq!(reindex_settle_wait(None, now, margin), SettleWait::None);
        assert_eq!(
            reindex_settle_wait(Some(now - margin), now, margin),
            SettleWait::None
        );
        assert_eq!(
            reindex_settle_wait(Some(now - margin - chrono::Duration::hours(1)), now, margin),
            SettleWait::None
        );
    }

    #[test]
    fn settle_wait_sleeps_out_the_rest_of_the_margin_once_writes_stopped() {
        let now = ts("2026-01-01T01:00:00.000Z");
        let margin = chrono::Duration::seconds(120);
        // Written 92 s ago: 28 s of the margin left, plus the extra millisecond.
        assert_eq!(
            reindex_settle_wait(Some(now - chrono::Duration::seconds(92)), now, margin),
            SettleWait::Wait(std::time::Duration::from_millis(28_001))
        );
        // The longest wait is 30 s: 91 s old leaves 29.001 s, 90 s old leaves
        // 30.001 s and keeps the time walk.
        assert_eq!(
            reindex_settle_wait(Some(now - chrono::Duration::seconds(91)), now, margin),
            SettleWait::Wait(std::time::Duration::from_millis(29_001))
        );
        assert_eq!(
            reindex_settle_wait(Some(now - chrono::Duration::seconds(90)), now, margin),
            SettleWait::Active
        );
        // Quiet for exactly the threshold, but the wait would be 110 s.
        assert_eq!(
            reindex_settle_wait(Some(now - REINDEX_SETTLE_QUIET), now, margin),
            SettleWait::Active
        );
    }

    #[test]
    fn settle_wait_keeps_the_time_walk_while_writes_are_landing() {
        let now = ts("2026-01-01T01:00:00.000Z");
        let margin = chrono::Duration::seconds(120);
        assert_eq!(
            reindex_settle_wait(Some(now - chrono::Duration::seconds(3)), now, margin),
            SettleWait::Active
        );
        assert_eq!(
            reindex_settle_wait(Some(now), now, margin),
            SettleWait::Active
        );
        // Stamped ahead of this host's clock.
        assert_eq!(
            reindex_settle_wait(Some(now + chrono::Duration::seconds(5)), now, margin),
            SettleWait::Active
        );
        // A margin shorter than twice the quiet period halves the threshold.
        let short = chrono::Duration::seconds(8);
        assert_eq!(
            reindex_settle_wait(Some(now - chrono::Duration::seconds(3)), now, short),
            SettleWait::Active
        );
        assert_eq!(
            reindex_settle_wait(Some(now - chrono::Duration::seconds(5)), now, short),
            SettleWait::Wait(std::time::Duration::from_millis(3_001))
        );
        assert_eq!(
            reindex_settle_wait(
                Some(now - chrono::Duration::seconds(3)),
                now,
                chrono::Duration::seconds(5)
            ),
            SettleWait::Wait(std::time::Duration::from_millis(2_001))
        );
    }

    #[test]
    fn round_start_decision_round_one_always_runs() {
        let floor = ts("2026-01-01T00:00:00.000Z");
        let margin = chrono::Duration::seconds(120);
        assert_eq!(
            reindex_round_start_decision(1, floor, floor - chrono::Duration::hours(1), margin),
            RoundStartDecision::Run
        );
        assert_eq!(
            reindex_round_start_decision(1, floor, floor + chrono::Duration::hours(1), margin),
            RoundStartDecision::Run
        );
    }

    #[test]
    fn round_start_decision_round_two_completes_or_runs_at_the_half_margin_boundary() {
        let floor = ts("2026-01-01T00:02:00.000Z");
        let margin = chrono::Duration::seconds(120);
        let boundary = floor - margin / 2;
        assert_eq!(
            reindex_round_start_decision(2, floor, boundary, margin),
            RoundStartDecision::Run
        );
        assert_eq!(
            reindex_round_start_decision(
                2,
                floor,
                boundary - chrono::Duration::milliseconds(1),
                margin
            ),
            RoundStartDecision::Complete
        );
    }

    #[test]
    fn round_start_decision_caps_or_completes_past_the_round_limit() {
        let floor = ts("2026-01-01T00:02:00.000Z");
        let margin = chrono::Duration::seconds(120);
        let boundary = floor - margin / 2;
        let round = REINDEX_CATCH_UP_MAX_ROUNDS + 1;
        assert_eq!(
            reindex_round_start_decision(round, floor, boundary, margin),
            RoundStartDecision::CapReached
        );
        assert_eq!(
            reindex_round_start_decision(
                round,
                floor,
                boundary - chrono::Duration::milliseconds(1),
                margin
            ),
            RoundStartDecision::Complete
        );
    }

    #[test]
    fn margin_is_clamped() {
        assert_eq!(reindex_catch_up_margin(0), chrono::Duration::seconds(1));
        assert_eq!(
            reindex_catch_up_margin(120_000),
            chrono::Duration::seconds(120)
        );
        assert_eq!(
            reindex_catch_up_margin(u64::MAX),
            chrono::Duration::hours(24)
        );
    }

    // --- Filter shapes ---

    #[test]
    fn id_page_filter_shape() {
        let floor = ts("2026-01-01T00:00:00.000Z");
        let first = reindex_id_page_filter("t1", "Observation", floor, None, None);
        assert!(!first.contains_key("id"));
        // Tenant/type scope: a regression here (e.g. PR2a/PR2b's
        // `reindex_find_page` refactor dropping a clause) would let the walk
        // read another tenant's or resource type's rows undetected by any
        // Docker-gated test (#1403 review finding).
        assert_eq!(first.get_str("tenant_id"), Ok("t1"));
        assert_eq!(first.get_str("resource_type"), Ok("Observation"));
        assert_eq!(first.get_bool("is_deleted"), Ok(false));
        assert_eq!(
            first.get_document("last_updated").unwrap().get("$lt"),
            Some(&Bson::from(chrono_to_bson(floor)))
        );

        let later = reindex_id_page_filter("t1", "Observation", floor, Some("obs-010"), None);
        assert_eq!(later.get_str("tenant_id"), Ok("t1"));
        assert_eq!(later.get_str("resource_type"), Ok("Observation"));
        assert_eq!(later.get_bool("is_deleted"), Ok(false));
        assert_eq!(
            later.get_document("last_updated").unwrap().get("$lt"),
            Some(&Bson::from(chrono_to_bson(floor)))
        );
        assert_eq!(
            later.get_document("id").unwrap().get_str("$gt"),
            Ok("obs-010")
        );
    }

    #[test]
    fn catch_up_filter_shape() {
        let floor = ts("2026-01-01T00:00:00.000Z");
        let ceiling = ts("2026-01-01T00:02:00.000Z");
        let first = reindex_catch_up_page_filter("t1", "Observation", floor, ceiling, None, None);
        assert!(!first.contains_key("$or"));
        // Tenant/type scope and the deleted-row exclusion: nothing else would
        // catch either clause silently dropping from the catch-up filter
        // (#1403 review finding) — the integration tests can't distinguish a
        // scoped catch-up round from an unscoped one that happens to see the
        // same rows.
        assert_eq!(first.get_str("tenant_id"), Ok("t1"));
        assert_eq!(first.get_str("resource_type"), Ok("Observation"));
        assert_eq!(first.get_bool("is_deleted"), Ok(false));
        let range = first.get_document("last_updated").unwrap();
        assert_eq!(range.get("$gte"), Some(&Bson::from(chrono_to_bson(floor))));
        assert_eq!(range.get("$lt"), Some(&Bson::from(chrono_to_bson(ceiling))));

        let after_lu = ts("2026-01-01T00:01:00.000Z");
        let continuation = reindex_catch_up_page_filter(
            "t1",
            "Observation",
            floor,
            ceiling,
            Some((after_lu, "obs-020")),
            None,
        );
        assert_eq!(continuation.get_str("tenant_id"), Ok("t1"));
        assert_eq!(continuation.get_str("resource_type"), Ok("Observation"));
        assert_eq!(continuation.get_bool("is_deleted"), Ok(false));
        assert!(!continuation.contains_key("last_updated"));
        let or = continuation.get_array("$or").unwrap();
        assert_eq!(or.len(), 2);
        let first_arm_doc = or[0].as_document().unwrap();
        assert_eq!(
            first_arm_doc.len(),
            1,
            "arm 0 must hold only `last_updated`: {first_arm_doc:?}"
        );
        let first_arm = first_arm_doc.get_document("last_updated").unwrap();
        assert_eq!(
            first_arm.get("$gt"),
            Some(&Bson::from(chrono_to_bson(after_lu)))
        );
        assert_eq!(
            first_arm.get("$lt"),
            Some(&Bson::from(chrono_to_bson(ceiling)))
        );
        let second_arm = or[1].as_document().unwrap();
        assert_eq!(
            second_arm.len(),
            2,
            "arm 1 must hold exactly `last_updated` and `id`: {second_arm:?}"
        );
        assert_eq!(
            second_arm.get("last_updated"),
            Some(&Bson::from(chrono_to_bson(after_lu)))
        );
        assert_eq!(
            second_arm.get_document("id").unwrap().get_str("$gt"),
            Ok("obs-020")
        );
    }

    #[test]
    fn ranged_filters_bound_the_id_keyset_and_the_catch_up_round() {
        let floor = ts("2026-01-01T00:00:00.000Z");
        let ceiling = ts("2026-01-01T00:02:00.000Z");
        let range = ReindexIdRange {
            start: Some("4".to_string()),
            end: Some("8".to_string()),
        };

        let first = reindex_id_page_filter("t1", "Observation", floor, None, Some(&range));
        let id = first.get_document("id").unwrap();
        assert_eq!(id.get_str("$gte"), Ok("4"));
        assert_eq!(id.get_str("$lt"), Ok("8"));
        assert!(!id.contains_key("$gt"));

        let later = reindex_id_page_filter("t1", "Observation", floor, Some("5"), Some(&range));
        let id = later.get_document("id").unwrap();
        assert_eq!(id.get_str("$gt"), Ok("5"));
        assert_eq!(id.get_str("$gte"), Ok("4"));
        assert_eq!(id.get_str("$lt"), Ok("8"));

        let open_end = ReindexIdRange {
            start: Some("c".to_string()),
            end: None,
        };
        let round = reindex_catch_up_page_filter(
            "t1",
            "Observation",
            floor,
            ceiling,
            Some((floor, "d")),
            Some(&open_end),
        );
        let id = round.get_document("id").unwrap();
        assert_eq!(id.get_str("$gte"), Ok("c"));
        assert!(!id.contains_key("$lt"));
        assert_eq!(round.get_array("$or").unwrap().len(), 2);

        let unranged =
            reindex_catch_up_page_filter("t1", "Observation", floor, ceiling, None, None);
        assert!(!unranged.contains_key("id"));
    }

    // --- Dedupe ---

    #[test]
    fn dedupe_keeps_the_last_occurrence_in_scan_order() {
        let docs = vec![
            doc! { "id": "a", "v": 1 },
            doc! { "note": "no id" },
            doc! { "id": "b", "v": 1 },
            doc! { "id": "a", "v": 2 },
        ];
        let deduped = dedupe_reindex_page_keep_last(docs);
        assert_eq!(deduped.len(), 3);
        assert!(!deduped[0].contains_key("id")); // "no id" doc kept in place
        assert_eq!(deduped[0].get_str("note"), Ok("no id"));
        assert_eq!(deduped[1].get_str("id"), Ok("b"));
        assert_eq!(deduped[2].get_str("id"), Ok("a"));
        assert_eq!(deduped[2].get_i32("v"), Ok(2));
    }
}

#[cfg(test)]
mod reindex_page_cap_tests {
    use super::*;

    #[test]
    fn admits_the_first_row_whatever_its_size() {
        assert!(reindex_page_admits(0, 0, 10_000, 1));
    }

    #[test]
    fn admits_up_to_and_including_the_cap() {
        assert!(reindex_page_admits(1, 100, 50, 150));
        assert!(!reindex_page_admits(1, 100, 50, 149));
    }

    #[test]
    fn zero_cap_admits_everything() {
        assert!(reindex_page_admits(7, u64::MAX, u64::MAX, 0));
    }

    #[test]
    fn saturating_sum_does_not_overflow() {
        assert!(reindex_page_admits(1, u64::MAX - 1, 10, u64::MAX));
    }
}

#[cfg(test)]
mod reindex_prefetch_tests {
    use super::*;
    use crate::backends::mongodb::MongoBackendConfig;
    use crate::search::reindex::ReindexSource;
    use crate::tenant::{TenantId, TenantPermissions};

    /// A config that can never reach a real server. `MongoBackendConfig::default()`'s
    /// connection string is `mongodb://localhost:27017`, which is a long-lived
    /// corpus container that must never be touched by a unit test — so every
    /// backend built in this module uses this instead, even where the code
    /// path never actually calls the database today, in case a future change
    /// moves a database call earlier (#1403).
    fn unreachable_config() -> MongoBackendConfig {
        MongoBackendConfig {
            connection_string: "mongodb://127.0.0.1:1".to_string(),
            server_selection_timeout_ms: Some(500),
            ..Default::default()
        }
    }

    fn id_cursor() -> String {
        ReindexWalkCursor::Id {
            floor: chrono::Utc::now(),
            after_id: "p1".to_string(),
        }
        .encode()
    }

    fn round_cursor() -> String {
        let t = chrono::Utc::now();
        ReindexWalkCursor::Round {
            round: 1,
            floor: t,
            ceiling: t + chrono::Duration::seconds(1),
            walked: 0,
            after_last_updated: t,
            after_id: "p1".to_string(),
        }
        .encode()
    }

    #[test]
    fn an_id_range_view_prefetches_as_the_backend_does() {
        let backend =
            std::sync::Arc::new(MongoBackend::new(unreachable_config()).expect("lazy client"));
        let ranged = backend
            .with_id_range(ReindexIdRange {
                start: Some("4".to_string()),
                end: None,
            })
            .expect("MongoDB supports id ranges");
        assert!(ranged.may_prefetch_page(&id_cursor()));
        assert!(!ranged.may_prefetch_page(&round_cursor()));
        assert!(!ranged.may_prefetch_page("garbage"));
    }

    #[test]
    fn may_prefetch_page_accepts_only_id_cursors() {
        assert!(matches!(
            ReindexWalkCursor::parse(&round_cursor()),
            Ok(ReindexWalkCursor::Round { .. })
        ));
        let backend = MongoBackend::new(unreachable_config()).expect("lazy client");
        assert!(backend.may_prefetch_page(&id_cursor()));
        assert!(!backend.may_prefetch_page(&round_cursor()));
        assert!(!backend.may_prefetch_page("garbage"));

        let no_prefetch = MongoBackend::new(MongoBackendConfig {
            reindex_prefetch: false,
            ..unreachable_config()
        })
        .expect("lazy client");
        assert!(!no_prefetch.may_prefetch_page(&id_cursor()));

        // A composite deployment (search offloaded to Elasticsearch) prefetches
        // too: the id-phase read touches only `resources`, which the
        // Elasticsearch writer never does (#1250).
        let offloaded = MongoBackend::new(MongoBackendConfig {
            search_offloaded: true,
            ..unreachable_config()
        })
        .expect("lazy client");
        assert!(offloaded.may_prefetch_page(&id_cursor()));
        assert!(!offloaded.may_prefetch_page(&round_cursor()));
    }

    #[tokio::test]
    async fn fetch_ahead_declines_round_and_malformed_cursors() {
        // Both cases return before any database call: the Round cursor parses
        // but does not match `Id`, and the malformed cursor fails to parse,
        // before `get_database` is ever reached, so `unreachable_config`'s
        // bogus connection string is exercised only as a defensive
        // belt-and-suspenders, not because either case connects.
        assert!(matches!(
            ReindexWalkCursor::parse(&round_cursor()),
            Ok(ReindexWalkCursor::Round { .. })
        ));
        let backend = MongoBackend::new(unreachable_config()).expect("lazy client");
        let tenant = TenantContext::new(
            TenantId::new("prefetch-test-tenant"),
            TenantPermissions::full_access(),
        );

        let result = backend
            .fetch_resources_page_ahead(&tenant, "Patient", &round_cursor(), 10, 0)
            .await
            .expect("no database error");
        assert!(
            result.is_none(),
            "a Round cursor must never be fetched ahead"
        );

        let result = backend
            .fetch_resources_page_ahead(&tenant, "Patient", "garbage", 10, 0)
            .await
            .expect("no database error");
        assert!(
            result.is_none(),
            "a cursor that fails to parse must never be fetched ahead"
        );
    }
}

/// #2302, #2301: [`read_driver_error`] answers a server state-change or retryable-read code as
/// `Unavailable` (503) and logs the driver error, and keeps answering every other driver error as
/// before. The codes are the ones in [`TRANSIENT_READ_SERVER_CODES`]; these pin the table without
/// a server.
#[cfg(test)]
mod read_driver_error_tests {
    use super::*;
    use crate::backends::mongodb::retry::TRANSIENT_READ_SERVER_CODES;

    /// The server's message, which the client must never see.
    const DRIVER_DETAIL: &str = "node is not in primary or recovering state";

    /// What the client sees for a transient read failure.
    const UNAVAILABLE: &str =
        "Failed to read resource: the database is temporarily unavailable; retry the request";

    /// A driver error for a server-side command failure with `code`, as the driver builds it
    /// from an error reply.
    fn command_error(code: i32, code_name: &str) -> MongoError {
        let command: mongodb::error::CommandError = bson::from_document(doc! {
            "code": code,
            "codeName": code_name,
            "errmsg": DRIVER_DETAIL,
        })
        .expect("a CommandError deserializes from a server error reply");
        MongoError::from(MongoErrorKind::Command(command))
    }

    #[test]
    #[tracing_test::traced_test]
    fn a_state_change_or_retryable_read_code_is_unavailable_and_the_driver_error_is_logged() {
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
            let err = read_driver_error("Failed to read resource", command_error(code, name));
            let StorageError::Backend(BackendError::Unavailable {
                backend_name,
                message,
            }) = err
            else {
                panic!("code {code} ({name}) should be Unavailable, got {err:?}");
            };
            assert_eq!(backend_name, "mongodb", "code {code} ({name})");
            assert_eq!(message, UNAVAILABLE, "code {code} ({name})");
            assert!(!message.contains(DRIVER_DETAIL), "code {code} ({name})");
            assert!(!message.contains("Kind:"), "code {code} ({name})");
            assert!(
                logs_contain(name),
                "code {code} ({name}): the warn log must carry the driver error"
            );
        }

        // One shared `warn` line per code (#2325). The closure returns `Err`
        // instead of asserting: it runs under the global buffer lock, and a
        // panic there would poison it for every other traced test in the binary.
        logs_assert(|lines: &[&str]| {
            let found: Vec<&&str> = lines
                .iter()
                .filter(|line| line.contains("MongoDB is temporarily unavailable"))
                .collect();
            if found.len() != 13 {
                return Err(format!(
                    "expected 13 log lines, got {}: {found:?}",
                    found.len()
                ));
            }
            if let Some(line) = found
                .iter()
                .find(|l| !l.contains("WARN") || !l.contains("Failed to read resource"))
            {
                return Err(format!("the line is not a WARN with its context: {line}"));
            }
            Ok(())
        });
        assert!(logs_contain("error_code=10107"));
        assert!(logs_contain(DRIVER_DETAIL));
    }

    #[test]
    fn a_deadline_stays_a_timeout_and_other_codes_stay_internal_with_their_driver_error() {
        for (code, name) in [(50, "MaxTimeMSExpired"), (262, "ExceededTimeLimit")] {
            let err = read_driver_error("Failed to read resource", command_error(code, name));
            assert!(
                matches!(err, StorageError::Backend(BackendError::Timeout { .. })),
                "code {code} ({name}) should be Timeout, got {err:?}"
            );
        }

        for (code, name) in [
            (2, "BadValue"),
            (8, "UnknownError"),
            (13, "Unauthorized"),
            (251, "NoSuchTransaction"),
        ] {
            let err = read_driver_error("Failed to read resource", command_error(code, name));
            let StorageError::Backend(BackendError::Internal {
                message,
                source: Some(_),
                ..
            }) = &err
            else {
                panic!("code {code} ({name}) should be Internal with a source, got {err:?}");
            };
            assert!(
                message.starts_with("Failed to read resource: "),
                "code {code} ({name}): {message}"
            );
            assert!(message.contains(name), "code {code} ({name}): {message}");
            assert_eq!(
                kept_driver_error(&err).and_then(driver_error_code),
                Some(code),
                "code {code} ({name})"
            );
        }

        let dropped = read_driver_error(
            "Failed to read resource",
            MongoError::from(std::io::Error::from(std::io::ErrorKind::ConnectionReset)),
        );
        let StorageError::Backend(BackendError::Unavailable { message, .. }) = dropped else {
            panic!("a dropped connection should be Unavailable, got {dropped:?}");
        };
        assert_eq!(message, UNAVAILABLE);

        let custom = read_driver_error("Failed to read resource", MongoError::custom("boom"));
        assert!(
            matches!(custom, StorageError::Backend(BackendError::Internal { .. })),
            "{custom:?}"
        );
    }
}

/// #1586: a bundle transaction is replayed only for an error the server
/// labelled as a transient abort, and only when the failing site kept the driver
/// error. These pin the classifier and the source-keeping constructor without a
/// server.
#[cfg(test)]
mod transient_abort_tests {
    use super::*;

    /// A driver error for a server-side command failure with `code`, as the
    /// driver builds it from an error reply.
    fn command_error(code: i32, code_name: &str) -> MongoError {
        command_error_with_message(
            code,
            code_name,
            "Failing command via 'failCommand' failpoint",
        )
    }

    /// [`command_error`] with the server's message.
    fn command_error_with_message(code: i32, code_name: &str, errmsg: &str) -> MongoError {
        let command: mongodb::error::CommandError = bson::from_document(doc! {
            "code": code,
            "codeName": code_name,
            "errmsg": errmsg,
        })
        .expect("a CommandError deserializes from a server error reply");
        MongoError::from(MongoErrorKind::Command(command))
    }

    /// The message mongod 7.0.43 puts on the labelled `WriteConflict` it sends
    /// for an eviction rollback inside a multi-document transaction (#1895).
    const EVICTION_112: &str = "Caused by :: WiredTigerRecordStore::insertRecord -31800: oldest pinned transaction ID rolled back for eviction :: Please retry your operation or multi-document transaction.";

    /// MongoDB 7.0's wording of the same rollback for a write that overflows
    /// the cache, as a lone deferred Bundle's ledger insert received it (#1975).
    const CACHE_OVERFLOW_112: &str = "Caused by :: Rollback ocurred while performing initial write to 'hfs.search_index_pending'. Reason: 'transaction rolled back because of cache overflow' :: Please retry your operation or multi-document transaction.";

    /// MongoDB 9.0.8's wording of the same cache-overflow rollback (#2605).
    const CACHE_CAPACITY_OVERFLOW_112: &str = "Caused by :: Rollback ocurred while performing initial write to 'hfs.search_index_pending'. Reason: 'Cache capacity has overflown' :: Please retry your operation or multi-document transaction.";

    /// MongoDB 9.0.8's wording of the oldest-pinned WiredTiger `-31800`
    /// eviction rollback on an index insert.
    const OLDEST_PINNED_112: &str = "Caused by :: WiredTigerIndexStandard::_insert: index: idx_history_type_updated; uri: table:index-0 -31800: Transaction has the oldest pinned transaction ID :: Please retry your operation or multi-document transaction.";

    /// A `WriteConflict` (112) the way a single write reports it: as a
    /// per-write error rather than a failed command.
    fn write_conflict_write_error(errmsg: &str) -> MongoError {
        let write: mongodb::error::WriteError = bson::from_document(doc! {
            "code": WRITE_CONFLICT_CODE,
            "codeName": "WriteConflict",
            "errmsg": errmsg,
        })
        .expect("a WriteError deserializes from a server reply");
        MongoError::from(MongoErrorKind::Write(
            mongodb::error::WriteFailure::WriteError(write),
        ))
    }

    /// The search-index insert's shape from the #1837 benchmark log: an
    /// `insert_many` whose per-document error carries `code`, as the driver
    /// builds it from a reply with `writeErrors` (no `codeName`).
    fn insert_many_write_error(code: i32) -> MongoError {
        let insert_many: mongodb::error::InsertManyError = bson::from_document(doc! {
            "writeErrors": [{
                "index": 0,
                "code": code,
                "errmsg": "WiredTigerRecordStore::insertRecord -31800: transaction is too large and will not fit in the storage engine cache",
            }],
        })
        .expect("an InsertManyError deserializes from a server reply");
        MongoError::from(MongoErrorKind::InsertMany(insert_many))
    }

    /// A `TransactionTooLargeForCache` (388) the way a single write reports it:
    /// as a per-write error rather than a failed command.
    fn too_large_write_error() -> MongoError {
        let write: mongodb::error::WriteError = bson::from_document(doc! {
            "code": TRANSACTION_TOO_LARGE_FOR_CACHE_CODE,
            "codeName": "TransactionTooLargeForCache",
            "errmsg": "WiredTigerRecordStore::insertRecord -31800: transaction is too large and will not fit in the storage engine cache",
        })
        .expect("a WriteError deserializes from a server reply");
        MongoError::from(MongoErrorKind::Write(
            mongodb::error::WriteFailure::WriteError(write),
        ))
    }

    #[test]
    fn a_write_conflict_that_kept_its_driver_error_is_a_transient_abort() {
        let err = internal_driver_error(
            "Failed to insert resource in transaction",
            command_error(WRITE_CONFLICT_CODE, "WriteConflict"),
        );
        let driver = transient_transaction_abort(&err).expect("a write conflict is transient");
        assert_eq!(driver_error_code(driver), Some(WRITE_CONFLICT_CODE));
    }

    #[test]
    fn a_driver_error_kept_by_the_search_paths_is_found_too() {
        // `or_query_error` / `From<MongoError>` classify through
        // `classify_mongodb_error`, which keeps the source for everything that
        // is not a timeout or an unreachable server.
        let err = StorageError::from(command_error(WRITE_CONFLICT_CODE, "WriteConflict"));
        assert!(transient_transaction_abort(&err).is_some());
    }

    #[test]
    fn other_driver_errors_are_not_transient_aborts() {
        // BadValue: a real failure, never replayed.
        let err = internal_driver_error("Failed to insert", command_error(2, "BadValue"));
        assert!(transient_transaction_abort(&err).is_none());
        // Not even a server error.
        let err = internal_driver_error("Failed to insert", MongoError::custom("boom"));
        assert!(transient_transaction_abort(&err).is_none());
    }

    #[test]
    fn a_flattened_error_is_invisible_to_the_classifier() {
        // The pre-#1586 spelling: same text, no source. This is why every
        // session-scoped site now uses `internal_driver_error`.
        let flattened = internal_error(format!(
            "Failed to insert resource in transaction: {}",
            command_error(WRITE_CONFLICT_CODE, "WriteConflict")
        ));
        assert!(transient_transaction_abort(&flattened).is_none());
    }

    #[test]
    fn errors_that_are_not_backend_errors_are_not_transient_aborts() {
        let err = StorageError::Resource(ResourceError::AlreadyExists {
            resource_type: "Patient".to_string(),
            id: "1".to_string(),
        });
        assert!(transient_transaction_abort(&err).is_none());
    }

    /// An `Io`-kind driver error as the session-scoped `or_query_error` sites
    /// (the composite `ifNoneExist` probes) classify it: through
    /// `classify_mongodb_error` into `BackendError::Unavailable`, which keeps no
    /// source.
    fn classified_io_error() -> StorageError {
        StorageError::from(MongoError::from(std::io::Error::from(
            std::io::ErrorKind::ConnectionReset,
        )))
    }

    #[test]
    fn a_classified_network_error_has_no_driver_error_to_find() {
        // The gap the bundle loop closes: `classify_mongodb_error` turns an
        // `Io` error into `Unavailable` and drops the driver error with its
        // labels, so the source-walking finder cannot see it.
        let err = classified_io_error();
        assert!(matches!(
            err,
            StorageError::Backend(BackendError::Unavailable { .. })
        ));
        assert!(transient_transaction_abort(&err).is_none());
    }

    #[test]
    fn the_bundle_classifier_treats_unavailable_as_a_transient_entry_abort() {
        // A transport failure inside the transaction: the driver itself
        // labels it TransientTransactionError, and the transaction is gone.
        let abort = transient_abort(&classified_io_error(), FailedAt::Entry(0))
            .expect("a network error mid-transaction is a transient abort");
        assert_eq!(abort.code, None, "a transport error carries no server code");
        assert!(!abort.eviction, "a transport error is not an eviction");
        assert!(
            abort.reason.contains("Entry processing failed"),
            "{}",
            abort.reason
        );

        // The reason is `Unavailable`'s message, which since #2303 names the
        // failure without the driver text: `classify_mongodb_error` logged it.
        assert!(
            abort
                .reason
                .contains("the database is temporarily unavailable"),
            "{}",
            abort.reason
        );
        assert!(!abort.reason.contains("Kind:"), "{}", abort.reason);

        // Whatever `classify_mongodb_error` maps to `Unavailable` reads the same
        // way: a `BackendError::Unavailable` built directly (the ServerSelection
        // and ConnectionPoolCleared kinds cannot be constructed outside the
        // driver, but they take this same arm).
        let unavailable = StorageError::Backend(BackendError::Unavailable {
            backend_name: "mongodb".to_string(),
            message: "no suitable server".to_string(),
        });
        let abort =
            transient_abort(&unavailable, FailedAt::Entry(0)).expect("Unavailable is transient");
        assert!(
            abort.reason.contains("no suitable server"),
            "{}",
            abort.reason
        );
    }

    /// #2334: a state-change code that `classify_mongodb_error` answers `Unavailable` (an
    /// `or_query_error` site, such as a session-scoped `ifNoneExist` search) is a transient entry
    /// abort, so the Bundle runs again. That is safe: an entry runs before the commit, and the
    /// attempt aborts the transaction before any replay, so none of its writes can have committed.
    /// The abort carries no server code (`code` is `None`): `mongodb_unavailable` logs the driver
    /// error, with its code, at `warn`.
    #[test]
    fn a_classified_state_change_code_is_a_transient_entry_abort() {
        /// The server's message, which the abort's reason must never carry.
        const SERVER_TEXT: &str = "node is not in primary or recovering state";

        for code in crate::backends::mongodb::retry::TRANSIENT_READ_SERVER_CODES {
            let err = StorageError::Backend(classify_mongodb_error(
                "Failed to execute MongoDB search",
                command_error_with_message(code, "Test", SERVER_TEXT),
            ));
            assert!(
                matches!(err, StorageError::Backend(BackendError::Unavailable { .. })),
                "code {code} should be Unavailable, got {err:?}"
            );
            let Some(abort) = transient_abort(&err, FailedAt::Entry(0)) else {
                panic!("code {code}: an Unavailable entry error should be a transient abort");
            };
            assert_eq!(abort.code, None, "code {code}");
            assert!(!abort.eviction, "code {code}");
            assert!(
                abort
                    .reason
                    .contains("the database is temporarily unavailable"),
                "code {code}: {}",
                abort.reason
            );
            assert!(
                !abort.reason.contains(SERVER_TEXT),
                "code {code}: the reason must not carry the driver text: {}",
                abort.reason
            );
        }
    }

    /// #2334: the other half of that safety argument. A commit that fails with a state-change
    /// code and no `TransientTransactionError` label is decided by `CommitAttempts::after_failure`
    /// from the driver error and its labels, not by `classify_mongodb_error`: it is a rollback,
    /// not a transient abort, so the Bundle is not replayed. A refactor that routed commit errors
    /// through the classifier would turn it into a replay.
    #[test]
    fn a_state_change_code_on_a_commit_is_not_a_transient_abort() {
        for code in crate::backends::mongodb::retry::TRANSIENT_READ_SERVER_CODES {
            let step = CommitAttempts::new(1).after_failure(&command_error(code, "Test"));
            match stopped_with(&step) {
                BundleAttemptError::Failed(TransactionError::RolledBack { reason }) => {
                    assert!(
                        reason.starts_with("Commit failed: "),
                        "code {code}: {reason}"
                    );
                }
                other => panic!("code {code}: expected RolledBack, got {other:?}"),
            }
        }
    }

    #[test]
    fn the_bundle_classifier_keeps_a_labelled_driver_error_and_its_code() {
        let err = internal_driver_error(
            "Failed to insert resource in transaction",
            command_error(WRITE_CONFLICT_CODE, "WriteConflict"),
        );
        let abort =
            transient_abort(&err, FailedAt::Entry(0)).expect("a write conflict is transient");
        assert_eq!(abort.code, Some(WRITE_CONFLICT_CODE));
        assert!(abort.reason.contains("Entry processing failed"));
    }

    #[test]
    fn a_write_attempt_loses_a_race_only_on_the_write_conflict_code() {
        assert!(matches!(
            WriteAttemptError::driver(
                "Failed to update resource (session)",
                command_error(WRITE_CONFLICT_CODE, "WriteConflict")
            ),
            WriteAttemptError::Conflict(_)
        ));
        let WriteAttemptError::Storage(stale) = WriteAttemptError::driver(
            "Failed to update resource (session)",
            command_error(13388, "StaleConfig"),
        ) else {
            panic!("a StaleConfig abort is not a lost race");
        };
        assert!(
            stale
                .to_string()
                .contains("Failed to update resource (session)")
        );
        assert_eq!(
            kept_driver_error(&stale).and_then(driver_error_code),
            Some(13388),
            "the driver error is kept for the replay decision"
        );
        // The replay decision needs the server's label, which a constructed
        // command error cannot carry: the code alone is not a transient abort.
        assert!(aborted_without_conflicting_writer(&stale).is_none());
    }

    /// `mongos` reports a shard without a primary once per document (#4342).
    #[test]
    fn an_insert_a_shard_could_not_take_fails_the_page_and_not_its_documents() {
        use super::super::reindex_pipeline::PageFailure;

        let mut failures = HashMap::new();
        let error = insert_many_write_error(133);
        assert!(fails_insert_page(&error, &[7], "insert", &mut failures));
        assert!(failures.is_empty(), "{failures:?}");
        assert!(matches!(
            PageFailure::driver("insert", error).fan_out(1)[0],
            Err(StorageError::Backend(BackendError::Unavailable { .. }))
        ));

        let error = insert_many_write_error(121);
        assert!(!fails_insert_page(&error, &[7], "insert", &mut failures));
        assert!(failures.contains_key(&7));
        assert!(matches!(
            PageFailure::driver("insert", error).fan_out(1)[0],
            Err(StorageError::Backend(BackendError::Internal { .. }))
        ));
    }

    #[test]
    fn insert_many_conflicts_are_not_classified_as_other_aborts() {
        let conflict = insert_many_write_error(WRITE_CONFLICT_CODE);
        assert!(has_server_code(&conflict, WRITE_CONFLICT_CODE));
        assert!(matches!(
            WriteAttemptError::driver("Failed to insert index rows", conflict),
            WriteAttemptError::Conflict(_)
        ));
        let other = insert_many_write_error(13388);
        assert!(!has_server_code(&other, WRITE_CONFLICT_CODE));
    }

    #[test]
    fn an_eviction_rollback_is_neither_a_lost_race_nor_replayed() {
        for driver in [
            command_error_with_message(WRITE_CONFLICT_CODE, "WriteConflict", EVICTION_112),
            write_conflict_write_error(EVICTION_112),
            command_error(365, "TemporarilyUnavailable"),
        ] {
            let WriteAttemptError::Storage(err) =
                WriteAttemptError::driver("Failed to update resource (session)", driver)
            else {
                panic!("an eviction rollback is not a lost race");
            };
            assert!(rolled_back_for_eviction(&err).is_some(), "{err}");
            assert!(aborted_without_conflicting_writer(&err).is_none(), "{err}");
        }
    }

    #[test]
    fn a_catalog_change_conflict_is_not_a_lost_race() {
        const CATALOG_112: &str = "Caused by :: Unable to write to collection 'db.resources' due to catalog changes; please retry the operation :: Please retry your operation or multi-document transaction.";
        for driver in [
            command_error_with_message(WRITE_CONFLICT_CODE, "WriteConflict", CATALOG_112),
            write_conflict_write_error(CATALOG_112),
        ] {
            assert!(is_catalog_change_conflict(&driver), "{driver}");
            let WriteAttemptError::Storage(err) =
                WriteAttemptError::driver("Failed to insert resource (session)", driver)
            else {
                panic!("a catalog change is not a lost race");
            };
            assert!(rolled_back_for_eviction(&err).is_none(), "{err}");
            // Replayed once the server's `TransientTransactionError` label is
            // on it, which a constructed error cannot carry.
            assert!(kept_driver_error(&err).is_some_and(is_catalog_change_conflict));
        }
        assert!(!is_catalog_change_conflict(&command_error(
            WRITE_CONFLICT_CODE,
            "WriteConflict"
        )));
    }

    #[test]
    fn an_insert_many_write_conflict_names_its_eviction() {
        let insert_many: mongodb::error::InsertManyError = bson::from_document(doc! {
            "writeErrors": [{ "index": 0, "code": WRITE_CONFLICT_CODE, "errmsg": EVICTION_112 }],
        })
        .expect("an InsertManyError deserializes from a server reply");
        let driver = MongoError::from(MongoErrorKind::InsertMany(insert_many));
        assert!(is_eviction_rollback(&driver));
        assert!(matches!(
            WriteAttemptError::driver("Failed to insert index rows", driver),
            WriteAttemptError::Storage(_)
        ));
    }

    #[tokio::test]
    async fn an_eviction_rollback_ends_the_write_as_unavailable_at_once() {
        let mut attempts = 0;
        let result: StorageResult<()> = replay_aborted_writes("update", || {
            attempts += 1;
            std::future::ready(Err(internal_driver_error(
                "Failed to insert search index entries",
                command_error_with_message(WRITE_CONFLICT_CODE, "WriteConflict", EVICTION_112),
            )))
        })
        .await;
        assert_eq!(attempts, 1);
        let Err(StorageError::Backend(BackendError::Unavailable { message, .. })) = result else {
            panic!("expected Unavailable, got {result:?}");
        };
        assert!(!message.contains("WiredTiger"), "{message}");
    }

    /// #2269, #2300, #2342: the decision behind
    /// [`aborted_without_conflicting_writer`]. A plain `WriteConflict` raised in
    /// a marked step (the search-index step, a create's or restore's insert or
    /// commit, or an update's or a delete's history insert or commit) is
    /// replayed; the same conflict on the resource document of an update or a
    /// delete is not, and an eviction rollback never is, wherever it was raised.
    /// With `marked_step` false the decision is the one it was before #2269.
    #[test]
    fn a_write_conflict_in_a_marked_step_is_replayed_unless_it_is_an_eviction() {
        // replayable_abort(transient, unknown_commit, write_conflict, catalog, eviction, marked_step)
        let table = [
            (
                (true, false, true, false, false, true),
                true,
                "a plain labelled 112 in a marked step (the search-index step, #2269, a create's or restore's insert or commit, #2300, or an update's or a delete's history insert or commit, #2342) is replayed",
            ),
            (
                (true, false, true, false, false, false),
                false,
                "the same 112 on the resource document is a lost race",
            ),
            (
                (true, false, true, true, false, false),
                true,
                "a 112 that names a catalog change is replayed, as before",
            ),
            (
                (true, false, true, false, true, true),
                false,
                "an eviction rollback is not replayed, even in a marked step (the search-index step, #2269, a create's or restore's insert or commit, #2300, or an update's or a delete's history insert or commit, #2342)",
            ),
            (
                (true, false, true, true, true, false),
                false,
                "an eviction rollback is not replayed, even naming a catalog change",
            ),
            (
                (true, true, true, false, false, true),
                false,
                "a commit whose outcome is unknown is never replayed",
            ),
            (
                (false, false, true, false, false, true),
                false,
                "an error without the transient label is not an abort",
            ),
            (
                (true, false, false, false, false, false),
                true,
                "an abort with no write conflict (StaleConfig) is replayed, as before",
            ),
            (
                (true, false, false, false, false, true),
                true,
                "an abort with no write conflict is replayed in a marked step too (the search-index step, #2269, a create's or restore's insert or commit, #2300, or an update's or a delete's history insert or commit, #2342)",
            ),
        ];
        for ((transient, unknown, conflict, catalog, eviction, marked_step), expected, why) in table
        {
            assert_eq!(
                replayable_abort(transient, unknown, conflict, catalog, eviction, marked_step),
                expected,
                "{why}"
            );
        }
    }

    /// True when `err` was marked as raised in the search-index step (#2269).
    fn raised_in_search_index_step(err: &StorageError) -> bool {
        replayed_step(err) == Some(ReplayedStep::SearchIndex)
    }

    /// #2269: marking an error as raised in the search-index step changes
    /// neither its message nor the driver error behind it, so the classifiers
    /// that walk the source chain still find it.
    #[test]
    fn marking_the_search_index_step_keeps_the_message_and_the_driver_error() {
        let make = || {
            internal_driver_error(
                "Failed to delete search index entries",
                command_error(WRITE_CONFLICT_CODE, "WriteConflict"),
            )
        };
        let plain = make();
        let marked = in_search_index_step(make());
        assert_eq!(marked.to_string(), plain.to_string());
        assert_eq!(
            kept_driver_error(&marked).and_then(driver_error_code),
            Some(WRITE_CONFLICT_CODE)
        );
        assert!(raised_in_search_index_step(&marked));
        assert!(!raised_in_search_index_step(&plain));

        // Marking twice still finds the driver error and the marker.
        let twice = in_search_index_step(in_search_index_step(make()));
        assert_eq!(
            kept_driver_error(&twice).and_then(driver_error_code),
            Some(WRITE_CONFLICT_CODE)
        );
        assert!(raised_in_search_index_step(&twice));
        assert_eq!(twice.to_string(), plain.to_string());

        // An error that is not a driver failure passes through unmarked.
        let not_found = in_search_index_step(StorageError::Resource(ResourceError::NotFound {
            resource_type: "Patient".to_string(),
            id: "1".to_string(),
        }));
        assert!(matches!(
            not_found,
            StorageError::Resource(ResourceError::NotFound { .. })
        ));
        assert!(!raised_in_search_index_step(&not_found));
        let stringified = in_search_index_step(internal_error("no source".to_string()));
        assert!(!raised_in_search_index_step(&stringified));
        assert!(kept_driver_error(&stringified).is_none());

        // The eviction rule reads the driver error through the marker.
        let eviction = in_search_index_step(internal_driver_error(
            "Failed to insert search index entries",
            command_error_with_message(WRITE_CONFLICT_CODE, "WriteConflict", EVICTION_112),
        ));
        assert!(rolled_back_for_eviction(&eviction).is_some());

        // A constructed driver error has no `TransientTransactionError` label
        // (the driver offers no public way to attach one), so the marked
        // error is not itself replayable here; the label is what the pure
        // decision above takes as input.
        assert!(aborted_without_conflicting_writer(&marked).is_none());
    }

    /// #2300, #2342: marking a create's, a restore's, an update's or a delete's
    /// insert or commit changes neither the message nor the driver error behind
    /// it, names the step, and leaves the eviction rule and a non-driver error
    /// alone.
    #[test]
    fn marking_a_replayed_step_keeps_the_message_and_the_driver_error() {
        let steps = [
            (
                ReplayedStep::ResourceInsert,
                "Failed to insert resource (session)",
            ),
            (
                ReplayedStep::HistoryInsert,
                "Failed to insert resource history (session)",
            ),
            (
                ReplayedStep::HistoryInsert,
                "Failed to insert restore history row (session)",
            ),
            (
                ReplayedStep::HistoryInsert,
                "Failed to insert updated history row (session)",
            ),
            (
                ReplayedStep::HistoryInsert,
                "Failed to insert deletion history row (session)",
            ),
            (
                ReplayedStep::Commit,
                "Failed to commit MongoDB transaction after create",
            ),
            (
                ReplayedStep::Commit,
                "Failed to commit MongoDB transaction after restore",
            ),
            (
                ReplayedStep::Commit,
                "Failed to commit MongoDB transaction after update",
            ),
            (
                ReplayedStep::Commit,
                "Failed to commit MongoDB transaction after delete",
            ),
        ];
        for (step, context) in steps {
            let make = || {
                internal_driver_error(context, command_error(WRITE_CONFLICT_CODE, "WriteConflict"))
            };
            let plain = make();
            let marked = in_replayed_step(step, make());
            assert_eq!(marked.to_string(), plain.to_string(), "{context}");
            assert_eq!(
                kept_driver_error(&marked).and_then(driver_error_code),
                Some(WRITE_CONFLICT_CODE),
                "{context}"
            );
            assert_eq!(replayed_step(&marked), Some(step), "{context}");
            assert_eq!(replayed_step(&plain), None, "{context}");
            assert!(!raised_in_search_index_step(&marked), "{context}");

            // Marking twice keeps the first step.
            let twice = in_replayed_step(ReplayedStep::SearchIndex, in_replayed_step(step, make()));
            assert_eq!(replayed_step(&twice), Some(step), "{context}");

            // An eviction rollback marked with the step is still one.
            let eviction = in_replayed_step(
                step,
                internal_driver_error(
                    context,
                    command_error_with_message(WRITE_CONFLICT_CODE, "WriteConflict", EVICTION_112),
                ),
            );
            assert!(rolled_back_for_eviction(&eviction).is_some(), "{context}");
            assert!(
                aborted_without_conflicting_writer(&eviction).is_none(),
                "{context}"
            );

            // A constructed driver error has no `TransientTransactionError`
            // label (the driver offers no public way to attach one), so the
            // marked error is not itself replayable here; the label is what the
            // pure decision above takes as input.
            assert!(
                aborted_without_conflicting_writer(&marked).is_none(),
                "{context}"
            );
        }

        // A duplicate key stays AlreadyExists and carries no mark.
        let exists = in_replayed_step(
            ReplayedStep::ResourceInsert,
            StorageError::Resource(ResourceError::AlreadyExists {
                resource_type: "Observation".to_string(),
                id: "1".to_string(),
            }),
        );
        assert!(matches!(
            exists,
            StorageError::Resource(ResourceError::AlreadyExists { .. })
        ));
        assert_eq!(replayed_step(&exists), None);

        assert_eq!(ReplayedStep::SearchIndex.name(), "search_index");
        assert_eq!(ReplayedStep::ResourceInsert.name(), "resource_insert");
        assert_eq!(ReplayedStep::HistoryInsert.name(), "history_insert");
        assert_eq!(ReplayedStep::Commit.name(), "commit");
        assert_eq!(ReplayedStep::Purge.name(), "purge");
    }

    /// #2146: a failed command of a purge keeps its message in both spellings.
    /// Inside a transaction it keeps the driver error and the
    /// [`ReplayedStep::Purge`] mark, so [`replay_aborted_writes`] can run the
    /// purge again after a `WriteConflict` (a constructed driver error has no
    /// label, so the replay decision itself is the pure table above) and an
    /// eviction rollback is still told apart. Without one it is classified like
    /// every sessionless command and carries no mark.
    #[test]
    fn a_failed_purge_command_is_marked_in_a_transaction_and_classified_without_one() {
        let conflict = || command_error(WRITE_CONFLICT_CODE, "WriteConflict");
        let in_transaction = purge_error(true, "Failed to purge search index", conflict());
        assert_eq!(replayed_step(&in_transaction), Some(ReplayedStep::Purge));
        assert_eq!(
            kept_driver_error(&in_transaction).and_then(driver_error_code),
            Some(WRITE_CONFLICT_CODE)
        );
        assert_eq!(
            in_transaction.to_string(),
            internal_driver_error("Failed to purge search index", conflict()).to_string()
        );
        // Marked, the abort is still aborted: only a commit that was sent is not.
        assert!(aborts_failed_write(&in_transaction));
        // So is a `NotFound` that a purge's changeless writes ended with: the
        // transaction is aborted before the next attempt or the answer.
        assert!(aborts_failed_write(&StorageError::Resource(
            ResourceError::NotFound {
                resource_type: "Patient".to_string(),
                id: "1".to_string(),
            }
        )));

        let eviction = purge_error(
            true,
            "Failed to purge resource",
            command_error_with_message(WRITE_CONFLICT_CODE, "WriteConflict", EVICTION_112),
        );
        assert!(rolled_back_for_eviction(&eviction).is_some());

        let too_large = purge_error(
            true,
            "Failed to purge resource",
            command_error(
                TRANSACTION_TOO_LARGE_FOR_CACHE_CODE,
                "TransactionTooLargeForCache",
            ),
        );
        assert!(
            is_too_large_for_cache_failure(&too_large),
            "the fallback finds the 388 through the mark"
        );

        let sessionless = purge_error(false, "Failed to purge search index", conflict());
        assert_eq!(replayed_step(&sessionless), None);
        let StorageError::Backend(BackendError::Internal { message, .. }) = &sessionless else {
            panic!("expected Internal, got {sessionless:?}");
        };
        assert!(
            message.starts_with("Failed to purge search index: "),
            "{message}"
        );
    }

    /// #2146: a purge of one resource matches its id exactly and one of a batch
    /// matches them with `$in`, in the filters of every collection, and only the
    /// purge of one resource answers `NotFound` when its writes change nothing.
    #[test]
    fn a_purge_scope_matches_one_id_or_a_batch_of_them() {
        let one = PurgeScope::one("t", "Patient", "p1");
        assert_eq!(
            one.resources_filter(),
            doc! { "tenant_id": "t", "resource_type": "Patient", "id": "p1" }
        );
        assert_eq!(
            one.rows_filter(),
            doc! { "tenant_id": "t", "resource_type": "Patient", "resource_id": "p1" }
        );
        assert_eq!(
            one.sync_failures_filter(),
            doc! {
                "_id.tenant_id": "t",
                "_id.resource_type": "Patient",
                "_id.resource_id": "p1",
            }
        );
        assert_eq!(one.single_id(), Some("p1"));
        assert_eq!(one.lone_id(), Some("p1"));

        let ids = vec!["p1".to_string(), "p2".to_string()];
        let batch = PurgeScope::batch("t", "Patient", &ids);
        assert_eq!(
            batch.resources_filter(),
            doc! {
                "tenant_id": "t",
                "resource_type": "Patient",
                "id": { "$in": ["p1", "p2"] },
            }
        );
        assert_eq!(
            batch.rows_filter(),
            doc! {
                "tenant_id": "t",
                "resource_type": "Patient",
                "resource_id": { "$in": ["p1", "p2"] },
            }
        );
        assert_eq!(
            batch.sync_failures_filter(),
            doc! {
                "_id.tenant_id": "t",
                "_id.resource_type": "Patient",
                "_id.resource_id": { "$in": ["p1", "p2"] },
            }
        );
        assert_eq!(batch.single_id(), None, "a batch answers no NotFound");
        assert_eq!(batch.lone_id(), None);
        assert!(batch.is_batch_of_many());
        let lone = vec!["p9".to_string()];
        let lone = PurgeScope::batch("t", "Patient", &lone);
        assert_eq!(lone.single_id(), None);
        assert_eq!(lone.lone_id(), Some("p9"));
        assert!(!lone.is_batch_of_many(), "a lone id cannot be halved");
        assert!(!one.is_batch_of_many());

        // Only a purge of one resource deletes the sync failures in its
        // transaction: the delete scans the ledger, so a batch leaves it to the
        // sweep that follows the batches.
        assert!(one.removes_sync_failures());
        assert!(!batch.removes_sync_failures());
        assert!(!lone.removes_sync_failures());

        // The settling read's change-row probe asks for a prior body.
        assert_eq!(
            one.changes_with_body_filter(),
            doc! {
                "tenant_id": "t",
                "resource_type": "Patient",
                "resource_id": "p1",
                "previous_content": { "$ne": Bson::Null },
            }
        );
    }

    /// #2146: no filter of a purge, of one id or of a batch, can match another
    /// tenant or another type: every one carries `tenant_id` and `resource_type`
    /// (as `_id.tenant_id` and `_id.resource_type` in the sync-failure ledger),
    /// as plain strings, and each collection a settling read looks at is paired
    /// with the field that keys it. That covers every filter the purge builds: the
    /// deletes, the version count, the read of whether the resource exists again,
    /// the blanking of prior bodies, the sync-failure delete and the settling
    /// read's probes, the change-row probe included.
    #[test]
    fn every_purge_filter_names_the_tenant_and_the_type() {
        let ids = vec!["p1".to_string(), "p2".to_string()];
        for scope in [
            PurgeScope::one("tenant-a", "Patient", "p1"),
            PurgeScope::batch("tenant-a", "Patient", &ids),
        ] {
            let mut filters = vec![scope.sync_failures_filter()];
            for (collection, filter) in scope.settled_documents() {
                filters.push(filter.clone());
                let id_field = if collection == MongoBackend::RESOURCES_COLLECTION
                    || collection == MongoBackend::RESOURCE_HISTORY_COLLECTION
                {
                    "id"
                } else {
                    "resource_id"
                };
                assert!(filter.contains_key(id_field), "{collection}: {filter:?}");
            }
            filters.push(scope.resources_filter());
            filters.push(scope.rows_filter());
            filters.push(scope.changes_with_body_filter());
            for filter in filters {
                let (tenant_field, type_field) = if filter.contains_key("_id.tenant_id") {
                    ("_id.tenant_id", "_id.resource_type")
                } else {
                    ("tenant_id", "resource_type")
                };
                assert_eq!(filter.get_str(tenant_field), Ok("tenant-a"), "{filter:?}");
                assert_eq!(filter.get_str(type_field), Ok("Patient"), "{filter:?}");
            }
        }
        let collections: Vec<&str> = PurgeScope::one("t", "Patient", "p1")
            .settled_documents()
            .iter()
            .map(|(collection, _)| *collection)
            .collect();
        assert_eq!(
            collections,
            [
                "resources",
                "resource_history",
                "search_index",
                "search_index_contained",
                "bulk_submission_changes"
            ],
            "the sync-failure ledger is not probed: no index serves it"
        );
    }

    /// #2146: a `purge_all` batch size doubles, up to the most one transaction
    /// takes, so one heavy resource does not leave the rest of the type to be
    /// purged one id at a time.
    #[test]
    fn a_purge_all_batch_grows_back_after_a_halving() {
        assert_eq!(grown_purge_batch(1), 2);
        assert_eq!(grown_purge_batch(125), 250);
        assert_eq!(grown_purge_batch(250), PURGE_ALL_BATCH_IDS);
        assert_eq!(grown_purge_batch(PURGE_ALL_BATCH_IDS), PURGE_ALL_BATCH_IDS);
        assert_eq!(grown_purge_batch(usize::MAX), PURGE_ALL_BATCH_IDS);

        let mut len = 1;
        let mut doublings = 0;
        while len < PURGE_ALL_BATCH_IDS {
            len = grown_purge_batch(len);
            doublings += 1;
        }
        assert_eq!(doublings, 9, "1, 2, 4, 8, 16, 32, 64, 128, 256, 500");
    }

    /// #2146: the size doubles only after [`PURGE_ALL_GROW_AFTER`] batches in a
    /// row were purged at the current size, and any refusal starts the count
    /// again, so a type whose batches overflow the cache by their total size does
    /// not alternate between a batch that commits and one that is rolled back.
    #[test]
    fn a_purge_all_batch_grows_only_after_four_good_batches_in_a_row() {
        assert_eq!(PURGE_ALL_GROW_AFTER, 4);
        let mut size = PurgeBatchSize::new();
        assert_eq!(size.len(), PURGE_ALL_BATCH_IDS);
        assert_eq!(size.refused(PURGE_ALL_BATCH_IDS), Some(250));
        assert_eq!(size.refused(250), Some(125));
        assert_eq!(size.len(), 125);

        for _ in 0..3 {
            size.purged();
            assert_eq!(size.len(), 125, "three in a row are not enough");
        }
        size.purged();
        assert_eq!(size.len(), 250, "the fourth doubles it");
        for _ in 0..4 {
            size.purged();
        }
        assert_eq!(size.len(), PURGE_ALL_BATCH_IDS, "up to the cap");
        for _ in 0..8 {
            size.purged();
        }
        assert_eq!(size.len(), PURGE_ALL_BATCH_IDS, "and no further");

        // A refusal in the middle of a run starts it again: three good batches,
        // a refusal, and three more are still not four in a row.
        let mut size = PurgeBatchSize::new();
        assert_eq!(size.refused(PURGE_ALL_BATCH_IDS), Some(250));
        for _ in 0..3 {
            size.purged();
        }
        assert_eq!(size.refused(250), Some(125));
        for _ in 0..3 {
            size.purged();
        }
        assert_eq!(size.len(), 125);
        size.purged();
        assert_eq!(size.len(), 250);

        // A lone id cannot be halved, and its refusal still ends the run.
        let mut size = PurgeBatchSize::new();
        assert_eq!(size.refused(2), Some(1));
        for _ in 0..3 {
            size.purged();
        }
        assert_eq!(size.refused(1), None);
        assert_eq!(size.len(), 1, "the size is left as it is");
        for _ in 0..3 {
            size.purged();
        }
        assert_eq!(size.len(), 1);
        size.purged();
        assert_eq!(size.len(), 2);
    }

    /// #2146: a purge of one resource answers `NotFound` when its writes changed
    /// nothing, and counts every kind of change: the four deletes, a blanked prior
    /// body and a removed sync failure. A resource that only has a sync failure,
    /// or only a prior body, left is therefore still purged.
    #[test]
    fn a_purge_that_changed_nothing_is_empty_and_any_change_counts() {
        let mut changes = PurgeChanges::default();
        assert!(changes.is_empty());
        // Any one write's change alone, a blanked body or a sync failure included,
        // is enough to keep the answer from being `NotFound`.
        let mut one = PurgeChanges::default();
        one.add(1);
        assert!(!one.is_empty());
        changes.add(0);
        assert!(changes.is_empty());
        changes.add(2);
        changes.add(3);
        assert_eq!(changes.total, 5);
        assert_eq!(changes.resources, 0, "the resources count is its own");
        changes.add(u64::MAX);
        assert_eq!(changes.total, u64::MAX, "the sum saturates");
    }

    /// #2146: what a refusal says in the log: the version count only for the
    /// refusal that is about it.
    #[test]
    fn a_purge_refusal_names_its_cause_and_the_version_count_only_for_the_limit() {
        let versions = PurgeRefusal::TooManyVersions {
            versions: 12,
            limit: 10,
        };
        assert_eq!(versions.versions(), Some(12));
        assert_eq!(
            versions.to_string(),
            "12 versions are more than purge_transaction_max_versions (10)"
        );
        let too_large = PurgeRefusal::TooLargeForCache(internal_error("388".to_string()));
        assert_eq!(too_large.versions(), None);
        assert!(too_large.to_string().contains("too large for the cache"));
        let pressure = PurgeRefusal::CachePressure(internal_error("365".to_string()));
        assert_eq!(pressure.versions(), None);
        assert!(pressure.to_string().contains("cache pressure"));
    }

    /// #2146: a `purge_all` batch that does not fit a transaction is halved until
    /// it is one id, and a lone id is left to the purge without a transaction.
    #[test]
    fn a_purge_all_batch_that_is_too_large_is_halved_down_to_one_id() {
        assert_eq!(smaller_purge_batch(PURGE_ALL_BATCH_IDS), Some(250));
        assert_eq!(smaller_purge_batch(3), Some(1));
        assert_eq!(smaller_purge_batch(2), Some(1));
        assert_eq!(smaller_purge_batch(1), None);
        assert_eq!(smaller_purge_batch(0), None);

        let mut len = PURGE_ALL_BATCH_IDS;
        let mut halvings = 0;
        while let Some(next) = smaller_purge_batch(len) {
            assert!(next < len && next >= 1);
            len = next;
            halvings += 1;
        }
        assert_eq!(len, 1);
        assert_eq!(halvings, 8, "500, 250, 125, 62, 31, 15, 7, 3, 1");
    }

    /// #2146: `purge_all` stops with an error only when the last batch committed
    /// and removed no `resources` document and the next read starts at the same
    /// id; a batch that removed something, or a read that starts elsewhere, goes
    /// on.
    #[test]
    fn purge_all_stops_only_when_an_empty_batch_is_read_again() {
        assert!(purge_all_is_stalled(Some("p-0001"), "p-0001"));
        assert!(!purge_all_is_stalled(Some("p-0001"), "p-0002"));
        assert!(!purge_all_is_stalled(None, "p-0001"));
    }

    /// #2401: a create, a restore, an update and a delete map a commit that did
    /// not succeed through [`replayed_commit_error`]. One that applied nothing
    /// keeps the message each write had (the literals below), its driver error,
    /// and the [`ReplayedStep::Commit`] mark, so it is replayed and its attempt
    /// is not aborted ([`aborts_failed_write`]); an unknown outcome passes
    /// through.
    #[test]
    fn every_single_write_maps_its_failed_commit_through_replayed_commit_error() {
        for (operation, context) in [
            (
                "create",
                "Failed to commit MongoDB transaction after create",
            ),
            (
                "restore",
                "Failed to commit MongoDB transaction after restore",
            ),
            (
                "update",
                "Failed to commit MongoDB transaction after update",
            ),
            (
                "delete",
                "Failed to commit MongoDB transaction after delete",
            ),
        ] {
            let conflict = || command_error(WRITE_CONFLICT_CODE, "WriteConflict");

            let not_applied =
                replayed_commit_error(operation, SingleWriteCommitError::NotApplied(conflict()));
            let StorageError::Backend(BackendError::Internal { message, .. }) = &not_applied else {
                panic!("{operation}: expected Internal, got {not_applied:?}");
            };
            assert_eq!(
                *message,
                format!("{context}: {}", conflict()),
                "{operation}"
            );
            assert_eq!(
                not_applied.to_string(),
                internal_driver_error(context, conflict()).to_string(),
                "{operation}"
            );
            assert_eq!(
                replayed_step(&not_applied),
                Some(ReplayedStep::Commit),
                "{operation}"
            );
            assert_eq!(
                kept_driver_error(&not_applied).and_then(driver_error_code),
                Some(WRITE_CONFLICT_CODE),
                "{operation}"
            );
            assert!(!aborts_failed_write(&not_applied), "{operation}");

            let reason = format!("the {operation} commit stayed unknown");
            let unknown = replayed_commit_error(
                operation,
                SingleWriteCommitError::OutcomeUnknown(StorageError::Transaction(
                    TransactionError::CommitOutcomeUnknown {
                        reason: reason.clone(),
                    },
                )),
            );
            let StorageError::Transaction(TransactionError::CommitOutcomeUnknown { reason: kept }) =
                &unknown
            else {
                panic!("{operation}: expected CommitOutcomeUnknown, got {unknown:?}");
            };
            assert_eq!(*kept, reason, "{operation}");
            assert_eq!(replayed_step(&unknown), None, "{operation}");
            assert!(!aborts_failed_write(&unknown), "{operation}");
        }
    }

    /// Drives a [`SingleWriteCommitAttempts`] through the failures `errors`,
    /// one per commit sent, until it stops asking for a re-send.
    fn drive_single_write_commit(errors: Vec<MongoError>) -> Vec<SingleWriteCommitStep> {
        let mut attempts = SingleWriteCommitAttempts::new();
        let mut steps = Vec::new();
        for err in errors {
            let step = attempts.after_failure("update", &err);
            let resend = step == SingleWriteCommitStep::Resend;
            steps.push(step);
            if !resend {
                break;
            }
        }
        steps
    }

    /// #2270: a commit whose outcome stays unknown is sent again twice (three
    /// commits in all, the Bundle path's budget) and then ends as unknown.
    #[test]
    fn a_single_write_commit_that_stays_unknown_is_re_sent_twice_then_unknown() {
        let wc79 = || write_concern_error(79, "UnknownReplWriteConcern");
        let steps = drive_single_write_commit(vec![wc79(), wc79(), wc79()]);
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[0], SingleWriteCommitStep::Resend);
        assert_eq!(steps[1], SingleWriteCommitStep::Resend);
        match &steps[2] {
            SingleWriteCommitStep::OutcomeUnknown { reason } => {
                assert!(reason.contains("3 attempts"), "{reason}");
            }
            other => panic!("expected OutcomeUnknown, got {other:?}"),
        }
    }

    /// #2270: once a commit had an unknown result, a later failure of any other
    /// kind cannot be read as "nothing was applied" or replayed: the earlier
    /// commit may have applied.
    #[test]
    fn a_single_write_commit_failure_after_an_unknown_one_stays_unknown() {
        let later_failures = [
            command_error(11601, "Interrupted"),
            MongoError::custom("client-side failure"),
            MongoError::from(std::io::Error::from(std::io::ErrorKind::ConnectionReset)),
        ];
        for later in later_failures {
            let steps = drive_single_write_commit(vec![
                write_concern_error(79, "UnknownReplWriteConcern"),
                later,
            ]);
            assert_eq!(steps.len(), 2);
            assert_eq!(steps[0], SingleWriteCommitStep::Resend);
            match &steps[1] {
                SingleWriteCommitStep::OutcomeUnknown { reason } => {
                    assert!(reason.contains("unknown"), "{reason}");
                }
                other => panic!("expected OutcomeUnknown, got {other:?}"),
            }
        }
    }

    /// #2270: a first commit failure that applied nothing is handed back to the
    /// write's own classification, with no re-send.
    #[test]
    fn a_first_single_write_commit_failure_that_applied_nothing_is_handed_back() {
        let failures = [
            command_error(13388, "StaleConfig"),
            command_error(WRITE_CONFLICT_CODE, "WriteConflict"),
            command_error(365, "TemporarilyUnavailable"),
            commit_too_large_for_cache(),
            command_error(11601, "Interrupted"),
        ];
        for err in failures {
            let mut attempts = SingleWriteCommitAttempts::new();
            assert_eq!(
                attempts.after_failure("update", &err),
                SingleWriteCommitStep::NotApplied,
                "{err}"
            );
            assert_eq!(attempts.sent, 1, "nothing was re-sent: {err}");
            assert!(!attempts.outcome_unknown, "{err}");
        }
    }

    #[test]
    fn the_single_write_commit_budget_is_the_bundle_one() {
        assert_eq!(SINGLE_WRITE_COMMIT_RETRIES, BUNDLE_COMMIT_RETRIES);
        assert_eq!(SINGLE_WRITE_COMMIT_RETRIES, 2);
    }

    /// #2320: a Bundle's commit is not re-sent when another commit as slow as
    /// the slowest so far would not end before the Bundle's deadline. The
    /// answer is the commit-outcome-unknown error with the attempts made, and
    /// the reason names the deadline.
    #[tokio::test(start_paused = true)]
    async fn a_bundle_commit_is_not_re_sent_when_the_deadline_leaves_no_time() {
        use std::time::Duration;

        let wc79 = || write_concern_error(79, "UnknownReplWriteConcern");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let mut commit = CommitAttempts::new(2)
            .with_resend_window(ResendWindow::until(Some(deadline), Duration::ZERO));

        // The first commit took 2 s and the clock is paused, so 3 s are left,
        // which cover another 2 s.
        commit.record_commit(Duration::from_secs(2));
        assert!(matches!(
            commit.after_failure(&wc79()),
            CommitStep::RetryCommit
        ));
        assert_eq!(commit.sent, 2);

        // The re-send took 2 s too; 1 s is left, which another 2 s do not fit.
        tokio::time::advance(Duration::from_secs(2)).await;
        commit.record_commit(Duration::from_secs(2));
        match commit.after_failure(&wc79()) {
            CommitStep::Stop(BundleAttemptError::Failed(
                TransactionError::CommitOutcomeUnknown { reason },
            )) => {
                assert!(reason.contains("2 attempts"), "{reason}");
                assert!(reason.contains("deadline"), "{reason}");
            }
            _ => panic!("expected the commit-outcome-unknown stop"),
        }
        assert_eq!(commit.sent, 2, "no third commit was counted");
    }

    /// #2320: a single write's commit is not re-sent when the time left cannot
    /// cover another commit as slow as the slowest so far plus the settling
    /// read's bound.
    #[tokio::test(start_paused = true)]
    async fn a_single_write_commit_is_not_re_sent_when_the_deadline_leaves_no_room_for_the_settling_read()
     {
        use std::time::Duration;

        let wc79 = || write_concern_error(79, "UnknownReplWriteConcern");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let mut attempts = SingleWriteCommitAttempts::new().with_resend_window(
            ResendWindow::until(Some(deadline), Duration::from_millis(1_500)),
        );

        // 3 s left cover 1 s plus 1.5 s.
        attempts.record_commit(Duration::from_secs(1));
        assert_eq!(
            attempts.after_failure("update", &wc79()),
            SingleWriteCommitStep::Resend
        );

        // 2 s left do not cover 1 s plus 1.5 s.
        tokio::time::advance(Duration::from_secs(1)).await;
        attempts.record_commit(Duration::from_secs(1));
        match attempts.after_failure("update", &wc79()) {
            SingleWriteCommitStep::OutcomeUnknown { reason } => {
                assert!(reason.contains("2 attempts"), "{reason}");
                assert!(reason.contains("deadline"), "{reason}");
            }
            other => panic!("expected OutcomeUnknown, got {other:?}"),
        }
        assert_eq!(attempts.sent, 2, "no third commit was counted");
    }

    /// #2320: the budget is checked before the deadline, so a commit that has
    /// used its re-sends keeps the budget's wording even past the deadline.
    #[tokio::test(start_paused = true)]
    async fn the_commit_budget_is_reported_before_the_deadline() {
        use std::time::Duration;

        let wc79 = || write_concern_error(79, "UnknownReplWriteConcern");
        let past = tokio::time::Instant::now();
        let mut commit = CommitAttempts::new(2)
            .with_resend_window(ResendWindow::until(Some(past), Duration::ZERO));
        commit.sent = BUNDLE_COMMIT_RETRIES + 1;
        match commit.after_failure(&wc79()) {
            CommitStep::Stop(BundleAttemptError::Failed(
                TransactionError::CommitOutcomeUnknown { reason },
            )) => {
                assert!(reason.contains("3 attempts"), "{reason}");
                assert!(!reason.contains("deadline"), "{reason}");
            }
            _ => panic!("expected the commit-outcome-unknown stop"),
        }

        let mut attempts = SingleWriteCommitAttempts::new()
            .with_resend_window(ResendWindow::until(Some(past), Duration::ZERO));
        attempts.sent = SINGLE_WRITE_COMMIT_RETRIES + 1;
        match attempts.after_failure("update", &wc79()) {
            SingleWriteCommitStep::OutcomeUnknown { reason } => {
                assert!(reason.contains("3 attempts"), "{reason}");
                assert!(!reason.contains("deadline"), "{reason}");
            }
            other => panic!("expected OutcomeUnknown, got {other:?}"),
        }
    }

    /// #2320: with no deadline the commit is re-sent twice however slow it is,
    /// as before.
    #[tokio::test(start_paused = true)]
    async fn a_commit_without_a_deadline_is_re_sent_twice_however_slow() {
        use std::time::Duration;

        let wc79 = || write_concern_error(79, "UnknownReplWriteConcern");
        let slow = Duration::from_secs(3_600);

        let mut commit = CommitAttempts::new(2);
        for expected_sent in [2, 3] {
            commit.record_commit(slow);
            tokio::time::advance(slow).await;
            assert!(matches!(
                commit.after_failure(&wc79()),
                CommitStep::RetryCommit
            ));
            assert_eq!(commit.sent, expected_sent);
        }
        commit.record_commit(slow);
        match commit.after_failure(&wc79()) {
            CommitStep::Stop(BundleAttemptError::Failed(
                TransactionError::CommitOutcomeUnknown { reason },
            )) => assert!(reason.contains("3 attempts"), "{reason}"),
            _ => panic!("expected the commit-outcome-unknown stop"),
        }

        let mut attempts = SingleWriteCommitAttempts::new();
        for _ in 0..2 {
            attempts.record_commit(slow);
            tokio::time::advance(slow).await;
            assert_eq!(
                attempts.after_failure("update", &wc79()),
                SingleWriteCommitStep::Resend
            );
        }
        attempts.record_commit(slow);
        match attempts.after_failure("update", &wc79()) {
            SingleWriteCommitStep::OutcomeUnknown { reason } => {
                assert!(reason.contains("3 attempts"), "{reason}");
                assert!(!reason.contains("deadline"), "{reason}");
            }
            other => panic!("expected OutcomeUnknown, got {other:?}"),
        }
    }

    /// #2271: a dropped connection is a retryable `Unavailable`, and its
    /// message leaves the driver text to the log.
    #[test]
    fn a_transient_read_failure_is_unavailable_without_driver_detail() {
        let err = read_driver_error(
            "Failed to read resource",
            MongoError::from(std::io::Error::from(std::io::ErrorKind::ConnectionReset)),
        );
        let StorageError::Backend(BackendError::Unavailable { message, .. }) = err else {
            panic!("expected Unavailable, got {err:?}");
        };
        assert!(
            message.starts_with("Failed to read resource: "),
            "{message}"
        );
        assert!(!message.contains("Kind:"), "{message}");
    }

    /// #2271: any other driver error stays a 500 with the driver error kept as
    /// its source and the message the stringifying spelling produced.
    #[test]
    fn a_non_transient_read_failure_is_internal_and_keeps_its_driver_error() {
        let err = read_driver_error("Failed to read resource", command_error(2, "BadValue"));
        assert!(
            matches!(
                err,
                StorageError::Backend(BackendError::Internal {
                    source: Some(_),
                    ..
                })
            ),
            "{err:?}"
        );
        assert_eq!(kept_driver_error(&err).and_then(driver_error_code), Some(2));
        assert_eq!(
            err.to_string(),
            internal_driver_error("Failed to read resource", command_error(2, "BadValue"))
                .to_string()
        );
    }

    /// #2271: a server deadline is a `Timeout` (504), not a 500.
    #[test]
    fn a_read_past_its_server_deadline_is_a_timeout() {
        let err = read_driver_error(
            "Failed to read resource",
            command_error(50, "MaxTimeMSExpired"),
        );
        assert!(
            matches!(err, StorageError::Backend(BackendError::Timeout { .. })),
            "{err:?}"
        );
    }

    /// A `TemporarilyUnavailable` (365) the way a write inside the transaction
    /// reports it: as a per-write error rather than a failed command.
    fn temporarily_unavailable_write_error() -> MongoError {
        let write: mongodb::error::WriteError = bson::from_document(doc! {
            "code": 365,
            "codeName": "TemporarilyUnavailable",
            "errmsg": "oldest pinned transaction ID rolled back for eviction",
        })
        .expect("a WriteError deserializes from a server reply");
        MongoError::from(MongoErrorKind::Write(
            mongodb::error::WriteFailure::WriteError(write),
        ))
    }

    #[test]
    fn the_bundle_classifier_treats_an_unlabelled_code_365_entry_error_as_transient() {
        // #1700: the server's own label is not the only way this arrives, and
        // an entry failing with it did not and will not commit.
        for driver in [
            command_error(365, "TemporarilyUnavailable"),
            temporarily_unavailable_write_error(),
        ] {
            assert!(driver.labels().is_empty());
            let err = internal_driver_error("Failed to insert resource in transaction", driver);
            let abort =
                transient_abort(&err, FailedAt::Entry(0)).expect("code 365 is a transient abort");
            assert_eq!(abort.code, Some(365));
            assert!(abort.reason.contains("Entry processing failed"));
        }
        // And as the session-scoped search paths keep it.
        let err = StorageError::from(command_error(365, "TemporarilyUnavailable"));
        assert!(transient_transaction_abort(&err).is_some());
        // The single-resource write paths' conflict check is left as it was.
        assert!(!is_write_conflict(&temporarily_unavailable()));
    }

    #[test]
    fn the_bundle_classifier_still_does_not_retry_real_failures() {
        // BadValue, an unlabelled server error.
        let bad_value = internal_driver_error("Failed to insert", command_error(2, "BadValue"));
        assert!(transient_abort(&bad_value, FailedAt::Entry(0)).is_none());
        // A flattened error.
        assert!(transient_abort(&internal_error("boom".to_string()), FailedAt::Entry(0)).is_none());
        // A timeout is the server stopping work at its deadline, not a drop.
        let timeout = StorageError::Backend(BackendError::Timeout {
            backend_name: "mongodb".to_string(),
            message: "deadline".to_string(),
        });
        assert!(transient_abort(&timeout, FailedAt::Entry(0)).is_none());
        // Not a backend error at all.
        let exists = StorageError::Resource(ResourceError::AlreadyExists {
            resource_type: "Patient".to_string(),
            id: "1".to_string(),
        });
        assert!(transient_abort(&exists, FailedAt::Entry(0)).is_none());
    }

    #[test]
    fn code_388_from_any_bundle_write_is_too_large_for_cache_and_not_replayed() {
        for driver in [
            command_error(388, "TransactionTooLargeForCache"),
            too_large_write_error(),
            insert_many_write_error(388),
        ] {
            assert!(is_too_large_for_cache(&driver), "{driver}");
            assert!(
                !super::super::retry::is_transient_mongo_error(&driver),
                "{driver}"
            );
            let err = internal_driver_error("Failed to insert search index entries", driver);
            match entry_attempt_error(6959, 7412, &err) {
                BundleAttemptError::Failed(TransactionError::TooLargeForCache {
                    entries,
                    cause,
                    reason,
                }) => {
                    assert_eq!(entries, 7412);
                    assert_eq!(cause, TooLargeForCacheCause::WriteSetTooLarge);
                    assert!(reason.contains("388"), "{reason}");
                    assert!(reason.contains("6959"), "{reason}");
                }
                other => panic!("expected TooLargeForCache, got {other:?}"),
            }
        }
        // The path that keeps the source through `classify_mongodb_error`.
        let err = StorageError::from(command_error(388, "TransactionTooLargeForCache"));
        assert!(matches!(
            entry_attempt_error(0, 2, &err),
            BundleAttemptError::Failed(TransactionError::TooLargeForCache {
                entries: 2,
                cause: TooLargeForCacheCause::WriteSetTooLarge,
                ..
            })
        ));
    }

    /// An `insert_many` failure on document `index`, as the driver builds it
    /// from a reply with `writeErrors` for an ordered insert.
    fn insert_many_write_error_at(index: usize, code: i32, errmsg: &str) -> MongoError {
        let insert_many: mongodb::error::InsertManyError = bson::from_document(doc! {
            "writeErrors": [{ "index": index as i32, "code": code, "errmsg": errmsg }],
        })
        .expect("an InsertManyError deserializes from a server reply");
        MongoError::from(MongoErrorKind::InsertMany(insert_many))
    }

    /// The entries and `Type/id`s of a chunk of three staged creates, entries
    /// 20 to 22 of a Bundle of 30.
    fn staged_chunk() -> (Vec<usize>, Vec<(String, String)>) {
        (
            vec![20, 21, 22],
            (0..3)
                .map(|n| ("Patient".to_string(), format!("p{n}")))
                .collect(),
        )
    }

    #[test]
    fn a_duplicate_id_in_a_create_chunk_is_a_bundle_error_at_that_entry_never_a_transient_abort() {
        let (entries, identities) = staged_chunk();
        let duplicate = insert_many_write_error_at(
            1,
            11000,
            "E11000 duplicate key error collection: hfs.resources index: idx_resources_identity",
        );
        let (at, err) =
            super::super::bundle_creates::resource_insert_failure(&entries, &identities, duplicate);
        assert_eq!(at, 21, "the entry of the refused create, not of the chunk");
        assert!(
            transient_abort(&err, FailedAt::Entry(0)).is_none(),
            "a reused id is not transient"
        );
        match entry_attempt_error(at, 30, &err) {
            BundleAttemptError::Failed(TransactionError::BundleError { index, message }) => {
                assert_eq!(index, 21);
                assert_eq!(
                    message,
                    "Entry processing failed: resource already exists: Patient/p1"
                );
            }
            other => panic!("expected a BundleError at entry 21, got {other:?}"),
        }
    }

    #[test]
    fn a_create_chunk_refused_with_388_is_too_large_for_cache() {
        let (entries, identities) = staged_chunk();
        let (at, err) = super::super::bundle_creates::resource_insert_failure(
            &entries,
            &identities,
            insert_many_write_error(388),
        );
        assert_eq!(at, 20);
        match entry_attempt_error(at, 30, &err) {
            BundleAttemptError::Failed(TransactionError::TooLargeForCache {
                entries,
                cause,
                reason,
            }) => {
                assert_eq!(entries, 30);
                assert_eq!(cause, TooLargeForCacheCause::WriteSetTooLarge);
                assert!(reason.contains("388"), "{reason}");
            }
            other => panic!("expected TooLargeForCache, got {other:?}"),
        }
    }

    #[test]
    fn an_eviction_on_a_create_chunk_is_charged_to_its_first_entry() {
        let (entries, identities) = staged_chunk();
        // A failed command names no document: the chunk's first entry is charged.
        let (at, err) = super::super::bundle_creates::resource_insert_failure(
            &entries,
            &identities,
            command_error_with_message(WRITE_CONFLICT_CODE, "WriteConflict", EVICTION_112),
        );
        assert_eq!(at, 20);
        match entry_attempt_error(at, 30, &err) {
            BundleAttemptError::TransientAbort {
                at: failed_at,
                code,
                eviction,
                ..
            } => {
                assert_eq!(failed_at, FailedAt::Entry(20));
                assert_eq!(code, Some(WRITE_CONFLICT_CODE));
                assert!(eviction);
            }
            other => panic!("expected a TransientAbort, got {other:?}"),
        }
    }

    #[test]
    fn other_codes_are_not_too_large_for_cache() {
        for driver in [
            command_error(WRITE_CONFLICT_CODE, "WriteConflict"),
            command_error(365, "TemporarilyUnavailable"),
            command_error(2, "BadValue"),
            insert_many_write_error(11000),
            MongoError::custom("boom"),
        ] {
            assert!(!is_too_large_for_cache(&driver), "{driver}");
        }
    }

    #[test]
    fn a_write_conflict_rolled_back_for_eviction_is_an_eviction_rollback() {
        for driver in [
            command_error_with_message(WRITE_CONFLICT_CODE, "WriteConflict", EVICTION_112),
            write_conflict_write_error(EVICTION_112),
            command_error_with_message(WRITE_CONFLICT_CODE, "WriteConflict", CACHE_OVERFLOW_112),
            write_conflict_write_error(CACHE_OVERFLOW_112),
            command_error_with_message(
                WRITE_CONFLICT_CODE,
                "WriteConflict",
                CACHE_CAPACITY_OVERFLOW_112,
            ),
            write_conflict_write_error(CACHE_CAPACITY_OVERFLOW_112),
            insert_many_write_error_at(0, WRITE_CONFLICT_CODE, CACHE_CAPACITY_OVERFLOW_112),
            command_error_with_message(WRITE_CONFLICT_CODE, "WriteConflict", OLDEST_PINNED_112),
            write_conflict_write_error(OLDEST_PINNED_112),
            insert_many_write_error_at(0, WRITE_CONFLICT_CODE, OLDEST_PINNED_112),
        ] {
            assert!(is_eviction_rollback(&driver), "{driver}");
        }
    }

    #[test]
    fn a_plain_write_conflict_is_not_an_eviction_rollback() {
        for driver in [
            command_error(WRITE_CONFLICT_CODE, "WriteConflict"),
            command_error_with_message(
                WRITE_CONFLICT_CODE,
                "WriteConflict",
                "WriteConflict error: this operation conflicted with another operation. Please retry your operation or multi-document transaction.",
            ),
            write_conflict_write_error(
                "WriteConflict error: this operation conflicted with another operation.",
            ),
        ] {
            assert!(!is_eviction_rollback(&driver), "{driver}");
        }
    }

    #[test]
    fn code_365_is_an_eviction_rollback_whatever_its_message() {
        for driver in [
            command_error(365, "TemporarilyUnavailable"),
            temporarily_unavailable_write_error(),
        ] {
            assert!(is_eviction_rollback(&driver), "{driver}");
        }
    }

    #[test]
    fn other_errors_are_not_eviction_rollbacks() {
        for driver in [
            command_error(388, "TransactionTooLargeForCache"),
            too_large_write_error(),
            // The phrase on another code is not the rollback.
            command_error_with_message(2, "BadValue", EVICTION_112),
            MongoError::custom("oldest pinned transaction ID rolled back for eviction"),
        ] {
            assert!(!is_eviction_rollback(&driver), "{driver}");
        }
    }

    /// #2031: the deferred rows' batch tells a cache failure, which it answers
    /// with a smaller transaction, from every other failure, which it replays
    /// at the same size. The classes are the Bundle path's own: 388 and the
    /// eviction rollbacks, read off the driver error the failing write kept.
    #[test]
    fn a_cache_overflow_failure_is_388_or_an_eviction_rollback_and_nothing_else() {
        for driver in [
            command_error(388, "TransactionTooLargeForCache"),
            too_large_write_error(),
            insert_many_write_error(388),
            command_error(365, "TemporarilyUnavailable"),
            temporarily_unavailable_write_error(),
            command_error_with_message(WRITE_CONFLICT_CODE, "WriteConflict", EVICTION_112),
            command_error_with_message(WRITE_CONFLICT_CODE, "WriteConflict", CACHE_OVERFLOW_112),
            write_conflict_write_error(CACHE_OVERFLOW_112),
            command_error_with_message(
                WRITE_CONFLICT_CODE,
                "WriteConflict",
                CACHE_CAPACITY_OVERFLOW_112,
            ),
            write_conflict_write_error(CACHE_CAPACITY_OVERFLOW_112),
            command_error_with_message(WRITE_CONFLICT_CODE, "WriteConflict", OLDEST_PINNED_112),
            write_conflict_write_error(OLDEST_PINNED_112),
            insert_many_write_error_at(0, WRITE_CONFLICT_CODE, OLDEST_PINNED_112),
        ] {
            let err =
                internal_driver_error("Failed to insert deferred search index entries", driver);
            assert!(is_cache_overflow_failure(&err), "{err}");
        }
        for driver in [
            // A lost race is not the cache.
            command_error(WRITE_CONFLICT_CODE, "WriteConflict"),
            write_conflict_write_error(
                "WriteConflict error: this operation conflicted with another operation.",
            ),
            command_error(2, "BadValue"),
            insert_many_write_error(11000),
            MongoError::custom("boom"),
        ] {
            let err =
                internal_driver_error("Failed to insert deferred search index entries", driver);
            assert!(!is_cache_overflow_failure(&err), "{err}");
        }
        // A failing site that stringified the driver error kept nothing to read.
        assert!(!is_cache_overflow_failure(&internal_error(
            "TransactionTooLargeForCache".to_string()
        )));
    }

    /// #2031: of the cache failures only 388 is about the transaction's own
    /// write set, so only it is refused a replay when it is a lone resource's.
    /// An eviction rollback (365, a labelled 112) is the cache's load at that
    /// moment and says nothing about the resource.
    #[test]
    fn only_388_is_a_too_large_for_cache_failure() {
        for driver in [
            command_error(388, "TransactionTooLargeForCache"),
            too_large_write_error(),
            insert_many_write_error(388),
        ] {
            let err =
                internal_driver_error("Failed to insert deferred search index entries", driver);
            assert!(is_too_large_for_cache_failure(&err), "{err}");
            assert!(is_cache_overflow_failure(&err), "{err}");
        }
        for driver in [
            command_error(365, "TemporarilyUnavailable"),
            temporarily_unavailable_write_error(),
            command_error_with_message(WRITE_CONFLICT_CODE, "WriteConflict", EVICTION_112),
            command_error_with_message(WRITE_CONFLICT_CODE, "WriteConflict", CACHE_OVERFLOW_112),
            write_conflict_write_error(CACHE_OVERFLOW_112),
            command_error_with_message(
                WRITE_CONFLICT_CODE,
                "WriteConflict",
                CACHE_CAPACITY_OVERFLOW_112,
            ),
            command_error_with_message(WRITE_CONFLICT_CODE, "WriteConflict", OLDEST_PINNED_112),
            command_error(WRITE_CONFLICT_CODE, "WriteConflict"),
            command_error(2, "BadValue"),
            insert_many_write_error(11000),
            MongoError::custom("boom"),
        ] {
            let err =
                internal_driver_error("Failed to insert deferred search index entries", driver);
            assert!(!is_too_large_for_cache_failure(&err), "{err}");
        }
        // The eviction classes are still cache overflows, which is the point.
        let eviction = internal_driver_error(
            "Failed to insert deferred search index entries",
            command_error(365, "TemporarilyUnavailable"),
        );
        assert!(is_cache_overflow_failure(&eviction));
        assert!(!is_too_large_for_cache_failure(&internal_error(
            "TransactionTooLargeForCache".to_string()
        )));
    }

    #[test]
    fn the_entry_classifier_marks_eviction_rollbacks() {
        let eviction_of = |driver: MongoError| {
            let err = internal_driver_error("Failed to insert search index entries", driver);
            match entry_attempt_error(3, 10, &err) {
                BundleAttemptError::TransientAbort {
                    at: FailedAt::Entry(3),
                    code,
                    eviction,
                    ..
                } => (code, eviction),
                other => panic!("expected a transient abort, got {other:?}"),
            }
        };
        assert_eq!(
            eviction_of(command_error_with_message(
                WRITE_CONFLICT_CODE,
                "WriteConflict",
                EVICTION_112
            )),
            (Some(WRITE_CONFLICT_CODE), true)
        );
        assert_eq!(
            eviction_of(command_error(WRITE_CONFLICT_CODE, "WriteConflict")),
            (Some(WRITE_CONFLICT_CODE), false)
        );
        assert_eq!(
            eviction_of(command_error(365, "TemporarilyUnavailable")),
            (Some(365), true)
        );
        // A transport failure is a transient abort, not an eviction.
        assert!(matches!(
            entry_attempt_error(3, 10, &classified_io_error()),
            BundleAttemptError::TransientAbort {
                eviction: false,
                ..
            }
        ));
        // 388 is still decided first, whatever else the error says.
        let err = internal_driver_error(
            "Failed to insert search index entries",
            command_error(388, "TransactionTooLargeForCache"),
        );
        assert!(matches!(
            entry_attempt_error(3, 10, &err),
            BundleAttemptError::Failed(TransactionError::TooLargeForCache {
                cause: TooLargeForCacheCause::WriteSetTooLarge,
                ..
            })
        ));
    }

    #[test]
    fn a_lone_bundle_rolled_back_for_eviction_is_not_replayed() {
        let reason = format!(
            "Entry processing failed: internal error in mongodb: Failed to insert search \
             index entries: Kind: Command failed: Error code 112 (WriteConflict): {EVICTION_112}"
        );
        match lone_eviction_failure(true, true, 7412, FailedAt::Entry(6959), &reason) {
            Some(TransactionError::TooLargeForCache {
                entries,
                cause,
                reason: actual,
            }) => {
                assert_eq!(entries, 7412);
                assert_eq!(cause, TooLargeForCacheCause::LoneEviction);
                assert_eq!(
                    actual,
                    format!(
                        "Entry 6959 rolled back for eviction while the Bundle ran alone; \
                         not replayed: {reason}"
                    )
                );
            }
            other => panic!("expected TooLargeForCache, got {other:?}"),
        }
        // At commit there is no failing entry to name.
        match lone_eviction_failure(true, true, 7412, FailedAt::Commit, "Commit failed: boom") {
            Some(TransactionError::TooLargeForCache {
                entries,
                cause,
                reason,
            }) => {
                assert_eq!(entries, 7412);
                assert_eq!(cause, TooLargeForCacheCause::LoneEviction);
                assert_eq!(
                    reason,
                    "Commit rolled back for eviction while the Bundle ran alone; \
                     not replayed: Commit failed: boom"
                );
            }
            other => panic!("expected TooLargeForCache, got {other:?}"),
        }
        // At the ledger write, which comes before the commit: neither an entry
        // nor the commit is blamed (#2037).
        let ledger_reason = "Deferred search index ledger write failed: boom";
        match lone_eviction_failure(true, true, 7412, FailedAt::Ledger, ledger_reason) {
            Some(TransactionError::TooLargeForCache {
                entries,
                cause,
                reason,
            }) => {
                assert_eq!(entries, 7412);
                assert_eq!(cause, TooLargeForCacheCause::LoneEviction);
                assert_eq!(
                    reason,
                    "Deferred search index ledger write rolled back for eviction while the \
                     Bundle ran alone; not replayed: Deferred search index ledger write \
                     failed: boom"
                );
                assert!(!reason.starts_with("Commit"), "{reason}");
                assert!(!reason.contains("Entry "), "{reason}");
            }
            other => panic!("expected TooLargeForCache, got {other:?}"),
        }
    }

    /// #2037: one typed place, so a log field says the ledger for a ledger
    /// failure and an entry's number only for an entry.
    #[test]
    fn a_failed_at_says_where_in_the_attempt_it_was() {
        assert_eq!(FailedAt::Entry(7).entry(), Some(7));
        assert_eq!(FailedAt::Ledger.entry(), None);
        assert_eq!(FailedAt::Commit.entry(), None);
        assert_eq!(FailedAt::Entry(7).place(), "entry");
        assert_eq!(FailedAt::Ledger.place(), "ledger");
        assert_eq!(FailedAt::Commit.place(), "commit");
        assert_eq!(FailedAt::Entry(7).failed(), "Entry 7 processing failed");
        assert_eq!(
            FailedAt::Ledger.failed(),
            "Deferred search index ledger write failed"
        );
        assert_eq!(FailedAt::Commit.failed(), "Commit failed");
    }

    #[test]
    fn a_bundle_that_shared_the_room_is_replayed_after_an_eviction() {
        assert!(lone_eviction_failure(false, true, 7412, FailedAt::Entry(6959), "boom").is_none());
        assert!(lone_eviction_failure(false, true, 2, FailedAt::Commit, "boom").is_none());
    }

    #[test]
    fn a_lone_bundle_that_lost_a_plain_write_conflict_is_replayed() {
        assert!(lone_eviction_failure(true, false, 7412, FailedAt::Entry(6959), "boom").is_none());
        assert!(lone_eviction_failure(true, false, 7412, FailedAt::Ledger, "boom").is_none());
    }

    #[test]
    fn the_entry_classifier_keeps_its_other_verdicts_alongside_too_large_for_cache() {
        // A kept 112 is still a transient abort.
        let err = internal_driver_error(
            "Failed to insert resource in transaction",
            command_error(WRITE_CONFLICT_CODE, "WriteConflict"),
        );
        assert!(matches!(
            entry_attempt_error(3, 10, &err),
            BundleAttemptError::TransientAbort {
                at: FailedAt::Entry(3),
                code: Some(WRITE_CONFLICT_CODE),
                ..
            }
        ));
        // A real failure still blames the entry.
        let err = internal_driver_error("Failed to insert", command_error(2, "BadValue"));
        match entry_attempt_error(3, 10, &err) {
            BundleAttemptError::Failed(TransactionError::BundleError { index, message }) => {
                assert_eq!(index, 3);
                assert!(
                    message.starts_with("Entry processing failed: "),
                    "{message}"
                );
            }
            other => panic!("expected BundleError, got {other:?}"),
        }
        // A per-document error of another code is not a cache failure.
        let err = internal_driver_error(
            "Failed to insert search index entries",
            insert_many_write_error(11000),
        );
        assert!(matches!(
            entry_attempt_error(3, 10, &err),
            BundleAttemptError::Failed(TransactionError::BundleError { .. })
        ));
        // The text alone is not the code: a flattened error stays a BundleError.
        let err = internal_error(format!(
            "Failed to insert search index entries: {}",
            insert_many_write_error(388)
        ));
        assert!(matches!(
            entry_attempt_error(3, 10, &err),
            BundleAttemptError::Failed(TransactionError::BundleError { .. })
        ));
        // A classified Unavailable is still a transient abort.
        assert!(matches!(
            entry_attempt_error(3, 10, &classified_io_error()),
            BundleAttemptError::TransientAbort { .. }
        ));
    }

    #[test]
    fn a_ledger_write_that_overflows_the_cache_is_too_large_for_cache() {
        for driver in [
            command_error(388, "TransactionTooLargeForCache"),
            insert_many_write_error(388),
        ] {
            let err = internal_driver_error(
                "Failed to write the deferred search index ledger in transaction",
                driver,
            );
            match ledger_attempt_error(7412, &err) {
                BundleAttemptError::Failed(TransactionError::TooLargeForCache {
                    entries,
                    cause,
                    ..
                }) => {
                    assert_eq!(entries, 7412);
                    assert_eq!(cause, TooLargeForCacheCause::WriteSetTooLarge);
                }
                other => panic!("expected TooLargeForCache, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_ledger_write_aborted_transiently_is_a_transient_abort_with_no_entry() {
        let eviction = internal_driver_error(
            "Failed to write the deferred search index ledger in transaction",
            command_error_with_message(WRITE_CONFLICT_CODE, "WriteConflict", EVICTION_112),
        );
        match ledger_attempt_error(7412, &eviction) {
            BundleAttemptError::TransientAbort {
                at: FailedAt::Ledger,
                code: Some(WRITE_CONFLICT_CODE),
                eviction: true,
                ..
            } => {}
            other => panic!("expected a transient abort, got {other:?}"),
        }
        let plain = internal_driver_error(
            "Failed to write the deferred search index ledger in transaction",
            command_error(WRITE_CONFLICT_CODE, "WriteConflict"),
        );
        assert!(matches!(
            ledger_attempt_error(7412, &plain),
            BundleAttemptError::TransientAbort {
                at: FailedAt::Ledger,
                eviction: false,
                ..
            }
        ));
        // A dropped connection reaches the loop as `Unavailable`.
        assert!(matches!(
            ledger_attempt_error(7412, &classified_io_error()),
            BundleAttemptError::TransientAbort {
                at: FailedAt::Ledger,
                ..
            }
        ));
    }

    #[test]
    fn any_other_ledger_write_failure_is_a_server_side_rollback_not_an_entry_error() {
        for driver in [
            command_error(2, "BadValue"),
            command_error(121, "DocumentValidationFailure"),
            insert_many_write_error(11000),
        ] {
            let err = internal_driver_error(
                "Failed to write the deferred search index ledger in transaction",
                driver,
            );
            match ledger_attempt_error(7412, &err) {
                BundleAttemptError::Failed(TransactionError::RolledBack { reason }) => {
                    assert!(reason.contains("deferred search index ledger"), "{reason}");
                }
                other => panic!("expected RolledBack, got {other:?}"),
            }
        }
    }

    /// The error a failed ledger `insert_many` hands `ledger_attempt_error`.
    fn ledger_write_error(driver: MongoError) -> StorageError {
        internal_driver_error(
            "Failed to write the deferred search index ledger in transaction",
            driver,
        )
    }

    /// What every log-only reason of a failed ledger write starts with (#2037).
    const LEDGER_REASON_PREFIX: &str = "Deferred search index ledger write failed: ";

    /// #2037: the reason of a ledger failure names the ledger write. The ledger
    /// is no entry, so it never reads `Entry N` (the Bundle's entry count used to
    /// be passed as the entry index, naming an entry that does not exist), and it
    /// is not the commit either.
    #[test]
    fn a_ledger_388_reason_names_the_ledger_and_no_entry() {
        for driver in [
            command_error(388, "TransactionTooLargeForCache"),
            insert_many_write_error(388),
        ] {
            match ledger_attempt_error(7412, &ledger_write_error(driver)) {
                BundleAttemptError::Failed(TransactionError::TooLargeForCache {
                    reason, ..
                }) => {
                    assert!(reason.starts_with(LEDGER_REASON_PREFIX), "{reason}");
                    assert!(!reason.contains("Entry "), "{reason}");
                    assert!(!reason.starts_with("Commit"), "{reason}");
                }
                other => panic!("expected TooLargeForCache, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_ledger_transient_abort_reason_names_the_ledger_and_no_entry() {
        let eviction = ledger_write_error(command_error_with_message(
            WRITE_CONFLICT_CODE,
            "WriteConflict",
            EVICTION_112,
        ));
        let plain = ledger_write_error(command_error(WRITE_CONFLICT_CODE, "WriteConflict"));
        // A dropped connection reaches the loop as `Unavailable`, whose reason
        // takes the message alone.
        for err in [eviction, plain, classified_io_error()] {
            match ledger_attempt_error(7412, &err) {
                BundleAttemptError::TransientAbort { reason, .. } => {
                    assert!(reason.starts_with(LEDGER_REASON_PREFIX), "{reason}");
                    assert!(!reason.contains("Entry "), "{reason}");
                }
                other => panic!("expected a transient abort, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_refused_ledger_write_reason_names_the_ledger_and_no_entry() {
        let err = ledger_write_error(command_error(20, "IllegalOperation"));
        match ledger_attempt_error(7412, &err) {
            BundleAttemptError::TransactionsRefused { reason, .. } => {
                assert!(reason.starts_with(LEDGER_REASON_PREFIX), "{reason}");
                assert!(!reason.contains("Entry "), "{reason}");
            }
            other => panic!("expected a refused transaction, got {other:?}"),
        }
    }

    /// A commit that failed with a write-concern error of `code`, as the driver
    /// builds it from a reply that carries `writeConcernError`. No label: the
    /// driver adds `UnknownTransactionCommitResult` only for codes
    /// `{50, 64, 91}` and the retryable-write codes.
    fn write_concern_error(code: i32, code_name: &str) -> MongoError {
        let concern: mongodb::error::WriteConcernError = bson::from_document(doc! {
            "code": code,
            "codeName": code_name,
            "errmsg": "write concern not satisfied",
        })
        .expect("a WriteConcernError deserializes from a server reply");
        MongoError::from(MongoErrorKind::Write(
            mongodb::error::WriteFailure::WriteConcernError(concern),
        ))
    }

    #[test]
    fn a_write_concern_error_is_an_unknown_commit_result_whatever_its_label() {
        // Code 79 is outside the driver's label set, so it carries no label.
        let err = write_concern_error(79, "UnknownReplWriteConcern");
        assert!(!err.contains_label(UNKNOWN_TRANSACTION_COMMIT_RESULT));
        assert!(!err.contains_label(TRANSIENT_TRANSACTION_ERROR));
        assert_eq!(
            classify_commit_failure(&err, false),
            CommitFailure::UnknownResult
        );
        // The same error is just as unknown on a later commit.
        assert_eq!(
            classify_commit_failure(&err, true),
            CommitFailure::UnknownResult
        );
        // A write-concern error outranks every label (pure form: a
        // transient-labelled one cannot be built through the driver's API).
        for earlier in [false, true] {
            for transient in [false, true] {
                for unknown in [false, true] {
                    assert_eq!(
                        classify_commit_signals(transient, unknown, false, true, earlier),
                        CommitFailure::UnknownResult,
                        "transient={transient} unknown={unknown} earlier={earlier}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_commit_failure_is_classified_by_its_labels_and_history() {
        use CommitFailure::*;
        // (transient, unknown-label, earlier-unknown) -> verdict, no write concern.
        let cases = [
            ((false, false, false), RolledBack),
            ((true, false, false), TransientAbort),
            ((false, true, false), UnknownResult),
            // Both labels never co-occur from the driver; the abort wins.
            ((true, true, false), TransientAbort),
            // After an unknown commit nothing may be replayed or called rolled back.
            ((false, false, true), StillUnknown),
            ((true, false, true), StillUnknown),
            ((true, true, true), StillUnknown),
            // ...but another unknown result is still just a commit to retry.
            ((false, true, true), UnknownResult),
        ];
        for ((transient, unknown, earlier), expected) in cases {
            assert_eq!(
                classify_commit_signals(transient, unknown, false, false, earlier),
                expected,
                "transient={transient} unknown={unknown} earlier={earlier}"
            );
        }
    }

    /// #1700: code 365 is read as a transient abort only where no stronger
    /// signal says otherwise.
    #[test]
    fn code_365_is_a_transient_abort_unless_a_stronger_signal_says_otherwise() {
        use CommitFailure::*;
        // (unknown-label, write-concern, earlier-unknown) -> verdict, with 365.
        let cases = [
            ((false, false, false), TransientAbort),
            ((false, false, true), StillUnknown),
            // An explicit unknown-result label keeps the commit-only path...
            ((true, false, false), UnknownResult),
            ((true, false, true), UnknownResult),
            // ...and so does a write-concern error, which always applied.
            ((false, true, false), UnknownResult),
            ((false, true, true), UnknownResult),
            ((true, true, false), UnknownResult),
        ];
        for ((unknown, write_concern, earlier), expected) in cases {
            assert_eq!(
                classify_commit_signals(false, unknown, true, write_concern, earlier),
                expected,
                "unknown={unknown} write_concern={write_concern} earlier={earlier}"
            );
        }
    }

    #[test]
    fn a_plain_commit_failure_is_a_rollback_only_while_no_commit_is_unknown() {
        let interrupted = command_error(11601, "Interrupted");
        assert_eq!(
            classify_commit_failure(&interrupted, false),
            CommitFailure::RolledBack
        );
        assert_eq!(
            classify_commit_failure(&interrupted, true),
            CommitFailure::StillUnknown
        );
        let client_side = MongoError::custom("boom");
        assert_eq!(
            classify_commit_failure(&client_side, false),
            CommitFailure::RolledBack
        );
        assert_eq!(
            classify_commit_failure(&client_side, true),
            CommitFailure::StillUnknown
        );
    }

    /// #1700: the eviction rollback the 0.2.4 benchmark saw at commit, "oldest
    /// pinned transaction ID rolled back for eviction": code 365
    /// (`TemporarilyUnavailable`) and no `TransientTransactionError` label. The
    /// literal is deliberate; it pins the number the server sends.
    fn temporarily_unavailable() -> MongoError {
        let err = command_error(365, "TemporarilyUnavailable");
        assert!(err.labels().is_empty(), "the server sent no label");
        err
    }

    /// #1991: the commit failure of the issue's log, `Error code 388
    /// (TransactionTooLargeForCache) ... labels: {}`: code 388 with no label.
    /// The literal is deliberate; it pins the number the server sends.
    fn commit_too_large_for_cache() -> MongoError {
        let err = command_error_with_message(
            388,
            "TransactionTooLargeForCache",
            "WiredTigerRecordStore::insertRecord -31800: transaction is too large and will \
             not fit in the storage engine cache",
        );
        assert!(err.labels().is_empty(), "the server sent no label");
        err
    }

    #[test]
    fn an_unlabelled_commit_failure_with_code_365_is_a_transient_abort() {
        let err = temporarily_unavailable();
        assert_eq!(
            classify_commit_failure(&err, false),
            CommitFailure::TransientAbort
        );
        // Once a commit's outcome is unknown, a replay could store the bundle
        // twice: it stays unknown, as for any transient-labelled failure.
        assert_eq!(
            classify_commit_failure(&err, true),
            CommitFailure::StillUnknown
        );
    }

    #[test]
    fn the_commit_loop_hands_a_code_365_commit_failure_back_for_a_replay() {
        let steps = drive_commit(vec![temporarily_unavailable()]);
        assert_eq!(steps.len(), 1);
        match stopped_with(&steps[0]) {
            BundleAttemptError::TransientAbort {
                at: FailedAt::Commit,
                code: Some(365),
                eviction: true,
                reason,
            } => assert!(reason.starts_with("Commit failed: "), "{reason}"),
            other => panic!("expected a transient abort at commit, got {other:?}"),
        }
    }

    #[test]
    fn a_code_365_commit_failure_after_an_unknown_commit_is_not_replayed() {
        let steps = drive_commit(vec![
            write_concern_error(79, "UnknownReplWriteConcern"),
            temporarily_unavailable(),
        ]);
        assert_eq!(steps.len(), 2);
        assert!(matches!(steps[0], CommitStep::RetryCommit));
        match stopped_with(&steps[1]) {
            BundleAttemptError::Failed(TransactionError::CommitOutcomeUnknown { .. }) => {}
            other => panic!("expected CommitOutcomeUnknown, got {other:?}"),
        }
    }

    #[test]
    fn an_unlabelled_code_388_commit_failure_is_too_large_for_cache_while_no_commit_is_unknown() {
        assert_eq!(
            classify_commit_failure(&commit_too_large_for_cache(), false),
            CommitFailure::TooLargeForCache
        );
        // An earlier commit may have applied, so the outcome stays unknown
        // rather than reading as a rollback.
        assert_eq!(
            classify_commit_failure(&commit_too_large_for_cache(), true),
            CommitFailure::StillUnknown
        );
        // A write-concern error is reported after the commit applied, whatever
        // its code.
        let applied = write_concern_error(388, "TransactionTooLargeForCache");
        for earlier in [false, true] {
            assert_eq!(
                classify_commit_failure(&applied, earlier),
                CommitFailure::UnknownResult
            );
        }
    }

    #[test]
    fn code_388_at_commit_decides_only_verdicts_that_say_nothing_was_applied() {
        use CommitFailure::*;
        // (transient label, unknown-result label, write concern, earlier unknown)
        let table = [
            ((false, false, false, false), TooLargeForCache),
            ((true, false, false, false), TooLargeForCache),
            ((true, true, false, false), TooLargeForCache),
            ((false, true, false, false), UnknownResult),
            ((false, true, false, true), UnknownResult),
            ((false, false, false, true), StillUnknown),
            ((true, false, false, true), StillUnknown),
            ((true, true, false, true), StillUnknown),
        ];
        for ((t, u, wc, e), expected) in table {
            assert_eq!(
                too_large_for_cache_at_commit(classify_commit_signals(t, u, false, wc, e)),
                expected,
                "transient={t} unknown={u} write_concern={wc} earlier={e}"
            );
        }
        for t in [false, true] {
            for u in [false, true] {
                for e in [false, true] {
                    assert_eq!(
                        too_large_for_cache_at_commit(classify_commit_signals(
                            t, u, false, true, e
                        )),
                        UnknownResult,
                        "a write-concern error is unknown: transient={t} unknown={u} earlier={e}"
                    );
                }
            }
        }
        assert_eq!(too_large_for_cache_at_commit(RolledBack), TooLargeForCache);
        assert_eq!(
            too_large_for_cache_at_commit(TransientAbort),
            TooLargeForCache
        );
        assert_eq!(too_large_for_cache_at_commit(UnknownResult), UnknownResult);
        assert_eq!(too_large_for_cache_at_commit(StillUnknown), StillUnknown);
    }

    #[test]
    fn the_commit_loop_ends_a_code_388_commit_failure_at_once_as_too_large_for_cache() {
        let steps = drive_commit(vec![
            commit_too_large_for_cache(),
            commit_too_large_for_cache(),
            commit_too_large_for_cache(),
        ]);
        assert_eq!(steps.len(), 1, "the commit is not re-sent");
        match stopped_with(&steps[0]) {
            BundleAttemptError::Failed(TransactionError::TooLargeForCache {
                cause,
                entries,
                reason,
            }) => {
                assert_eq!(
                    *cause,
                    TooLargeForCacheCause::WriteSetTooLarge,
                    "a commit-time 388 is the write-set cause"
                );
                assert_eq!(*entries, DRIVEN_BUNDLE_ENTRIES);
                assert!(reason.starts_with("Commit failed: "), "{reason}");
                assert!(reason.contains("388"), "{reason}");
                assert!(reason.contains("TransactionTooLargeForCache"), "{reason}");
            }
            other => panic!("expected TooLargeForCache, got {other:?}"),
        }

        // After an earlier unknown commit the 388 does not read as a rollback.
        let steps = drive_commit(vec![
            write_concern_error(79, "UnknownReplWriteConcern"),
            commit_too_large_for_cache(),
        ]);
        assert_eq!(steps.len(), 2);
        assert!(matches!(steps[0], CommitStep::RetryCommit));
        match stopped_with(&steps[1]) {
            BundleAttemptError::Failed(TransactionError::CommitOutcomeUnknown { reason }) => {
                assert!(reason.contains("unknown"), "{reason}");
            }
            other => panic!("expected CommitOutcomeUnknown, got {other:?}"),
        }
    }

    /// The entry count [`drive_commit`] runs its commits for: the 6,135-entry
    /// Synthea Bundle of #1991.
    const DRIVEN_BUNDLE_ENTRIES: usize = 6135;

    /// Runs `failures` through a fresh [`CommitAttempts`], as the commit loop
    /// does, and returns what it decided at each one.
    fn drive_commit(failures: Vec<MongoError>) -> Vec<CommitStep> {
        let mut attempts = CommitAttempts::new(DRIVEN_BUNDLE_ENTRIES);
        let mut steps = Vec::new();
        for failure in failures {
            let step = attempts.after_failure(&failure);
            let stop = matches!(step, CommitStep::Stop(_));
            steps.push(step);
            if stop {
                break;
            }
        }
        steps
    }

    fn stopped_with(step: &CommitStep) -> &BundleAttemptError {
        match step {
            CommitStep::Stop(error) => error,
            CommitStep::RetryCommit => panic!("expected the commit loop to stop"),
        }
    }

    #[test]
    fn a_commit_that_stays_unknown_is_retried_twice_then_reported_unknown() {
        let wc = || write_concern_error(79, "UnknownReplWriteConcern");
        let steps = drive_commit(vec![wc(), wc(), wc()]);
        assert_eq!(steps.len(), 3);
        assert!(matches!(steps[0], CommitStep::RetryCommit));
        assert!(matches!(steps[1], CommitStep::RetryCommit));
        match stopped_with(&steps[2]) {
            BundleAttemptError::Failed(TransactionError::CommitOutcomeUnknown { reason }) => {
                assert!(reason.contains("3 attempts"), "{reason}");
            }
            other => panic!("expected CommitOutcomeUnknown, got {other:?}"),
        }
    }

    /// The first commit's outcome is unknown; the retry then fails some other
    /// way (the server interrupted it, or the client could not send it). The
    /// first may still have applied, so the answer is `CommitOutcomeUnknown` —
    /// the false `RolledBack` this used to give told a client whose bundle was
    /// stored that nothing was applied.
    #[test]
    fn a_later_non_transient_commit_failure_stays_unknown_not_rolled_back() {
        let later_failures = [
            command_error(11601, "Interrupted"),
            MongoError::custom("client-side failure"),
            MongoError::from(std::io::Error::from(std::io::ErrorKind::ConnectionReset)),
        ];
        for later in later_failures {
            let steps = drive_commit(vec![
                write_concern_error(79, "UnknownReplWriteConcern"),
                later,
            ]);
            assert_eq!(steps.len(), 2);
            assert!(matches!(steps[0], CommitStep::RetryCommit));
            match stopped_with(&steps[1]) {
                BundleAttemptError::Failed(TransactionError::CommitOutcomeUnknown { reason }) => {
                    assert!(reason.contains("unknown"), "{reason}");
                }
                other => panic!("expected CommitOutcomeUnknown, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_first_commit_failure_that_is_not_unknown_is_a_rollback() {
        let steps = drive_commit(vec![command_error(11601, "Interrupted")]);
        assert_eq!(steps.len(), 1);
        match stopped_with(&steps[0]) {
            BundleAttemptError::Failed(TransactionError::RolledBack { reason }) => {
                assert!(reason.starts_with("Commit failed: "), "{reason}");
            }
            other => panic!("expected RolledBack, got {other:?}"),
        }
    }

    #[test]
    fn keeping_the_source_does_not_change_the_message() {
        let driver = command_error(WRITE_CONFLICT_CODE, "WriteConflict");
        let before = internal_error(format!(
            "Failed to insert resource in transaction: {}",
            driver
        ));
        let after = internal_driver_error("Failed to insert resource in transaction", driver);
        assert_eq!(before.to_string(), after.to_string());
        assert!(
            std::error::Error::source(&after).is_some(),
            "the typed error survives as the source"
        );
    }

    // --- The longer budget of a catalog-change or lock-timeout abort (#2267) ---

    /// The part of the message of the catalog-change `WriteConflict` mongod 7.0
    /// sends when an index build changes a collection under a transaction.
    const CATALOG_112: &str = "Caused by :: Unable to write to collection 'db.resources' due to catalog changes; please retry the operation :: Please retry your operation or multi-document transaction.";

    /// [`insert_many_error_with_labels`] with one label.
    ///
    /// The driver offers no public way to attach an error label to a command or
    /// a write error. It does copy the labels of an `InsertMany` error's
    /// `writeConcernError` onto the error (mongodb 3.7 `error.rs`; the tests of
    /// `retry.rs` rely on it), and that is the only way to put a label on a
    /// constructed error. A real write does not arrive in this shape with a
    /// catalog-change `WriteConflict` and a write-concern error together; the
    /// loop under test reads only the code, the message and the labels.
    fn labelled_insert_many_error(code: i32, errmsg: &str, label: &str) -> MongoError {
        insert_many_error_with_labels(code, errmsg, &[label])
    }

    fn insert_many_error_with_labels(code: i32, errmsg: &str, labels: &[&str]) -> MongoError {
        let insert_many: mongodb::error::InsertManyError = bson::from_document(doc! {
            "writeErrors": [{ "index": 0, "code": code, "errmsg": errmsg }],
            "writeConcernError": {
                "code": 64,
                "errmsg": "carries the label",
                "errorLabels": labels.to_vec(),
            },
        })
        .expect("an InsertManyError deserializes from a server reply");
        MongoError::from(MongoErrorKind::InsertMany(insert_many))
    }

    /// A `LockTimeout` or any other failed command with `code`, as a per-write
    /// error.
    fn write_failure(code: i32, errmsg: &str) -> MongoError {
        let write: mongodb::error::WriteError = bson::from_document(doc! {
            "code": code,
            "codeName": "Test",
            "errmsg": errmsg,
        })
        .expect("a WriteError deserializes from a server reply");
        MongoError::from(MongoErrorKind::Write(
            mongodb::error::WriteFailure::WriteError(write),
        ))
    }

    /// Runs [`replay_aborted_writes`] for a `what` write whose every attempt
    /// fails with `abort(attempt)`, `attempt` counting from 1, until `abort`
    /// returns `None`, which commits. Returns the result and the attempts made.
    /// Under a paused clock the pauses cost no real time; only counts are
    /// asserted, never elapsed time.
    async fn replay_with(
        what: &str,
        mut abort: impl FnMut(u32) -> Option<StorageError>,
    ) -> (StorageResult<&'static str>, u32) {
        let mut attempts = 0;
        let result = replay_aborted_writes(what, || {
            attempts += 1;
            std::future::ready(match abort(attempts) {
                Some(err) => Err(err),
                None => Ok("committed"),
            })
        })
        .await;
        (result, attempts)
    }

    fn assert_gave_up_after(result: &StorageResult<&'static str>, what: &str, attempts: u32) {
        let Err(StorageError::Backend(BackendError::Unavailable { message, .. })) = result else {
            panic!("expected Unavailable, got {result:?}");
        };
        assert_eq!(
            *message,
            format!("The {what} was aborted by the database {attempts} times; retry the request")
        );
        assert!(
            !message.contains("112")
                && !message.contains("WriteConflict")
                && !message.contains("246")
                && !message.contains("SnapshotUnavailable")
                && !message.contains("LockTimeout")
                && !message.contains("catalog"),
            "the client-facing message leaves the driver error to the log: {message}"
        );
    }

    #[test]
    fn only_a_catalog_change_snapshot_unavailable_or_lock_timeout_gets_the_longer_budget() {
        let label = mongodb::error::TRANSIENT_TRANSACTION_ERROR;
        let cases = [
            (
                "a catalog-change 112 as a failed command",
                command_error_with_message(WRITE_CONFLICT_CODE, "WriteConflict", CATALOG_112),
                true,
            ),
            (
                "a catalog-change 112 as a per-write error",
                write_conflict_write_error(CATALOG_112),
                true,
            ),
            (
                "a catalog-change 112 in an insert-many",
                labelled_insert_many_error(WRITE_CONFLICT_CODE, CATALOG_112, label),
                true,
            ),
            (
                "SnapshotUnavailable as a failed command",
                command_error(246, "SnapshotUnavailable"),
                true,
            ),
            (
                "SnapshotUnavailable in an insert-many",
                labelled_insert_many_error(246, "Unable to read from a snapshot", label),
                true,
            ),
            (
                "LockTimeout as a failed command",
                command_error(24, "LockTimeout"),
                true,
            ),
            (
                "LockTimeout as a per-write error",
                write_failure(24, "Unable to acquire lock"),
                true,
            ),
            (
                "LockTimeout in an insert-many",
                labelled_insert_many_error(24, "Unable to acquire lock", label),
                true,
            ),
            (
                "a plain 112, which another write of the same id can raise (#2300)",
                command_error(WRITE_CONFLICT_CODE, "WriteConflict"),
                false,
            ),
            (
                "a plain 112 in an insert-many",
                labelled_insert_many_error(
                    WRITE_CONFLICT_CODE,
                    "Write conflict during plan execution",
                    label,
                ),
                false,
            ),
            ("StaleConfig", command_error(13388, "StaleConfig"), false),
            (
                "TemporarilyUnavailable (365)",
                command_error(365, "TemporarilyUnavailable"),
                false,
            ),
            (
                "an eviction 112 as a failed command",
                command_error_with_message(WRITE_CONFLICT_CODE, "WriteConflict", EVICTION_112),
                false,
            ),
            (
                "an eviction 112 in an insert-many",
                labelled_insert_many_error(WRITE_CONFLICT_CODE, EVICTION_112, label),
                false,
            ),
            (
                "TransactionTooLargeForCache",
                too_large_write_error(),
                false,
            ),
            ("not a server error", MongoError::custom("boom"), false),
        ];
        for (what, driver, expected) in cases {
            assert_eq!(is_catalog_or_lock_abort(&driver), expected, "{what}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_catalog_change_that_never_ends_is_given_twelve_attempts_before_the_503() {
        let (result, attempts) = replay_with("create", |_| {
            Some(internal_driver_error(
                "Failed to delete search index entries",
                labelled_insert_many_error(
                    WRITE_CONFLICT_CODE,
                    CATALOG_112,
                    mongodb::error::TRANSIENT_TRANSACTION_ERROR,
                ),
            ))
        })
        .await;
        assert_eq!(attempts, 12);
        assert_gave_up_after(&result, "create", 12);
    }

    #[tokio::test(start_paused = true)]
    async fn snapshot_unavailable_and_lock_timeout_are_given_twelve_attempts_too() {
        for code in [246, 24] {
            let (result, attempts) = replay_with("create", |_| {
                Some(internal_driver_error(
                    "Failed to insert resource history (session)",
                    labelled_insert_many_error(
                        code,
                        "an abort that time ends",
                        mongodb::error::TRANSIENT_TRANSACTION_ERROR,
                    ),
                ))
            })
            .await;
            assert_eq!(attempts, 12, "code {code}");
            assert_gave_up_after(&result, "create", 12);
        }
    }

    /// #2300: a plain `WriteConflict` on a create's resource insert, which
    /// another write of the same id that stays uncommitted keeps raising, keeps
    /// the four attempts.
    #[tokio::test(start_paused = true)]
    async fn a_plain_write_conflict_in_a_replayed_step_keeps_four_attempts() {
        let (result, attempts) = replay_with("create", |_| {
            Some(in_replayed_step(
                ReplayedStep::ResourceInsert,
                internal_driver_error(
                    "Failed to insert resource (session)",
                    labelled_insert_many_error(
                        WRITE_CONFLICT_CODE,
                        "Write conflict during plan execution",
                        mongodb::error::TRANSIENT_TRANSACTION_ERROR,
                    ),
                ),
            ))
        })
        .await;
        assert_eq!(attempts, 4);
        assert_gave_up_after(&result, "create", 4);
    }

    #[tokio::test(start_paused = true)]
    async fn a_placement_change_keeps_four_attempts() {
        let (result, attempts) = replay_with("update", |_| {
            Some(internal_driver_error(
                "Failed to delete search index entries",
                labelled_insert_many_error(
                    13388,
                    "StaleConfig",
                    mongodb::error::TRANSIENT_TRANSACTION_ERROR,
                ),
            ))
        })
        .await;
        assert_eq!(attempts, 4);
        assert_gave_up_after(&result, "update", 4);
    }

    #[tokio::test(start_paused = true)]
    async fn a_write_that_outlasts_the_old_budget_commits_once_the_catalog_change_ends() {
        let (result, attempts) = replay_with("create", |attempt| {
            (attempt <= 5).then(|| {
                internal_driver_error(
                    "Failed to delete search index entries",
                    labelled_insert_many_error(
                        WRITE_CONFLICT_CODE,
                        CATALOG_112,
                        mongodb::error::TRANSIENT_TRANSACTION_ERROR,
                    ),
                )
            })
        })
        .await;
        assert_eq!(result.expect("the sixth attempt commits"), "committed");
        assert_eq!(attempts, 6);
    }

    /// The class of the most recent abort decides: after the fourth attempt an
    /// abort that is not a catalog change or lock timeout ends the write at once.
    #[tokio::test(start_paused = true)]
    async fn a_placement_change_after_the_fourth_attempt_ends_a_catalog_change_run() {
        let (result, attempts) = replay_with("create", |attempt| {
            Some(internal_driver_error(
                "Failed to delete search index entries",
                if attempt <= 5 {
                    labelled_insert_many_error(
                        WRITE_CONFLICT_CODE,
                        CATALOG_112,
                        mongodb::error::TRANSIENT_TRANSACTION_ERROR,
                    )
                } else {
                    labelled_insert_many_error(
                        13388,
                        "StaleConfig",
                        mongodb::error::TRANSIENT_TRANSACTION_ERROR,
                    )
                },
            ))
        })
        .await;
        assert_eq!(attempts, 6);
        assert_gave_up_after(&result, "create", 6);
    }

    /// A commit whose outcome is unknown is never run again, whatever its
    /// message says: the write may have applied.
    #[tokio::test(start_paused = true)]
    async fn an_unknown_commit_result_on_catalog_text_is_not_run_again() {
        let (result, attempts) = replay_with("create", |_| {
            Some(in_replayed_step(
                ReplayedStep::Commit,
                internal_driver_error(
                    "Failed to commit MongoDB transaction after create",
                    insert_many_error_with_labels(
                        WRITE_CONFLICT_CODE,
                        CATALOG_112,
                        &[
                            mongodb::error::TRANSIENT_TRANSACTION_ERROR,
                            mongodb::error::UNKNOWN_TRANSACTION_COMMIT_RESULT,
                        ],
                    ),
                ),
            ))
        })
        .await;
        assert_eq!(attempts, 1);
        let Err(err) = result else {
            panic!("an unknown commit does not commit");
        };
        assert!(
            !matches!(err, StorageError::Backend(BackendError::Unavailable { .. })),
            "the error passes through as it was, not as a retryable 503: {err:?}"
        );
        assert!(
            err.to_string()
                .contains("Failed to commit MongoDB transaction"),
            "{err}"
        );
    }

    /// An eviction rollback stays a 503 with no second attempt (#1895), even
    /// when its message also names a catalog change.
    #[tokio::test(start_paused = true)]
    async fn an_eviction_rollback_naming_a_catalog_change_is_not_run_again() {
        let message = format!("{CATALOG_112} {EVICTION_112}");
        let (result, attempts) = replay_with("create", |_| {
            Some(internal_driver_error(
                "Failed to delete search index entries",
                labelled_insert_many_error(
                    WRITE_CONFLICT_CODE,
                    &message,
                    mongodb::error::TRANSIENT_TRANSACTION_ERROR,
                ),
            ))
        })
        .await;
        assert_eq!(attempts, 1);
        let Err(StorageError::Backend(BackendError::Unavailable { message, .. })) = result else {
            panic!("expected Unavailable, got {result:?}");
        };
        assert_eq!(
            message,
            "The create was rolled back by the database under cache pressure; retry the request"
        );
    }

    /// `single_write_deadline`: a write with no time left until its deadline
    /// gets the four attempts and nothing more, and one with a far deadline
    /// gets all twelve.
    #[tokio::test(start_paused = true)]
    async fn the_write_deadline_bounds_the_extra_attempts() {
        let catalog_abort = |_attempt: u32| {
            Some(internal_driver_error(
                "Failed to delete search index entries",
                labelled_insert_many_error(
                    WRITE_CONFLICT_CODE,
                    CATALOG_112,
                    mongodb::error::TRANSIENT_TRANSACTION_ERROR,
                ),
            ))
        };
        let (result, attempts) = commit_deadline::single_write_scope(
            Some(std::time::Duration::ZERO),
            replay_with("create", catalog_abort),
        )
        .await;
        assert_eq!(attempts, 4);
        assert_gave_up_after(&result, "create", 4);

        let (result, attempts) = commit_deadline::single_write_scope(
            Some(std::time::Duration::from_secs(3600)),
            replay_with("create", catalog_abort),
        )
        .await;
        assert_eq!(attempts, 12);
        assert_gave_up_after(&result, "create", 12);
    }
}

/// #1975: what a Bundle transaction stages for a create, read from the staged
/// documents without a server (the client connects lazily and is never used).
#[cfg(test)]
mod deferred_create_tests {
    use super::*;
    use crate::backends::mongodb::MongoBackendConfig;
    use crate::tenant::{TenantId, TenantPermissions};

    /// A backend with the repo's SearchParameter files, so the extraction has
    /// parameters to find absent, on a connection string that can never reach a
    /// server (see `reindex_prefetch_tests::unreachable_config`).
    fn backend() -> MongoBackend {
        MongoBackend::new(MongoBackendConfig {
            connection_string: "mongodb://127.0.0.1:1".to_string(),
            server_selection_timeout_ms: Some(500),
            data_dir: Some(std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data")),
            ..Default::default()
        })
        .expect("lazy client")
    }

    /// Stages one Patient create into `writes` and returns the staged create
    /// and the id it was given.
    fn stage_patient(backend: &MongoBackend, writes: &mut BundleWrites) -> (StagedCreate, String) {
        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let stored = backend
            .create_resource_in_bundle_transaction(
                0,
                &tenant,
                "Patient",
                serde_json::json!({"resourceType": "Patient", "name": [{"family": "X"}]}),
                helios_fhir::FhirVersion::default(),
                writes,
            )
            .expect("a create stages");
        let mut staged = writes.creates.take();
        assert_eq!(staged.len(), 1);
        (staged.remove(0), stored.id().to_string())
    }

    fn deferral(inline_types: &[&str]) -> BundleDeferral {
        BundleDeferral {
            bundle_id: "b1".to_string(),
            inline_types: inline_types.iter().map(|name| name.to_string()).collect(),
        }
    }

    #[test]
    fn a_deferred_create_stages_its_document_without_missing_metadata() {
        let backend = backend();
        let deferral = deferral(&[]);
        let mut writes = BundleWrites::new(Some(&deferral));
        let (staged, id) = stage_patient(&backend, &mut writes);

        assert_eq!(
            staged.resource.get_str(SEARCH_ROWS_PENDING_FIELD),
            Ok("b1"),
            "the marker names the Bundle"
        );
        assert!(
            !staged.resource.contains_key("missing_params"),
            "the batch writes missing_params with the rows: {:?}",
            staged.resource
        );
        assert!(
            !staged.resource.contains_key("missing_params_fp"),
            "the batch writes the fingerprint with the rows: {:?}",
            staged.resource
        );
        assert!(
            staged.rows.is_none(),
            "no rows are written in the transaction"
        );
        assert!(
            !staged.history.contains_key(SEARCH_ROWS_PENDING_FIELD)
                && !staged.history.contains_key("missing_params"),
            "the history document carries neither: {:?}",
            staged.history
        );
        let deferred = writes.deferred.as_ref().expect("a deferred set");
        assert_eq!(deferred.refs(), [("Patient".to_string(), id)]);
    }

    #[test]
    fn an_inline_create_stages_its_missing_metadata() {
        let backend = backend();

        // A Bundle below the threshold defers nothing.
        let mut writes = BundleWrites::new(None);
        let (staged, _) = stage_patient(&backend, &mut writes);
        assert!(
            staged.resource.contains_key("missing_params"),
            "{:?}",
            staged.resource
        );
        assert!(!staged.resource.contains_key(SEARCH_ROWS_PENDING_FIELD));
        assert!(staged.rows.is_some());

        // So does a type a deferred Bundle keeps inline for its `ifNoneExist`.
        let deferral = deferral(&["Patient"]);
        let mut writes = BundleWrites::new(Some(&deferral));
        let (staged, _) = stage_patient(&backend, &mut writes);
        assert!(
            staged.resource.contains_key("missing_params"),
            "{:?}",
            staged.resource
        );
        assert!(!staged.resource.contains_key(SEARCH_ROWS_PENDING_FIELD));
        assert!(staged.rows.is_some());
        assert!(
            writes.deferred.as_ref().expect("a deferred set").is_empty(),
            "an inline type is not noted for the post-commit step"
        );
    }
}

/// #2258: a single-resource write's topology check, session and transaction
/// start. A failure of any of them ends the write; only a successful `hello`
/// that names neither a replica set nor a mongos lets it run without a
/// transaction. The first tests need no server; the last one reaches a server
/// that is not there.
#[cfg(test)]
mod single_write_topology_tests {
    use super::*;
    use crate::backends::mongodb::MongoBackendConfig;
    use crate::tenant::{TenantId, TenantPermissions};

    /// A driver error for a server-side command failure with `code`, as the
    /// driver builds it from an error reply.
    fn command_error(code: i32, code_name: &str) -> MongoError {
        let command: mongodb::error::CommandError = bson::from_document(doc! {
            "code": code,
            "codeName": code_name,
            "errmsg": "Failing command via 'failCommand' failpoint",
        })
        .expect("a CommandError deserializes from a server error reply");
        MongoError::from(MongoErrorKind::Command(command))
    }

    /// A dropped connection: the driver's transient network failure.
    fn io_error() -> MongoError {
        MongoError::from(std::io::Error::from(std::io::ErrorKind::ConnectionReset))
    }

    #[test]
    fn a_hello_reply_from_a_replica_set_member_or_a_mongos_is_transactional() {
        for reply in [
            doc! { "isWritablePrimary": true, "setName": "rs0", "ok": 1.0 },
            doc! { "secondary": true, "setName": "rs0", "ok": 1.0 },
            doc! { "isWritablePrimary": true, "msg": "isdbgrid", "ok": 1.0 },
        ] {
            assert_eq!(
                write_topology_from_hello(&reply),
                WriteTopology::Transactional,
                "{reply}"
            );
        }
    }

    #[test]
    fn a_hello_reply_with_neither_is_a_standalone_server() {
        for reply in [
            doc! { "isWritablePrimary": true, "maxWireVersion": 21, "ok": 1.0 },
            doc! { "msg": "other", "ok": 1.0 },
        ] {
            assert_eq!(
                write_topology_from_hello(&reply),
                WriteTopology::Standalone,
                "{reply}"
            );
        }
    }

    #[test]
    fn a_failed_topology_check_ends_the_write_and_is_never_a_standalone_answer() {
        // A dropped connection is transient: answered as retryable, with no
        // driver text in a message that can reach the client.
        match single_write_topology("update", Err(io_error())) {
            Err(StorageError::Backend(BackendError::Unavailable { message, .. })) => assert_eq!(
                message,
                "Failed to check the MongoDB topology before the update: the database is \
                 temporarily unavailable; retry the request"
            ),
            other => panic!("expected Unavailable, got {other:?}"),
        }

        // So is a server shutting down or stepping down (#2302).
        match single_write_topology("update", Err(command_error(91, "ShutdownInProgress"))) {
            Err(StorageError::Backend(BackendError::Unavailable { message, .. })) => assert_eq!(
                message,
                "Failed to check the MongoDB topology before the update: the database is \
                 temporarily unavailable; retry the request"
            ),
            other => panic!("expected Unavailable, got {other:?}"),
        }

        // Any other command error is not transient: an internal error that
        // keeps the driver error.
        let refused = single_write_topology("update", Err(command_error(8, "UnknownError")));
        match &refused {
            Err(StorageError::Backend(BackendError::Internal {
                message,
                source: Some(_),
                ..
            })) => assert!(
                message.starts_with("Failed to check the MongoDB topology before the update: "),
                "{message}"
            ),
            other => panic!("expected Internal with a source, got {other:?}"),
        }
        let refused = refused.unwrap_err();
        assert_eq!(
            kept_driver_error(&refused).and_then(driver_error_code),
            Some(8)
        );

        // A server deadline is a timeout.
        assert!(matches!(
            single_write_topology("update", Err(command_error(50, "MaxTimeMSExpired"))),
            Err(StorageError::Backend(BackendError::Timeout { .. }))
        ));

        // A successful reply decides, either way.
        assert_eq!(
            single_write_topology("update", Ok(doc! { "setName": "rs0" })).unwrap(),
            WriteTopology::Transactional
        );
        assert_eq!(
            single_write_topology("update", Ok(doc! { "isWritablePrimary": true })).unwrap(),
            WriteTopology::Standalone
        );
        assert_eq!(
            single_write_topology(
                "update",
                Ok(doc! { "isWritablePrimary": true, "isreplicaset": false, "ok": 1.0 })
            )
            .unwrap(),
            WriteTopology::Standalone
        );
        assert_eq!(
            single_write_topology(
                "update",
                Ok(doc! {
                    "isWritablePrimary": true,
                    "setName": "rs0",
                    "isreplicaset": true,
                    "ok": 1.0
                })
            )
            .unwrap(),
            WriteTopology::Transactional
        );

        // A `--replSet` member without a configuration yet answers
        // `isreplicaset: true` and no `setName`: it is not a standalone server,
        // so the write is refused as retryable.
        match single_write_topology(
            "update",
            Ok(doc! { "isWritablePrimary": false, "isreplicaset": true, "ok": 1.0 }),
        ) {
            Err(StorageError::Backend(BackendError::Unavailable { message, .. })) => {
                assert!(
                    message.starts_with("Failed to check the MongoDB topology before the update: "),
                    "{message}"
                );
                assert!(message.contains("replica-set member"), "{message}");
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }

    #[test]
    fn a_failed_session_or_transaction_start_is_unavailable_when_transient_and_internal_otherwise()
    {
        assert!(matches!(
            single_write_setup_error(
                "Failed to start a MongoDB session for the create",
                io_error()
            ),
            StorageError::Backend(BackendError::Unavailable { .. })
        ));
        assert!(matches!(
            single_write_setup_error(
                "Failed to start a MongoDB transaction for the create",
                command_error(10107, "NotWritablePrimary")
            ),
            StorageError::Backend(BackendError::Unavailable { .. })
        ));

        let aborted = single_write_setup_error(
            "Failed to start a MongoDB transaction for the create",
            command_error(251, "NoSuchTransaction"),
        );
        assert!(
            matches!(
                aborted,
                StorageError::Backend(BackendError::Internal {
                    source: Some(_),
                    ..
                })
            ),
            "{aborted:?}"
        );
        assert_eq!(
            kept_driver_error(&aborted).and_then(driver_error_code),
            Some(251)
        );

        assert!(matches!(
            single_write_setup_error(
                "Failed to start a MongoDB transaction for the create",
                MongoError::custom("misuse")
            ),
            StorageError::Backend(BackendError::Internal { .. })
        ));
    }

    /// #2410: a transaction Bundle's setup step is classified by the
    /// single-write rules, so for every error the two agree class by class:
    /// `Unavailable` is `Transient` after one attempt, `Timeout` is `Timeout`
    /// with the elapsed milliseconds, and `Internal` is `RolledBack` with the
    /// same message. The `start_session` branch cannot be reached with a real
    /// driver (it sends nothing), so this is where it is covered.
    #[test]
    fn a_failed_bundle_setup_step_is_classified_as_a_single_write_setup_step_is() {
        let context = "Failed to check the MongoDB topology before the transaction bundle";
        let elapsed = std::time::Duration::from_millis(7);

        let errors = [
            io_error(),
            command_error(91, "ShutdownInProgress"),
            command_error(10107, "NotWritablePrimary"),
            command_error(6, "HostUnreachable"),
            command_error(50, "MaxTimeMSExpired"),
            command_error(262, "ExceededTimeLimit"),
            command_error(8, "UnknownError"),
            command_error(251, "NoSuchTransaction"),
            MongoError::custom("misuse"),
        ];
        for err in errors {
            let single = single_write_setup_error(context, err.clone());
            let bundle = bundle_setup_error(context, err.clone(), elapsed);
            match (&single, &bundle) {
                (
                    StorageError::Backend(BackendError::Unavailable { message, .. }),
                    TransactionError::Transient {
                        attempts: 1,
                        reason,
                    },
                ) => assert_eq!(reason, message, "{err}"),
                (
                    StorageError::Backend(BackendError::Timeout { .. }),
                    TransactionError::Timeout { timeout_ms: 7 },
                ) => {}
                (
                    StorageError::Backend(BackendError::Internal { message, .. }),
                    TransactionError::RolledBack { reason },
                ) => {
                    assert_eq!(reason, message, "{err}");
                    assert!(reason.starts_with(&format!("{context}: ")), "{reason}");
                }
                _ => panic!("{err}: single write {single:?} but bundle {bundle:?}"),
            }
        }

        // One per class, so the table above cannot pass by matching nothing.
        match bundle_setup_error(context, io_error(), elapsed) {
            TransactionError::Transient {
                attempts: 1,
                reason,
            } => assert_eq!(
                reason,
                format!("{context}: the database is temporarily unavailable; retry the request")
            ),
            other => panic!("expected Transient, got {other:?}"),
        }
        assert!(matches!(
            bundle_setup_error(context, command_error(50, "MaxTimeMSExpired"), elapsed),
            TransactionError::Timeout { timeout_ms: 7 }
        ));
        assert!(matches!(
            bundle_setup_error(context, command_error(8, "UnknownError"), elapsed),
            TransactionError::RolledBack { .. }
        ));
    }

    /// The Bundle every lazy-backend test below runs: one `POST`.
    fn single_post_bundle() -> Vec<BundleEntry> {
        vec![BundleEntry {
            method: BundleMethod::Post,
            url: "Patient".to_string(),
            resource: Some(serde_json::json!({ "resourceType": "Patient" })),
            ..BundleEntry::default()
        }]
    }

    /// A lazy backend whose only server is not there.
    fn backend_without_a_server() -> MongoBackend {
        MongoBackend::new(MongoBackendConfig {
            connection_string: "mongodb://127.0.0.1:1/".to_string(),
            connect_timeout_ms: Some(200),
            server_selection_timeout_ms: Some(200),
            ..Default::default()
        })
        .expect("lazy client")
    }

    /// #2410: a fresh backend's Bundle asks `hello` first, and with no server
    /// to select that fails as a server selection. Before, it ended as
    /// `RolledBack` (`500`) with the driver text in the reason; now it is
    /// `Transient` after one attempt (`503` with `Retry-After`), as a Bundle on
    /// a warm backend is when its first command finds no usable server (#2308),
    /// and its reason carries no driver text. Nothing is kept.
    #[tokio::test]
    async fn a_transaction_bundle_topology_check_with_no_server_is_transient() {
        let backend = backend_without_a_server();
        let tenant = TenantContext::new(
            TenantId::new("bundle-check-no-server"),
            TenantPermissions::full_access(),
        );

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            backend.process_transaction(&tenant, single_post_bundle(), FhirVersion::default()),
        )
        .await
        .expect("answers after one server-selection timeout");

        match result {
            Err(TransactionError::Transient {
                attempts: 1,
                reason,
            }) => {
                assert!(
                    reason.starts_with(
                        "Failed to check the MongoDB topology before the transaction bundle: "
                    ),
                    "{reason}"
                );
                for driver_text in ["127.0.0.1", "Server selection"] {
                    assert!(!reason.contains(driver_text), "{reason}");
                }
            }
            other => panic!("expected Transient after one attempt, got {other:?}"),
        }
        assert!(!backend.write_topology.transactional_answer_kept());
    }

    /// #2308 and #2410: a failed transaction start forgets the kept answer.
    /// The answer kept here is synthetic, because the client never reached a
    /// server, and the hello is skipped. Which variant comes back depends on
    /// whether the driver's monitor has already failed its first check: then the
    /// driver refuses transactions client-side ("Transactions are not supported
    /// by this deployment", `RolledBack`); otherwise `start_transaction` selects
    /// a server and times out (`Transient`). This is inferred from mongodb 3.7
    /// `client/executor.rs` `transaction_support_status` and
    /// `sdam/description/topology.rs`. Either way the kept answer is forgotten.
    #[tokio::test]
    async fn a_transaction_bundle_whose_transaction_cannot_start_forgets_the_kept_answer() {
        let backend = backend_without_a_server();
        backend.write_topology.record(WriteTopology::Transactional);
        assert!(backend.write_topology.transactional_answer_kept());
        let tenant = TenantContext::new(
            TenantId::new("bundle-start-no-server"),
            TenantPermissions::full_access(),
        );

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            backend.process_transaction(&tenant, single_post_bundle(), FhirVersion::default()),
        )
        .await
        .expect("answers without hanging");
        eprintln!("#2410 transaction start without a server: {result:?}");

        match result {
            Err(TransactionError::Transient {
                attempts: 1,
                reason,
            })
            | Err(TransactionError::RolledBack { reason }) => assert!(
                reason.starts_with(
                    "Failed to start a MongoDB transaction for the transaction bundle: "
                ),
                "{reason}"
            ),
            other => panic!("expected Transient or RolledBack, got {other:?}"),
        }
        assert!(!backend.write_topology.transactional_answer_kept());
    }

    #[test]
    fn the_standalone_fallback_is_logged_once_per_backend_and_again_on_each_change() {
        use WriteTopology::{Standalone, Transactional};

        let memo = WriteTopologyMemo::default();
        let logged: Vec<Option<TopologyLog>> = [
            Transactional,
            Transactional,
            Standalone,
            Standalone,
            Transactional,
            Transactional,
            Standalone,
        ]
        .into_iter()
        .map(|now| topology_log(memo.record(now), now))
        .collect();
        assert_eq!(
            logged,
            [
                None,
                None,
                Some(TopologyLog::WritesWithoutTransactions),
                None,
                Some(TopologyLog::WritesInTransactionsAgain),
                None,
                Some(TopologyLog::WritesWithoutTransactions),
            ]
        );

        // A backend whose first answer is standalone logs it.
        let fresh = WriteTopologyMemo::default();
        assert_eq!(
            topology_log(fresh.record(Standalone), Standalone),
            Some(TopologyLog::WritesWithoutTransactions)
        );
    }

    /// Before, an unreachable server read as a failed `hello` and the write
    /// went ahead without a transaction, then failed in its first separate
    /// command as an `Internal` error; now the failed check itself ends the
    /// write as a retryable `Unavailable`.
    #[tokio::test]
    async fn every_single_resource_write_against_an_unreachable_server_is_unavailable() {
        let backend = MongoBackend::new(MongoBackendConfig {
            connection_string: "mongodb://127.0.0.1:1/".to_string(),
            connect_timeout_ms: Some(200),
            server_selection_timeout_ms: Some(200),
            ..Default::default()
        })
        .expect("lazy client");
        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let patient = serde_json::json!({ "resourceType": "Patient", "id": "p1" });
        let current = StoredResource::from_storage(
            "Patient",
            "p1",
            "1",
            TenantId::new("t1"),
            patient.clone(),
            Utc::now(),
            Utc::now(),
            None,
            FhirVersion::default(),
        );

        let outcomes = [
            (
                "create",
                backend
                    .create(&tenant, "Patient", patient.clone(), FhirVersion::default())
                    .await
                    .map(|_| ()),
            ),
            (
                "update",
                backend
                    .update(&tenant, &current, patient.clone())
                    .await
                    .map(|_| ()),
            ),
            ("delete", backend.delete(&tenant, "Patient", "p1").await),
            (
                "restore",
                backend
                    .restore_deleted(&tenant, "Patient", "p1", patient.clone())
                    .await
                    .map(|_| ()),
            ),
        ];
        for (what, outcome) in outcomes {
            match outcome {
                Err(StorageError::Backend(BackendError::Unavailable { message, .. })) => {
                    assert!(
                        message.contains("topology") && message.contains(what),
                        "{what}: {message}"
                    );
                }
                other => panic!("{what}: expected Unavailable, got {other:?}"),
            }
        }
    }

    /// A write-concern failure, as the driver builds it from a reply that
    /// carries `writeConcernError`: an unknown commit result without a label.
    fn write_concern_error(code: i32, code_name: &str) -> MongoError {
        let concern: mongodb::error::WriteConcernError = bson::from_document(doc! {
            "code": code,
            "codeName": code_name,
            "errmsg": "write concern not satisfied",
        })
        .expect("a WriteConcernError deserializes from a server reply");
        MongoError::from(MongoErrorKind::Write(
            mongodb::error::WriteFailure::WriteConcernError(concern),
        ))
    }

    /// #2308: only a transactional answer is kept. A standalone one is
    /// remembered for the log lines and never lets a write skip its check.
    #[test]
    fn a_transactional_answer_is_kept_and_a_standalone_one_never_is() {
        use WriteTopology::{Standalone, Transactional};

        let memo = WriteTopologyMemo::default();
        assert!(!memo.transactional_answer_kept(), "no answer yet");

        memo.record(Transactional);
        assert!(memo.transactional_answer_kept());

        memo.record(Standalone);
        assert!(
            !memo.transactional_answer_kept(),
            "a standalone answer replaces a kept transactional one"
        );

        memo.record(Transactional);
        assert!(
            memo.forget_transactional_answer(),
            "there was one to forget"
        );
        assert!(!memo.transactional_answer_kept());
        assert!(
            !memo.forget_transactional_answer(),
            "nothing left to forget"
        );

        memo.record(Standalone);
        assert!(
            !memo.forget_transactional_answer(),
            "a standalone answer was never kept"
        );
        assert!(!memo.transactional_answer_kept());
    }

    /// A forgotten answer reads as none, so a standalone answer after it is
    /// logged again, as for a backend that has not asked yet.
    #[test]
    fn a_forgotten_answer_logs_the_standalone_fallback_again() {
        use WriteTopology::{Standalone, Transactional};

        let memo = WriteTopologyMemo::default();
        memo.record(Transactional);
        assert!(memo.forget_transactional_answer());
        assert_eq!(
            topology_log(memo.record(Standalone), Standalone),
            Some(TopologyLog::WritesWithoutTransactions)
        );
    }

    #[test]
    fn illegal_operation_is_a_refused_transaction_wherever_the_driver_error_is_kept() {
        assert!(refuses_transactions(&command_error(20, "IllegalOperation")));
        for (code, name) in [
            (112, "WriteConflict"),
            (8, "UnknownError"),
            (251, "NoSuchTransaction"),
        ] {
            assert!(!refuses_transactions(&command_error(code, name)), "{code}");
        }

        assert!(
            transactions_refused(&internal_driver_error(
                "x",
                command_error(20, "IllegalOperation")
            ))
            .is_some()
        );
        assert!(
            transactions_refused(&read_driver_error(
                "x",
                command_error(20, "IllegalOperation")
            ))
            .is_some()
        );
        // A commit whose outcome is unknown carries no driver error, and an
        // error that stringified the driver's has none to match.
        assert!(
            transactions_refused(&StorageError::Transaction(
                TransactionError::CommitOutcomeUnknown {
                    reason: "r".to_string()
                }
            ))
            .is_none()
        );
        assert!(transactions_refused(&internal_error("x".to_string())).is_none());
    }

    #[test]
    fn a_refused_transaction_ends_a_bundle_attempt_as_refused() {
        let refused = || internal_driver_error("x", command_error(20, "IllegalOperation"));

        assert!(matches!(
            entry_attempt_error(3, 10, &refused()),
            BundleAttemptError::TransactionsRefused {
                at: FailedAt::Entry(3),
                ..
            }
        ));
        assert!(matches!(
            ledger_attempt_error(10, &refused()),
            BundleAttemptError::TransactionsRefused {
                at: FailedAt::Ledger,
                ..
            }
        ));
        assert!(matches!(
            CommitAttempts::new(10).after_failure(&command_error(20, "IllegalOperation")),
            CommitStep::Stop(BundleAttemptError::TransactionsRefused {
                at: FailedAt::Commit,
                ..
            })
        ));

        // A refusal after a commit with an unknown result stays unknown: the
        // earlier commit may have applied.
        let mut commit = CommitAttempts::new(10);
        assert!(matches!(
            commit.after_failure(&write_concern_error(79, "UnknownReplWriteConcern")),
            CommitStep::RetryCommit
        ));
        assert!(matches!(
            commit.after_failure(&command_error(20, "IllegalOperation")),
            CommitStep::Stop(BundleAttemptError::Failed(
                TransactionError::CommitOutcomeUnknown { .. }
            ))
        ));

        // Any other server failure is still the entry's.
        let other = internal_driver_error("x", command_error(8, "UnknownError"));
        assert!(matches!(
            entry_attempt_error(3, 10, &other),
            BundleAttemptError::Failed(TransactionError::BundleError { .. })
        ));
    }

    /// #2308: with a transactional answer kept, a write sends no `hello`, so
    /// against a server that is gone the failure is the transaction start's (no
    /// command is sent, but the driver selects a server first) and not the
    /// check's, and that failure forgets the kept answer, so the next write
    /// asks.
    ///
    /// It relies on mongodb 3.7's `start_transaction` selecting a server while
    /// the client's transaction support is still undetermined
    /// (`client/executor.rs`, `transaction_support_status`): a fresh client has
    /// not heard from any server, so the start fails at server selection. A
    /// client that has seen a server does not select there (see
    /// `single_write_topology::a_write_that_finds_no_usable_server_is_unavailable_at_once`).
    #[tokio::test]
    async fn a_kept_answer_skips_the_check_and_a_failed_transaction_start_forgets_it() {
        let backend = MongoBackend::new(MongoBackendConfig {
            connection_string: "mongodb://127.0.0.1:1/".to_string(),
            connect_timeout_ms: Some(200),
            server_selection_timeout_ms: Some(200),
            ..Default::default()
        })
        .expect("lazy client");
        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let patient = serde_json::json!({ "resourceType": "Patient", "id": "p1" });
        backend.write_topology.record(WriteTopology::Transactional);

        match backend
            .create(&tenant, "Patient", patient.clone(), FhirVersion::default())
            .await
        {
            Err(StorageError::Backend(BackendError::Unavailable { message, .. })) => {
                assert!(
                    message.starts_with("Failed to start a MongoDB transaction for the create"),
                    "{message}"
                );
                assert!(!message.contains("topology"), "{message}");
            }
            other => panic!("expected Unavailable from the transaction start, got {other:?}"),
        }
        assert!(
            !backend.write_topology.transactional_answer_kept(),
            "a transaction that could not start forgets the kept answer"
        );

        let current = StoredResource::from_storage(
            "Patient",
            "p1",
            "1",
            TenantId::new("t1"),
            patient.clone(),
            Utc::now(),
            Utc::now(),
            None,
            FhirVersion::default(),
        );
        match backend.update(&tenant, &current, patient).await {
            Err(StorageError::Backend(BackendError::Unavailable { message, .. })) => {
                assert!(
                    message.contains("topology") && message.contains("update"),
                    "the check runs again: {message}"
                );
            }
            other => panic!("expected Unavailable from the check, got {other:?}"),
        }
    }

    /// #2308: a failure with no usable server is told from the other driver
    /// errors, answered as `Unavailable` without driver text, forgets the kept
    /// answer, and ends a Bundle attempt as `NoUsableServer`.
    ///
    /// The error is a real one: a client pointed at a port nothing listens on.
    /// It carries no `UnknownTransactionCommitResult` label (the driver adds
    /// labels only inside a session and the crate keeps `add_label` private), so
    /// the commit exclusion is covered by the Bundle commit path not using
    /// [`no_usable_server`] at all, not here.
    #[tokio::test]
    async fn no_usable_server_is_unavailable_and_forgets_the_kept_answer() {
        let options = mongodb::options::ClientOptions::parse(
            "mongodb://127.0.0.1:1/?serverSelectionTimeoutMS=200&connectTimeoutMS=200",
        )
        .await
        .expect("client options");
        let client = mongodb::Client::with_options(options).expect("lazy client");
        let selection = client
            .database("x")
            .run_command(doc! { "ping": 1_i32 })
            .await
            .expect_err("nothing listens on port 1");
        assert!(
            matches!(
                selection.kind.as_ref(),
                MongoErrorKind::ServerSelection { .. }
            ),
            "{selection:?}"
        );

        assert!(no_usable_server(&internal_driver_error("x", selection.clone())).is_some());
        assert!(
            no_usable_server(&internal_driver_error(
                "x",
                command_error(20, "IllegalOperation")
            ))
            .is_none()
        );
        assert!(
            no_usable_server(&internal_driver_error(
                "x",
                command_error(112, "WriteConflict")
            ))
            .is_none()
        );
        assert!(
            transactions_refused(&internal_driver_error("x", selection.clone())).is_none(),
            "a selection failure is not a refused transaction"
        );

        let backend = MongoBackend::new(MongoBackendConfig {
            connection_string: "mongodb://127.0.0.1:1/".to_string(),
            connect_timeout_ms: Some(200),
            server_selection_timeout_ms: Some(200),
            ..Default::default()
        })
        .expect("lazy client");
        backend.write_topology.record(WriteTopology::Transactional);
        let answered = backend.unavailable_write_error(
            "create",
            internal_driver_error("Failed to check existence (session)", selection.clone()),
        );
        match answered {
            StorageError::Backend(BackendError::Unavailable { message, .. }) => {
                assert!(message.contains("create"), "{message}");
                for text in ["127.0.0.1", "Server selection"] {
                    assert!(!message.contains(text), "{text:?} in {message}");
                }
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }
        assert!(
            !backend.write_topology.transactional_answer_kept(),
            "a write with no usable server forgets the kept answer"
        );

        // Any other error is returned as it is, and keeps the answer.
        backend.write_topology.record(WriteTopology::Transactional);
        let other = backend.unavailable_write_error(
            "create",
            internal_driver_error("x", command_error(8, "UnknownError")),
        );
        assert!(
            matches!(other, StorageError::Backend(BackendError::Internal { .. })),
            "{other:?}"
        );
        assert!(backend.write_topology.transactional_answer_kept());

        assert!(matches!(
            entry_attempt_error(2, 5, &internal_driver_error("x", selection.clone())),
            BundleAttemptError::NoUsableServer {
                at: FailedAt::Entry(2),
                ..
            }
        ));
        match ledger_attempt_error(5, &internal_driver_error("x", selection)) {
            BundleAttemptError::NoUsableServer {
                at: FailedAt::Ledger,
                reason,
            } => {
                // #2037: the ledger is no entry.
                assert!(
                    reason.starts_with("Deferred search index ledger write failed: "),
                    "{reason}"
                );
                assert!(!reason.contains("Entry "), "{reason}");
            }
            other => panic!("expected NoUsableServer, got {other:?}"),
        }
    }

    /// #2308: `replay_aborted_writes` stops after the first attempt when the
    /// attempt fails with no usable server, independent of wall-clock timing.
    #[tokio::test]
    async fn replay_aborted_writes_does_not_replay_no_usable_server() {
        let options = mongodb::options::ClientOptions::parse(
            "mongodb://127.0.0.1:1/?serverSelectionTimeoutMS=200&connectTimeoutMS=200",
        )
        .await
        .expect("client options");
        let client = mongodb::Client::with_options(options).expect("lazy client");
        let selection = client
            .database("x")
            .run_command(doc! { "ping": 1_i32 })
            .await
            .expect_err("nothing listens on port 1");
        assert!(
            matches!(
                selection.kind.as_ref(),
                MongoErrorKind::ServerSelection { .. }
            ),
            "{selection:?}"
        );

        let attempts = std::sync::atomic::AtomicU32::new(0);
        let result: StorageResult<()> = replay_aborted_writes("create", || {
            attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let err =
                internal_driver_error("Failed to check existence (session)", selection.clone());
            async move { Err(err) }
        })
        .await;

        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a server-selection failure must end replay_aborted_writes on the first attempt"
        );
        assert!(no_usable_server(&result.expect_err("selection error surfaces")).is_some());
    }

    /// A failed single-resource write attempt has its open transaction aborted
    /// before anything runs next (#2307), except after a failure with no usable
    /// server (the abort would wait out a second server-selection timeout) and
    /// after the commit was sent (the driver refuses `abortTransaction`).
    #[tokio::test]
    async fn a_failed_single_write_is_aborted_unless_no_server_was_usable_or_its_commit_was_sent() {
        let options = mongodb::options::ClientOptions::parse(
            "mongodb://127.0.0.1:1/?serverSelectionTimeoutMS=200&connectTimeoutMS=200",
        )
        .await
        .expect("client options");
        let client = mongodb::Client::with_options(options).expect("lazy client");
        let selection = client
            .database("x")
            .run_command(doc! { "ping": 1_i32 })
            .await
            .expect_err("nothing listens on port 1");
        assert!(
            matches!(
                selection.kind.as_ref(),
                MongoErrorKind::ServerSelection { .. }
            ),
            "{selection:?}"
        );

        // Not aborted: no usable server, and a failure of the commit.
        assert!(!aborts_failed_write(&internal_driver_error(
            "Failed to check existence (session)",
            selection.clone()
        )));
        assert!(
            !WriteAttemptError::Storage(internal_driver_error("x", selection)).aborts_transaction()
        );
        assert!(!aborts_failed_write(&in_replayed_step(
            ReplayedStep::Commit,
            internal_driver_error(
                "Failed to commit MongoDB transaction after update",
                command_error(112, "WriteConflict")
            )
        )));
        assert!(!aborts_failed_write(&StorageError::Transaction(
            TransactionError::CommitOutcomeUnknown {
                reason: "x".to_string()
            }
        )));

        // Aborted: every other step of a replayed write ...
        for step in [
            ReplayedStep::SearchIndex,
            ReplayedStep::ResourceInsert,
            ReplayedStep::HistoryInsert,
        ] {
            assert!(
                aborts_failed_write(&in_replayed_step(
                    step,
                    internal_driver_error("x", command_error(112, "WriteConflict"))
                )),
                "{step:?}"
            );
        }
        // ... a placement change, a dropped connection, and the answers the
        // caller's next step starts from.
        assert!(aborts_failed_write(&internal_driver_error(
            "x",
            command_error(13388, "StaleConfig")
        )));
        assert!(aborts_failed_write(&internal_driver_error("x", io_error())));
        assert!(aborts_failed_write(&StorageError::Concurrency(
            ConcurrencyError::VersionConflict {
                resource_type: "Observation".to_string(),
                id: "obs-1".to_string(),
                expected_version: "1".to_string(),
                actual_version: "2".to_string(),
            }
        )));
        assert!(aborts_failed_write(&StorageError::Resource(
            ResourceError::AlreadyExists {
                resource_type: "Observation".to_string(),
                id: "obs-1".to_string(),
            }
        )));
        // A lost race is aborted before `lost_race` reads.
        assert!(
            WriteAttemptError::Conflict(command_error(112, "WriteConflict")).aborts_transaction()
        );
    }
}

/// The settling read's identity filter and the Bundle SearchParameter
/// detection, with no database (#2304).
#[cfg(test)]
mod unknown_commit_tests {
    use super::*;

    #[test]
    fn the_history_filter_is_the_unique_version_key_with_this_writes_timestamp() {
        let written = WrittenVersion {
            operation: "delete",
            tenant_id: "t1",
            resource_type: "Patient",
            id: "p1",
            version_id: "3",
            last_updated: BsonDateTime::from_millis(1_700_000_000_123),
            is_deleted: true,
            reloads_search_parameters: false,
        };

        assert_eq!(
            written.history_filter(),
            doc! {
                "tenant_id": "t1",
                "resource_type": "Patient",
                "id": "p1",
                "version_id": "3",
                "last_updated": BsonDateTime::from_millis(1_700_000_000_123),
                "is_deleted": true,
            }
        );
        assert!(
            !written.history_filter().contains_key("data"),
            "the payload is never compared"
        );
    }

    fn bundle_entry(method: BundleMethod, url: &str, resource: Option<Value>) -> BundleEntry {
        BundleEntry {
            method,
            url: url.to_string(),
            resource,
            ..BundleEntry::default()
        }
    }

    #[test]
    fn a_bundle_entry_targets_a_search_parameter_by_its_resource_or_its_url() {
        let search_parameter = serde_json::json!({
            "resourceType": "SearchParameter",
            "id": "sp-1",
        });
        let parameters = serde_json::json!({ "resourceType": "Parameters" });
        let patient = serde_json::json!({ "resourceType": "Patient" });

        for (what, entry) in [
            (
                "POST with a SearchParameter",
                bundle_entry(
                    BundleMethod::Post,
                    "SearchParameter",
                    Some(search_parameter.clone()),
                ),
            ),
            (
                "PUT by id",
                bundle_entry(
                    BundleMethod::Put,
                    "SearchParameter/sp-1",
                    Some(search_parameter.clone()),
                ),
            ),
            (
                "PUT by criteria",
                bundle_entry(
                    BundleMethod::Put,
                    "SearchParameter?url=http://example.org/sp",
                    Some(search_parameter),
                ),
            ),
            (
                "DELETE with no resource",
                bundle_entry(BundleMethod::Delete, "SearchParameter/sp-1", None),
            ),
            (
                "PATCH with a Parameters resource",
                bundle_entry(
                    BundleMethod::Patch,
                    "SearchParameter/sp-1",
                    Some(parameters),
                ),
            ),
            (
                "DELETE by an absolute URL",
                bundle_entry(
                    BundleMethod::Delete,
                    "http://example.org/fhir/SearchParameter/sp-1",
                    None,
                ),
            ),
        ] {
            assert!(entry_targets_search_parameter(&entry), "{what}");
        }

        for (what, entry) in [
            (
                "POST of a Patient",
                bundle_entry(BundleMethod::Post, "Patient", Some(patient)),
            ),
            (
                "DELETE of a Patient",
                bundle_entry(BundleMethod::Delete, "Patient/p-1", None),
            ),
            (
                "GET of a SearchParameter search",
                bundle_entry(
                    BundleMethod::Get,
                    "SearchParameter?url=http://example.org/sp",
                    None,
                ),
            ),
        ] {
            assert!(!entry_targets_search_parameter(&entry), "{what}");
        }
    }

    #[test]
    fn the_settling_read_waits_for_the_configured_bound_clamped_to_what_the_server_takes() {
        use std::time::Duration;

        // The production default is unchanged: 1 s, from the one constant.
        let default_ms =
            crate::backends::mongodb::MongoBackendConfig::default().settle_read_max_time_ms;
        assert_eq!(settle_read_max_time(default_ms), SETTLE_READ_MAX_TIME);
        assert_eq!(settle_read_max_time(default_ms), Duration::from_secs(1));

        // A configured value is used as is.
        assert_eq!(settle_read_max_time(30_000), Duration::from_secs(30));
        assert_eq!(settle_read_max_time(1), Duration::from_millis(1));

        // `maxTimeMS: 0` is "no limit" to the server, so 0 is never sent.
        assert_eq!(settle_read_max_time(0), Duration::from_millis(1));

        // The server refuses a `maxTimeMS` above `i32::MAX`.
        let ceiling = Duration::from_millis(i32::MAX as u64);
        assert_eq!(settle_read_max_time(i32::MAX as u64), ceiling);
        assert_eq!(settle_read_max_time(u64::MAX), ceiling);
    }
}

#[cfg(test)]
mod reference_document_tests {
    use super::*;

    fn reference_document(reference: &str, contained: bool) -> Document {
        let backend = MongoBackend::new(super::super::backend::MongoBackendConfig::default())
            .expect("backend without a connection");
        let extracted = ExtractedValue::new(
            "subject",
            "http://hl7.org/fhir/SearchParameter/clinical-subject",
            crate::types::SearchParamType::Reference,
            IndexValue::reference(reference),
        );
        if contained {
            backend
                .build_contained_index_document(
                    "t1",
                    "Observation",
                    "o1",
                    "Patient",
                    "c1",
                    &extracted,
                )
                .expect("contained document")
        } else {
            backend
                .build_search_index_document("t1", "Observation", "o1", &extracted)
                .expect("document")
        }
    }

    #[test]
    fn relative_reference_is_stored_as_is_without_a_target() {
        let doc = reference_document("Patient/p1", false);
        assert_eq!(doc.get_str("value_reference"), Ok("Patient/p1"));
        assert!(!doc.contains_key("value_reference_target"));
    }

    #[test]
    fn versioned_reference_loses_its_version() {
        let doc = reference_document("Patient/p1/_history/3", false);
        assert_eq!(doc.get_str("value_reference"), Ok("Patient/p1"));
        assert!(!doc.contains_key("value_reference_target"));
    }

    #[test]
    fn absolute_reference_keeps_its_url_and_gains_a_target() {
        let doc = reference_document("http://example.org/fhir/Patient/p1", false);
        assert_eq!(
            doc.get_str("value_reference"),
            Ok("http://example.org/fhir/Patient/p1")
        );
        assert_eq!(doc.get_str("value_reference_target"), Ok("Patient/p1"));
    }

    #[test]
    fn absolute_versioned_reference_is_stripped_and_gains_a_target() {
        let doc = reference_document("https://ehr.example.com/r4/Patient/p1/_history/2", false);
        assert_eq!(
            doc.get_str("value_reference"),
            Ok("https://ehr.example.com/r4/Patient/p1")
        );
        assert_eq!(doc.get_str("value_reference_target"), Ok("Patient/p1"));
    }

    #[test]
    fn contained_documents_normalize_references_too() {
        let doc = reference_document("https://ehr.example.com/r4/Patient/p1/_history/2", true);
        assert_eq!(doc.get_str("contained_local_id"), Ok("c1"));
        assert_eq!(
            doc.get_str("value_reference"),
            Ok("https://ehr.example.com/r4/Patient/p1")
        );
        assert_eq!(doc.get_str("value_reference_target"), Ok("Patient/p1"));
    }
}

/// A create of a minted id in a transaction skips its existence check; the
/// identity index still answers a duplicate as `AlreadyExists` (needs a replica
/// set, skips without one).
#[cfg(test)]
#[path = "create_command_tests.rs"]
mod create_command_tests;

/// #2602: the sparse `value_quantity_range_high` and the plans of `ap`, which is
/// the one prefix with a group that only a proper `Range` can satisfy.
#[cfg(test)]
mod quantity_range_field_tests {
    use super::*;
    use crate::backends::mongodb::MongoBackendConfig;
    use crate::backends::mongodb::search_index_catalog::{
        QUANTITY_RANGE_HIGH_FIELD, SEARCH_QUANTITY_RANGE_INDEX,
    };
    use crate::search::range::{QUANTITY_OPEN_HIGH, QUANTITY_OPEN_LOW};
    use crate::search::{FhirQuantityValue, QuantityHigh};
    use crate::types::{SearchParamType, SearchParameter, SearchValue};

    fn quantity_row(backend: &MongoBackend, id: &str, value: f64, high: QuantityHigh) -> Document {
        let extracted = ExtractedValue::new(
            "onset-age",
            "http://hl7.org/fhir/SearchParameter/Condition-onset-age",
            SearchParamType::Quantity,
            IndexValue::Quantity {
                value,
                unit: Some("a".into()),
                system: Some("http://unitsofmeasure.org".into()),
                code: None,
                high,
            },
        );
        backend
            .build_search_index_document("q", "Condition", id, &extracted)
            .expect("document")
    }

    #[test]
    fn only_a_proper_range_carries_the_sparse_range_high() {
        let backend = MongoBackend::new(MongoBackendConfig::default()).unwrap();
        let row = |value: f64, high: QuantityHigh| quantity_row(&backend, "c", value, high);
        for point in [
            row(5.0, QuantityHigh::Point),
            row(5.0, QuantityHigh::At(5.0)),
        ] {
            assert_eq!(point.get_f64("value_quantity_high"), Ok(5.0));
            assert!(!point.contains_key(QUANTITY_RANGE_HIGH_FIELD), "{point:?}");
        }
        let spanning = row(5.0, QuantityHigh::At(9.0));
        assert_eq!(spanning.get_f64(QUANTITY_RANGE_HIGH_FIELD), Ok(9.0));
        assert_eq!(spanning.get_f64("value_quantity_high"), Ok(9.0));
        let open_high = row(5.0, QuantityHigh::Open);
        assert_eq!(
            open_high.get_f64(QUANTITY_RANGE_HIGH_FIELD),
            Ok(QUANTITY_OPEN_HIGH)
        );
        let open_low = row(QUANTITY_OPEN_LOW, QuantityHigh::At(5.0));
        assert_eq!(open_low.get_f64(QUANTITY_RANGE_HIGH_FIELD), Ok(5.0));
        assert_eq!(
            open_low.get_f64("value_quantity_value"),
            Ok(QUANTITY_OPEN_LOW)
        );
    }

    fn collect_index_names(plan: &Bson, out: &mut Vec<String>) {
        match plan {
            Bson::Document(d) => {
                if let Ok(name) = d.get_str("indexName") {
                    out.push(name.to_string());
                }
                for value in d.values() {
                    collect_index_names(value, out);
                }
            }
            Bson::Array(a) => a.iter().for_each(|v| collect_index_names(v, out)),
            _ => {}
        }
    }

    /// Real server: many points and a few Ranges, every prefix equals brute
    /// force, and `ap` is an index walk on the right indexes with few keys.
    #[tokio::test]
    async fn ap_uses_the_range_index_and_every_prefix_agrees_with_brute_force() {
        use futures::stream::TryStreamExt;
        use testcontainers::ImageExt;
        use testcontainers::runners::AsyncRunner;
        let (uri, _container) = match std::env::var("HFS_TEST_MONGODB_URL") {
            Ok(uri) => (uri, None),
            Err(_) => match testcontainers_modules::mongo::Mongo::default()
                .with_tag("9.0.8")
                .start()
                .await
            {
                Ok(container) => {
                    let host = container.get_host().await.unwrap();
                    let port = container.get_host_port_ipv4(27017).await.unwrap();
                    (format!("mongodb://{host}:{port}"), Some(container))
                }
                Err(error) => {
                    assert!(
                        std::env::var("HFS_TEST_REQUIRE_MONGODB").is_err(),
                        "HFS_TEST_REQUIRE_MONGODB forbids skipping: {error}"
                    );
                    eprintln!("Skipping ap plan test: {error}");
                    return;
                }
            },
        };
        let backend = MongoBackend::new(MongoBackendConfig {
            connection_string: uri,
            database_name: format!("hfs_qrange_{}", uuid::Uuid::new_v4().simple()),
            ..Default::default()
        })
        .unwrap();
        backend.init_schema().await.unwrap();
        backend.wait_for_search_index_build().await;
        let db = backend.get_database().await.unwrap();
        let index = db.collection::<Document>(MongoBackend::SEARCH_INDEX_COLLECTION);

        // (id, low, high) as stored; a point is `low == high`.
        let mut fixture: Vec<(String, f64, f64)> = (0..6000)
            .map(|n| (format!("p{n:05}"), f64::from(n) / 2.0, f64::from(n) / 2.0))
            .collect();
        for (id, low, high) in [
            ("r-open-low", QUANTITY_OPEN_LOW, 10.0),
            ("r-open-high", 1500.0, QUANTITY_OPEN_HIGH),
            ("r-spanning", 1400.0, 1600.0),
            ("r-below", 100.0, 120.0),
            ("r-above", 2600.0, 2700.0),
            ("r-edge-low", 1400.0, 1450.0),
            ("r-edge-high", 1550.0, 1560.0),
            ("r-inner", 1480.0, 1490.0),
        ] {
            fixture.push((id.to_string(), low, high));
        }
        let rows: Vec<Document> = fixture
            .iter()
            .map(|(id, low, high)| {
                let high = if low == high {
                    QuantityHigh::Point
                } else if *high == QUANTITY_OPEN_HIGH {
                    QuantityHigh::Open
                } else {
                    QuantityHigh::At(*high)
                };
                quantity_row(&backend, id, *low, high)
            })
            .collect();
        for chunk in rows.chunks(1000) {
            index.insert_many(chunk.to_vec()).await.unwrap();
        }

        let param = |raw: &str| SearchParameter {
            name: "onset-age".to_string(),
            param_type: SearchParamType::Quantity,
            modifier: None,
            values: vec![SearchValue::parse(raw)],
            chain: vec![],
            components: vec![],
        };
        for prefix in ["eq", "ne", "gt", "lt", "ge", "le", "sa", "eb", "ap"] {
            for text in [
                "0", "10", "1500", "1480.5", "1425", "2650", "2999.5", "5000",
            ] {
                let raw = format!("{prefix}{text}");
                let filter = backend
                    .build_search_index_filter("q", "Condition", &param(&raw))
                    .unwrap();
                let mut found: Vec<String> = index
                    .find(filter)
                    .await
                    .unwrap()
                    .map_ok(|d| d.get_str("resource_id").unwrap().to_string())
                    .try_collect()
                    .await
                    .unwrap();
                found.sort();
                let value = SearchValue::parse(&raw);
                let predicate = FhirQuantityValue::parse(&value.value)
                    .unwrap()
                    .number
                    .interval_predicate(value.prefix);
                let mut expected: Vec<String> = fixture
                    .iter()
                    .filter(|(_, l, h)| predicate.matches(*l, *h))
                    .map(|(id, _, _)| id.clone())
                    .collect();
                expected.sort();
                assert_eq!(found, expected, "{raw}");
            }
        }

        // `ap1500` window is [1350, 1650]: 601 points in G1 plus the Ranges
        // that start below 1350 and reach it (`r-open-low` ends at 10, so not
        // it). Hint-free: the planner must walk the right indexes.
        let filter = backend
            .build_search_index_filter("q", "Condition", &param("ap1500"))
            .unwrap();
        let explain = db
            .run_command(doc! {
                "explain": { "find": MongoBackend::SEARCH_INDEX_COLLECTION, "filter": filter },
                "verbosity": "executionStats",
            })
            .await
            .unwrap();
        let mut names = Vec::new();
        collect_index_names(
            explain.get("queryPlanner").expect("queryPlanner"),
            &mut names,
        );
        let stats = explain.get_document("executionStats").unwrap();
        let keys = stats
            .get_i32("totalKeysExamined")
            .map(i64::from)
            .or_else(|_| stats.get_i64("totalKeysExamined"))
            .unwrap();
        let docs = stats
            .get_i32("totalDocsExamined")
            .map(i64::from)
            .or_else(|_| stats.get_i64("totalDocsExamined"))
            .unwrap();
        eprintln!("ap1500 plan indexes {names:?}, keys {keys}, docs {docs}");
        assert!(
            names.iter().any(|n| n == SEARCH_QUANTITY_RANGE_INDEX),
            "ap1500 must read {SEARCH_QUANTITY_RANGE_INDEX}: {names:?}"
        );
        // 6008 rows; G1 reads about 601 point keys, G2 a handful of Ranges.
        assert!(keys <= 700, "ap1500 examined {keys} keys: {names:?}");
        assert!(docs <= 700, "ap1500 examined {docs} docs: {names:?}");
    }
}
