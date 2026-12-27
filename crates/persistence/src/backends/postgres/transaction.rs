//! Transaction support for PostgreSQL backend.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use deadpool_postgres::Client;
use helios_fhir::FhirVersion;
use serde_json::Value;

use crate::core::{
    ConditionalTransaction, Transaction, TransactionOptions, TransactionProvider, conditional_query,
};
use crate::error::{
    BackendError, ConcurrencyError, QueryErrorExt, ResourceError, StorageError, StorageResult,
    TransactionError,
};
use crate::search::SearchParameterExtractor;
use crate::tenant::{Operation, TenantContext};
use crate::types::{SearchParameter, StoredResource, merge_update_meta};

use super::PostgresBackend;
use super::backend::OverlayFreshness;
use super::bundle_lock_plan::LockPlan;
use super::cached::{execute_cached, query_cached, query_opt_cached};
use super::cleanup::GuardedClient;
use super::lock_protocol::{
    acquire_criteria_lock, acquire_exclusive_write_gate, acquire_shared_write_locks,
    criteria_key_for, try_criteria_lock, wait_for_criteria_lock,
};
use super::search::writer::{IndexRow, PostgresSearchIndexWriter};
use super::storage::{
    mark_search_index_dirty_offloaded_pg, mark_search_index_dirty_pg,
    mark_search_parameter_dirty_pg,
};

fn internal_error(message: String) -> StorageError {
    StorageError::Backend(BackendError::Internal {
        backend_name: "postgres".to_string(),
        message,
        source: None,
    })
}

#[allow(dead_code)]
fn serialization_error(message: String) -> StorageError {
    StorageError::Backend(BackendError::SerializationError { message })
}

/// What [`PostgresTransaction::lock_criteria`] did for a conditional create
/// whose search found nothing, and so what the caller does next (#1747).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CriteriaLock {
    /// Nothing to take: create without searching again. This covers no criteria
    /// locks (the exclusive gate, or a bulk batch), criteria that name nothing
    /// to match on, and a key this transaction already holds, in which case the
    /// search that missed ran under it.
    Unneeded,
    /// This transaction took the key and holds it to COMMIT: search again and
    /// create only if that still misses.
    Held,
    /// Another transaction held the key; this one waited for it to end and holds
    /// nothing. Search again: a match is what the holder created and needs no
    /// lock. On a miss, call [`PostgresTransaction::hold_criteria`] and search a
    /// third time.
    Waited,
}

/// A PostgreSQL transaction.
///
/// Wraps a deadpool_postgres Client that has an active transaction.
/// The transaction is automatically rolled back on drop if not committed.
pub struct PostgresTransaction {
    /// The parent backend. Also what the transaction-scoped search
    /// ([`ConditionalTransaction`]) runs the backend's own search body on,
    /// against this transaction's client (#859).
    backend: PostgresBackend,
    /// The client with active transaction.
    /// Option so we can take it during commit/rollback.
    client: Option<Client>,
    /// Whether the transaction is still active.
    active: bool,
    /// The tenant context for this transaction.
    tenant: TenantContext,
    /// Search parameter extractor for indexing resources.
    search_extractor: Arc<SearchParameterExtractor>,
    /// When true, search indexing is offloaded to a secondary backend.
    search_offloaded: bool,
    /// Bulk fast-load (#903): skip search-index writes; stale rows of updated
    /// resources are still deleted so a deferred index never lies.
    defer_search_indexing: bool,
    /// The `search_index` layout, so writes in this transaction take the same
    /// composite shape the read path will look for.
    index_layout: super::schema::IndexLayout,
    /// The backend's composite row limit (`HFS_PG_MAX_COMPOSITE_ROWS`).
    max_composite_rows: usize,
    /// The FHIR version writes in this transaction are stamped with.
    fhir_version: FhirVersion,
    /// Resource types whose resources were created or updated in this
    /// transaction while indexing is deferred, each with the earliest
    /// `last_updated` among them. Written to `search_index_dirty` as one row
    /// per type at commit, not one per updated resource or per batch of
    /// creates. A rollback to a savepoint leaves an entry in
    /// place: a marker for a type that ends up unchanged is cleared by the
    /// same rebuild and costs one row.
    deferred_dirty: HashMap<String, DateTime<Utc>>,
    /// Creates whose rows have been built but not yet sent.
    ///
    /// See [`PostgresTransaction::flush`] for why they are held back.
    pending: Vec<PendingCreate>,
    /// Index rows held in `pending`, to bound a flush by rows as well as by
    /// resources — one `Provenance` alone contributes 1,626.
    pending_index_rows: usize,
    /// How many times `create` has been called on this transaction. Doubles as
    /// the ordinal stamped on each [`PendingCreate`], so a conflict discovered
    /// at flush time can be traced back to the bundle entry that caused it.
    creates_seen: usize,
    /// Set when a flush discovers that a buffered create conflicted with an
    /// existing row. See [`PostgresTransaction::flush`].
    conflict: Option<DeferredConflict>,
    /// Complete logical keys declared before BEGIN for a shared-gate batch.
    planned_keys: Option<HashSet<(String, String)>>,
    /// Whether a `create` under an id this transaction minted needs no planned
    /// key: nothing else can address it before commit (#1637). Set by a
    /// transaction Bundle's plan, never by a bulk-submit batch's.
    minted_creates: bool,
    /// Ids that transaction-bundle reference pinning minted into a POST body
    /// before the entry ran (#1934). They are as unpublished as an id `create`
    /// mints itself, so `create` treats them as minted.
    pinned_mints: HashSet<(String, String)>,
    /// Whether a conditional create that found no match takes a criteria lock
    /// and searches again; see [`PostgresTransaction::lock_criteria`].
    criteria_locks: bool,
    /// The criteria keys this transaction took `EXCLUSIVE` and holds to COMMIT,
    /// never the ones it only waited for (#1747).
    criteria_held: HashSet<i32>,
    /// Set when a resource outside the lock plan was addressed: the planner and
    /// the executor disagreed about what the transaction touches. That is a
    /// defect of the server, not of the request (see
    /// [`PostgresTransaction::plan_violation`]).
    plan_violation: Option<String>,
    /// An unexpected key or post-mutation error cannot be committed.
    poisoned: bool,
    search_snapshot_dirty: bool,
}

/// A create whose `resources`/`resource_history`/`search_index` rows are built
/// and waiting to be sent with its neighbours'.
struct PendingCreate {
    /// Ordinal of the `create` call that produced this row.
    ordinal: usize,
    resource_type: String,
    id: String,
    version_id: String,
    data: Value,
    last_updated: DateTime<Utc>,
    fhir_version: String,
    /// Empty when search indexing is offloaded to a secondary backend.
    index_rows: Vec<IndexRow>,
    /// True when extraction skipped a parameter due to error or time budget.
    extraction_incomplete: bool,
}

/// A create that turned out to conflict, reported after the fact.
///
/// `ordinal` indexes the transaction's sequence of `create` calls; the caller
/// that drives a bundle knows which entry each of those came from and maps it
/// back (see `PostgresBackend::process_transaction`).
#[derive(Debug, Clone)]
pub(crate) struct DeferredConflict {
    pub ordinal: usize,
    pub resource_type: String,
    pub id: String,
}

/// Resources buffered before a flush is forced.
///
/// The benchmark's import bundles carry ~1,632 resources each, so this is the
/// knob that turns 3,264 statements per bundle into 26. It is a memory bound,
/// not a correctness one: 20 concurrent importers hold at most
/// 20 x 128 resources of JSON and index rows at a time.
const MAX_PENDING_RESOURCES: usize = 128;

/// Index rows buffered before a flush is forced.
///
/// At the import corpus's 24.2 rows per resource, [`MAX_PENDING_RESOURCES`]
/// binds first; this bounds the case where it does not.
const MAX_PENDING_INDEX_ROWS: usize = 4096;

impl std::fmt::Debug for PostgresTransaction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PostgresTransaction")
            .field("active", &self.active)
            .field("tenant", &self.tenant)
            .finish()
    }
}

impl PostgresTransaction {
    /// Read the current revision, including its deletion timestamp when it is
    /// a tombstone. Ordinary transaction reads continue to hide deleted rows.
    pub async fn read_including_deleted(
        &mut self,
        resource_type: &str,
        id: &str,
    ) -> StorageResult<Option<StoredResource>> {
        self.read_resource(resource_type, id, true).await
    }

    /// Restore a tombstone as its next revision in this transaction. The
    /// supplied tombstone must belong to this tenant and still match the
    /// stored deletion state and version. History and search indexes are
    /// updated with the resource; callers must roll back on any write error.
    pub async fn restore(
        &mut self,
        deleted: &StoredResource,
        resource: Value,
    ) -> StorageResult<StoredResource> {
        if !deleted.is_deleted() || deleted.tenant_id() != self.tenant.tenant_id() {
            return Err(StorageError::Validation(
                crate::error::ValidationError::InvalidResource {
                    message: "Restore requires a deleted resource from the transaction's tenant"
                        .into(),
                    details: Vec::new(),
                },
            ));
        }
        self.write_revision(deleted, resource, true).await
    }

    async fn read_resource(
        &mut self,
        resource_type: &str,
        id: &str,
        include_deleted: bool,
    ) -> StorageResult<Option<StoredResource>> {
        self.ensure_usable()?;
        self.ensure_planned_key(resource_type, id, false)?;

        // Buffered creates must be visible to everything that is not another
        // create. This is what keeps `read`/`update`/`delete` — and therefore a
        // bundle's PUT and DELETE entries, conditional or not — seeing exactly
        // what they saw before: the batch is a wire-level optimisation, never a
        // change of visibility inside the transaction.
        self.flush().await?;

        let client = self.client()?;
        let tenant_id = self.tenant.tenant_id().as_str();

        let row = query_opt_cached(
            client,
            "SELECT version_id, data, last_updated, is_deleted, fhir_version, deleted_at
                 FROM resources
                 WHERE tenant_id = $1 AND resource_type = $2 AND id = $3",
            &[&tenant_id, &resource_type, &id],
        )
        .await
        .map_err(|e| internal_error(format!("Failed to read resource: {}", e)))?;

        match row {
            Some(row) => {
                let version_id: String = row.get(0);
                let data: serde_json::Value = row.get(1);
                let last_updated: chrono::DateTime<Utc> = row.get(2);
                let is_deleted: bool = row.get(3);
                let fhir_version_str: String = row.get(4);

                let deleted_at: Option<chrono::DateTime<Utc>> = row.get(5);

                if is_deleted && !include_deleted {
                    return Ok(None);
                }

                // Older tombstones may lack deleted_at. Preserve their deleted
                // state using the timestamp of the deletion revision.
                let deleted_at = is_deleted.then_some(deleted_at.unwrap_or(last_updated));

                let fhir_version = FhirVersion::from_storage(&fhir_version_str)
                    .unwrap_or_else(helios_fhir::FhirVersion::default_enabled);

                Ok(Some(StoredResource::from_storage(
                    resource_type,
                    id,
                    version_id,
                    self.tenant.tenant_id().clone(),
                    data,
                    last_updated,
                    last_updated,
                    deleted_at,
                    fhir_version,
                )))
            }
            None => Ok(None),
        }
    }

    async fn write_revision(
        &mut self,
        current: &StoredResource,
        resource: Value,
        expected_deleted: bool,
    ) -> StorageResult<StoredResource> {
        self.tenant
            .check_permission(Operation::Update, current.resource_type())?;

        self.ensure_usable()?;
        self.ensure_planned_key(current.resource_type(), current.id(), false)?;

        // Buffered creates must be visible to everything that is not another
        // create. This is what keeps `read`/`update`/`delete` — and therefore a
        // bundle's PUT and DELETE entries, conditional or not — seeing exactly
        // what they saw before: the batch is a wire-level optimisation, never a
        // change of visibility inside the transaction.
        self.flush().await?;
        self.refresh_search_snapshot_if_dirty().await?;
        self.poisoned = true;

        let client = self.client()?;
        let tenant_id = self.tenant.tenant_id().as_str().to_string();
        let resource_type = current.resource_type();
        let id = current.id();

        // The expected version is `current`'s, and the UPDATE below only matches a
        // row that still carries it — so the new version follows from what the
        // caller already read, with no round trip to ask what is stored.
        let expected_version = current.version_id().to_string();
        let new_version: u64 = current.version_id().parse().unwrap_or(0) + 1;
        let new_version_str = new_version.to_string();

        // Build the resource with id and resourceType
        let mut data = resource;
        if let Some(obj) = data.as_object_mut() {
            obj.insert("id".to_string(), Value::String(id.to_string()));
            obj.insert(
                "resourceType".to_string(),
                Value::String(resource_type.to_string()),
            );
        }
        debug_assert!(
            !data.is_object() || data.get("id").and_then(Value::as_str) == Some(id),
            "resources.data->>'id' must match resources.id on transaction update"
        );

        let now = Utc::now();
        let fhir_version = current.fhir_version();
        let fhir_version_str = fhir_version.as_mime_param();
        // Version check, update and history row in one statement. Folding the
        // expected version into the `WHERE` makes the check and write atomic:
        // a concurrent writer cannot bump the version between two statements
        // and have this update overwrite it while reporting success.
        let updated = execute_cached(
            client,
            "WITH upd AS (
                 UPDATE resources SET version_id = $1, data = $2, last_updated = $3,
                     is_deleted = FALSE, deleted_at = NULL
                 WHERE tenant_id = $4 AND resource_type = $5 AND id = $6
                   AND is_deleted = $9 AND version_id = $7
                 RETURNING tenant_id, resource_type, id, version_id, data, last_updated, is_deleted
             )
             INSERT INTO resource_history (tenant_id, resource_type, id, version_id, \
                 data, last_updated, is_deleted, fhir_version)
             SELECT tenant_id, resource_type, id, version_id, data, last_updated, \
                 is_deleted, $8 FROM upd",
            &[
                &new_version_str,
                &data,
                &now,
                &tenant_id,
                &resource_type,
                &id,
                &expected_version,
                &fhir_version_str,
                &expected_deleted,
            ],
        )
        .await
        .or_query_error("Failed to update resource")?;

        if updated == 0 {
            // The statement matched nothing because the row is missing,
            // in the wrong deletion state, or has a different version. Only
            // the last case is a concurrency conflict; the lookup is needed only on this error
            // path to distinguish it from the two not-found cases.
            let actual = query_opt_cached(
                client,
                "SELECT version_id FROM resources
                 WHERE tenant_id = $1 AND resource_type = $2 AND id = $3 AND is_deleted = $4",
                &[&tenant_id, &resource_type, &id, &expected_deleted],
            )
            .await
            .or_query_error("Failed to get current version")?;

            return match actual {
                Some(row) => Err(StorageError::Concurrency(
                    ConcurrencyError::VersionConflict {
                        resource_type: resource_type.to_string(),
                        id: id.to_string(),
                        expected_version,
                        actual_version: row.get::<_, String>(0),
                    },
                )),
                None => Err(StorageError::Resource(ResourceError::NotFound {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                })),
            };
        }

        // Re-index the resource for search
        if resource_type == "SearchParameter" {
            if let Err(error) = mark_search_parameter_dirty_pg(
                self.client()?,
                &tenant_id,
                &[current.content(), &data],
            )
            .await
            {
                self.poisoned = true;
                return Err(error);
            }
            self.search_snapshot_dirty = true;
            self.refresh_search_snapshot_if_dirty().await?;
        }
        if let Err(error) = self
            .index_resource(
                &tenant_id,
                resource_type,
                id,
                now,
                super::storage::IndexWrite::Replace,
                &data,
            )
            .await
        {
            self.poisoned = true;
            return Err(error);
        }
        self.poisoned = false;

        Ok(StoredResource::from_storage(
            resource_type,
            id,
            new_version_str,
            self.tenant.tenant_id().clone(),
            data,
            now,
            now,
            None,
            fhir_version,
        ))
    }

    /// Create a new transaction.
    ///
    /// With a `plan` the transaction takes the tenant gate shared plus the
    /// plan's resource keys and refuses any resource outside it; without one it
    /// takes the exclusive gate.
    async fn new(
        backend: &PostgresBackend,
        client: Client,
        tenant: TenantContext,
        plan: Option<LockPlan>,
        options: TransactionOptions,
        pin_read_committed: bool,
        freshness: OverlayFreshness,
    ) -> StorageResult<Self> {
        // Start the transaction.
        //
        // A planned transaction pins `READ COMMITTED` instead of taking the
        // server's `default_transaction_isolation` (#1637). The criteria lock
        // of a transaction Bundle (`lock_criteria`) is only worth anything if
        // the search that follows the wait is a *new snapshot* that sees what
        // the lock's previous holder committed, and that is a READ COMMITTED
        // behaviour: under `repeatable read` the snapshot dates from the first
        // statement, the gate lock taken before the wait, and the search misses
        // the holder's row. Bulk submit's planned batches share this
        // constructor and so take the same `BEGIN`. The exclusive path
        // (`begin_transaction`) keeps a bare `BEGIN`: it takes no criteria
        // lock, because nobody can interleave with it. A bulk-submit batch on
        // the exclusive path pins `READ COMMITTED` too
        // (`begin_bulk_exclusive_transaction`): with several batch writers per
        // file the next batch is admitted while this one is open, and under a
        // `repeatable read` default its snapshot would predate this batch's
        // commit, so its in-turn file-progress upsert fails to serialize.
        //
        // `batch_execute` and not `execute`: `execute("BEGIN", &[])` takes the
        // extended protocol, which for a `&str` means Parse + Describe + Sync
        // and then Bind + Execute + Sync — two round trips and a throwaway
        // server-side prepared statement, for a three-letter utility statement
        // with no parameters and no plan. The simple query protocol is one round
        // trip and no statement at all, and it is what `tokio_postgres`' own
        // `Client::transaction()` uses for exactly these three keywords. Every
        // bundle pays this twice (BEGIN and COMMIT), plus once more on the
        // rollback paths.
        let mut guarded = GuardedClient::new(client, backend.cleanup_tracker.clone(), None);
        let begin = if plan.is_some() || pin_read_committed {
            "BEGIN ISOLATION LEVEL READ COMMITTED"
        } else {
            "BEGIN"
        };
        guarded.batch_execute(begin).await.map_err(|e| {
            StorageError::Transaction(TransactionError::RolledBack {
                reason: format!("Failed to begin transaction: {}", e),
            })
        })?;

        let tenant_id = tenant.tenant_id().as_str();
        let lock_result = match plan.as_ref() {
            Some(plan) => acquire_shared_write_locks(&*guarded, tenant_id, &plan.resources).await,
            None => acquire_exclusive_write_gate(&*guarded, tenant_id).await,
        };
        if let Err(error) = lock_result {
            if guarded.batch_execute("ROLLBACK").await.is_ok() {
                guarded.mark_settled();
            }
            return Err(error);
        }
        let extracts = !backend.is_search_offloaded() && !options.defer_search_indexing;
        let extractor = match backend
            .write_extractor_with(&*guarded, tenant_id, extracts, false, freshness)
            .await
        {
            Ok(extractor) => extractor,
            Err(error) => {
                if guarded.batch_execute("ROLLBACK").await.is_ok() {
                    guarded.mark_settled();
                }
                return Err(error);
            }
        };

        Ok(Self {
            backend: backend.clone(),
            client: Some(guarded.hand_off()),
            active: true,
            tenant,
            search_extractor: Arc::new(extractor),
            search_offloaded: backend.is_search_offloaded(),
            defer_search_indexing: options.defer_search_indexing,
            fhir_version: options
                .fhir_version
                .unwrap_or(backend.config().fhir_version),
            index_layout: backend.index_layout(),
            max_composite_rows: backend.max_composite_rows(),
            deferred_dirty: HashMap::new(),
            pending: Vec::new(),
            pending_index_rows: 0,
            creates_seen: 0,
            conflict: None,
            minted_creates: plan.as_ref().is_some_and(|plan| plan.minted_creates),
            pinned_mints: HashSet::new(),
            criteria_locks: plan.as_ref().is_some_and(|plan| plan.criteria_locks),
            criteria_held: HashSet::new(),
            plan_violation: None,
            planned_keys: plan.map(|plan| plan.resources.into_iter().collect()),
            poisoned: false,
            search_snapshot_dirty: false,
        })
    }

    pub(crate) fn client(&self) -> StorageResult<&Client> {
        self.client
            .as_ref()
            .ok_or_else(|| StorageError::Transaction(TransactionError::InvalidTransaction))
    }

    /// Writes the `search_index_dirty` rows of the creates and updates this
    /// transaction made with indexing deferred: one per resource type,
    /// carrying the earliest `last_updated`, in the same transaction.
    async fn flush_deferred_dirty(&mut self) -> StorageResult<()> {
        if self.deferred_dirty.is_empty() {
            return Ok(());
        }
        let dirty = std::mem::take(&mut self.deferred_dirty);
        let client = self.client()?;
        let tenant_id = self.tenant.tenant_id().as_str();
        for (resource_type, earliest) in &dirty {
            mark_search_index_dirty_pg(client, tenant_id, resource_type, Some(*earliest)).await?;
        }
        Ok(())
    }

    /// The transaction's client, for sibling modules that batch their own
    /// bookkeeping statements (rollback records, receipts) into the same
    /// commit — see the bulk-submit batch ingest (#872).
    pub(crate) fn raw_client(&self) -> StorageResult<&Client> {
        self.client()
    }

    /// Borrow the active connection for extension tables that must commit with
    /// resource writes. Buffered creates are flushed before it is returned.
    ///
    /// Callers must not issue transaction-control statements or retain the
    /// connection beyond this borrow. Roll back the transaction if extension
    /// work fails; committing remains the responsibility of `Transaction`.
    pub async fn transaction_client(&mut self) -> StorageResult<&Client> {
        self.ensure_usable()?;
        self.flush().await?;
        self.client()
    }

    /// Opens a savepoint around one unit of work whose failure must not take
    /// the transaction down with it — the bulk-submit batch ingest wraps each
    /// entry in one (#872).
    ///
    /// Creates buffered before this point are sent first, so the savepoint
    /// covers exactly the work that follows it: a later
    /// [`rollback_to_savepoint`](Self::rollback_to_savepoint) can never
    /// discard an earlier unit's rows, and a conflict among the earlier rows
    /// is raised here, against the unit that produced them.
    pub(crate) async fn savepoint(&mut self, name: &str) -> StorageResult<()> {
        self.ensure_usable()?;
        self.flush().await?;
        let result = self
            .client()?
            .batch_execute(&format!("SAVEPOINT {name}"))
            .await
            .map_err(|e| internal_error(format!("savepoint: {e}")));
        if result.is_err() {
            self.poisoned = true;
        }
        result
    }

    /// Releases a savepoint, sending the creates buffered since it was opened
    /// first — so a conflict among them is raised here, inside the savepoint
    /// where the caller can roll it back, and not at commit.
    pub(crate) async fn release_savepoint(&mut self, name: &str) -> StorageResult<()> {
        self.flush().await?;
        let result = self
            .client()?
            .batch_execute(&format!("RELEASE SAVEPOINT {name}"))
            .await
            .map_err(|e| internal_error(format!("release savepoint: {e}")));
        if result.is_err() {
            self.poisoned = true;
        }
        result
    }

    /// Rolls back to a savepoint, dropping the creates buffered since it was
    /// opened and clearing the conflict one of them may have raised.
    ///
    /// This is the one place a conflict is *not* fatal: `savepoint` flushed
    /// everything older, so the batch that conflicted held only this unit's
    /// creates, and the rollback undoes whatever part of it landed. The
    /// transaction is back exactly where the savepoint was opened, and usable.
    pub(crate) async fn rollback_to_savepoint(&mut self, name: &str) -> StorageResult<()> {
        self.pending.clear();
        self.pending_index_rows = 0;
        let result = self
            .client()?
            .batch_execute(&format!("ROLLBACK TO SAVEPOINT {name}"))
            .await
            .map_err(|e| internal_error(format!("rollback to savepoint: {e}")));
        if let Err(error) = result {
            self.poisoned = true;
            return Err(error);
        }
        self.conflict = None;
        self.poisoned = false;
        self.search_snapshot_dirty = true;
        Ok(())
    }

    /// Index a resource for search within the transaction.
    async fn index_resource(
        &mut self,
        tenant_id: &str,
        resource_type: &str,
        resource_id: &str,
        last_updated: DateTime<Utc>,
        mode: super::storage::IndexWrite,
        resource: &Value,
    ) -> StorageResult<()> {
        let client = self.client()?;

        if self.search_offloaded {
            mark_search_index_dirty_offloaded_pg(client, tenant_id, resource_type).await?;
            return Ok(());
        }

        // Fast-load clears both representations; the later rebuild owns them.
        if self.defer_search_indexing {
            if mode == super::storage::IndexWrite::Replace {
                execute_cached(
                    client,
                    "DELETE FROM search_index WHERE tenant_id = $1 AND resource_type = $2 AND resource_id = $3",
                    &[&tenant_id, &resource_type, &resource_id],
                )
                .await
                .map_err(|e| internal_error(format!("Failed to clear search index: {e}")))?;
                execute_cached(
                    client,
                    "DELETE FROM resource_fts WHERE tenant_id = $1 AND resource_type = $2 AND resource_id = $3",
                    &[&tenant_id, &resource_type, &resource_id],
                )
                .await
                .map_err(|e| internal_error(format!("Failed to clear FTS index: {e}")))?;
            }
            // One ledger row per type at commit, not one per resource: a
            // bulk batch of updates would otherwise add a statement and a
            // row for each of them.
            self.deferred_dirty
                .entry(resource_type.to_string())
                .and_modify(|earliest| *earliest = (*earliest).min(last_updated))
                .or_insert(last_updated);
            return Ok(());
        }

        let (values, incomplete) = self
            .search_extractor
            .extract_checked(resource, resource_type)
            .map_err(|e| internal_error(format!("Search parameter extraction failed: {}", e)))?;

        let mut rows = PostgresSearchIndexWriter::build_rows(
            resource_type,
            resource_id,
            last_updated,
            self.index_layout,
            self.max_composite_rows,
            values,
        );
        for contained in self.search_extractor.extract_contained(resource) {
            rows.extend(PostgresSearchIndexWriter::build_contained_rows(
                (resource_type, resource_id),
                (&contained.contained_type, &contained.local_id),
                &contained.values,
            ));
        }
        match mode {
            super::storage::IndexWrite::Fresh => {
                PostgresSearchIndexWriter::insert_rows(
                    client,
                    tenant_id,
                    resource_type,
                    resource_id,
                    &rows,
                )
                .await?;
            }
            super::storage::IndexWrite::Replace => {
                PostgresSearchIndexWriter::replace_rows(
                    client,
                    tenant_id,
                    resource_type,
                    resource_id,
                    &rows,
                )
                .await?;
            }
        }
        if incomplete {
            mark_search_index_dirty_pg(client, tenant_id, resource_type, None).await?;
        }
        self.backend
            .index_fts_content_guarded(client, tenant_id, resource_type, resource_id, resource)
            .await?;

        tracing::debug!(
            "Indexed resource {}/{} within transaction",
            resource_type,
            resource_id
        );

        Ok(())
    }
}

impl PostgresBackend {
    /// Begin a READ COMMITTED transaction for a complete set of resource keys.
    ///
    /// Each key is `(resource_type, logical_id)`. The transaction takes the
    /// tenant gate shared and locks these keys in a consistent order before
    /// reading. Reads and writes outside the declared set are rejected. Callers
    /// must choose IDs for creates before beginning this transaction.
    pub async fn begin_planned_transaction(
        &self,
        tenant: &TenantContext,
        options: TransactionOptions,
        keys: Vec<(String, String)>,
    ) -> StorageResult<PostgresTransaction> {
        // Bulk submit takes its overlay snapshot under the tenant gate and
        // must see every SearchParameter committed before it, so it bypasses
        // the fingerprint TTL that ordinary writes use.
        let client = self.get_client().await?;
        PostgresTransaction::new(
            self,
            client,
            tenant.clone(),
            Some(LockPlan::resources_only(keys)),
            options,
            true,
            OverlayFreshness::Authoritative,
        )
        .await
    }

    /// Begins a bulk-submit batch whose keys are not all known: the exclusive
    /// tenant gate, like [`TransactionProvider::begin_transaction`], but pinned
    /// to `READ COMMITTED` like a planned batch, whatever the server's
    /// `default_transaction_isolation`.
    pub(super) async fn begin_bulk_exclusive_transaction(
        &self,
        tenant: &TenantContext,
        options: TransactionOptions,
    ) -> StorageResult<PostgresTransaction> {
        // Like a planned batch, a bulk-submit batch takes its overlay
        // snapshot under the tenant gate and must see every SearchParameter
        // committed before it.
        let client = self.get_client().await?;
        PostgresTransaction::new(
            self,
            client,
            tenant.clone(),
            None,
            options,
            true,
            OverlayFreshness::Authoritative,
        )
        .await
    }

    /// Begins a transaction under `plan`: the tenant gate shared, then the
    /// plan's resource keys, and no exclusive gate (#1637).
    ///
    /// The transaction Bundle path plans from its entries; bulk submit plans
    /// from its batch and keeps its complete-key-set rule
    /// ([`LockPlan::resources_only`]).
    pub(super) async fn begin_bundle_transaction(
        &self,
        tenant: &TenantContext,
        options: TransactionOptions,
        plan: LockPlan,
    ) -> StorageResult<PostgresTransaction> {
        let client = self.get_client().await?;
        PostgresTransaction::new(
            self,
            client,
            tenant.clone(),
            Some(plan),
            options,
            true,
            OverlayFreshness::WithinTtl,
        )
        .await
    }
}

/// The batched form of the per-resource `WITH ins AS (INSERT INTO resources …)`
/// statement.
///
/// Row for row it does exactly what the single-resource statement did — insert
/// into `resources` with `ON CONFLICT (tenant_id, resource_type, id) DO
/// NOTHING`, then copy whatever that inserted into `resource_history` — and it
/// does it in array order, so the rows are inserted, and therefore locked, in
/// the same order as before.
///
/// Three details are load-bearing:
///
/// * `hist` is a data-modifying CTE that the outer query never selects from.
///   Postgres executes those "exactly once, and always to completion,
///   independently of whether the primary query reads any of their output", so
///   the history rows are written regardless.
/// * The outer `SELECT` returns the key of every row that was actually
///   inserted. A key that is absent is a key that conflicted, which is how a
///   per-entry 409 survives batching.
/// * `ON CONFLICT DO NOTHING` — not `DO UPDATE` — also makes duplicates *within
///   one batch* well defined: the second speculative insert of a key sees the
///   first and is skipped, rather than raising "cannot affect row a second
///   time". Two entries creating the same id therefore still resolve to one
///   success and one conflict.
const INSERT_RESOURCES_SQL: &str = "\
WITH input (resource_type, id, version_id, data, last_updated, fhir_version) AS (
    SELECT * FROM unnest($2::text[], $3::text[], $4::text[], $5::jsonb[], $6::timestamptz[], $7::text[])
), ins AS (
    INSERT INTO resources (tenant_id, resource_type, id, version_id, data, last_updated, is_deleted, fhir_version)
    SELECT $1::text, resource_type, id, version_id, data, last_updated, FALSE, fhir_version FROM input
    ON CONFLICT (tenant_id, resource_type, id) DO NOTHING
    RETURNING resource_type, id, version_id, data, last_updated, is_deleted, fhir_version
), hist AS (
    INSERT INTO resource_history (tenant_id, resource_type, id, version_id, data, last_updated, is_deleted, fhir_version)
    SELECT $1::text, resource_type, id, version_id, data, last_updated, is_deleted, fhir_version FROM ins
)
SELECT resource_type, id FROM ins";

impl PostgresTransaction {
    /// How many `create` calls this transaction has taken.
    ///
    /// The bundle driver samples this around each entry so it can map a
    /// [`DeferredConflict`]'s ordinal back to an entry index.
    pub(crate) fn creates_seen(&self) -> usize {
        self.creates_seen
    }

    /// The conflict a flush discovered, if any.
    pub(crate) fn deferred_conflict(&self) -> Option<&DeferredConflict> {
        self.conflict.as_ref()
    }

    /// Why the transaction was refused a resource outside its lock plan, if it
    /// was (#1637).
    ///
    /// The planner and the executor read an entry with one parser, so this
    /// should never be set. If it is, the server has a defect: the Bundle driver
    /// ends the Bundle as a server error (`RolledBack`, a 500), not as the
    /// `BundleError` (a 400 naming the entry) that would blame the request.
    /// Records an id bundle reference pinning minted into a POST body, so the
    /// `create` that writes it counts as a minted create under the lock plan.
    pub(crate) fn note_pinned_mint(&mut self, resource_type: &str, id: &str) {
        self.pinned_mints
            .insert((resource_type.to_string(), id.to_string()));
    }

    pub(crate) fn plan_violation(&self) -> Option<&str> {
        self.plan_violation.as_deref()
    }

    /// Takes, or waits out, the criteria lock for a conditional create of
    /// `resource_type` whose search under `criteria` found nothing (#1637).
    ///
    /// A Bundle creates only while it holds the key `EXCLUSIVE` and a search
    /// under that lock has missed. What differs is the wait. The key is tried
    /// first, without waiting:
    ///
    /// * free: it is taken and held to COMMIT ([`CriteriaLock::Held`]). The
    ///   caller searches again and creates only on a miss. This is the whole
    ///   cost of an uncontended miss: one lock statement and one search.
    /// * held by another Bundle: this one waits for that Bundle to end *without
    ///   keeping the key* ([`CriteriaLock::Waited`]): a shared wait inside a
    ///   savepoint, rolled back as soon as it is granted. Every Bundle waiting
    ///   on one holder is granted together when it ends, and none of them holds
    ///   anything, so they no longer run one after another (#1747). The caller
    ///   searches again: under READ COMMITTED that search sees what the holder
    ///   committed, and a match is the holder's resource, which needs no lock.
    ///   Only if it still misses does the caller take the key with
    ///   [`PostgresTransaction::hold_criteria`] and search a third time.
    ///
    /// [`CriteriaLock::Unneeded`] means there is nothing to re-check: this
    /// transaction takes no criteria locks (it holds the exclusive gate, so
    /// nobody can interleave, or it is a bulk-submit batch), the criteria name
    /// nothing a search could match, or it already held this key, in which case
    /// the search that just missed already ran under it.
    ///
    /// The wait blocks. A deadlock against another Bundle taking criteria locks
    /// in the opposite order, a statement timeout, `lock_not_available` and a
    /// full lock table (`53200`), in the try or in the wait, are returned as
    /// [`TransactionError::Transient`], which the Bundle path ends as a
    /// retryable 503 (see `lock_protocol::acquire_criteria_lock`). Only the
    /// criteria lock statements are marked so: no other statement of the Bundle
    /// can become `Transient`. Any failure poisons the transaction.
    ///
    /// The savepoint lives inside the wait's single batch and is released there,
    /// so it neither flushes nor discards the buffered creates of earlier
    /// entries, which the transaction's own savepoint helpers would.
    ///
    /// One limit remains. A transaction that took the key and then finds a match
    /// on its re-search keeps the key to COMMIT though it creates nothing, so
    /// Bundles that miss the same criteria in that window wait for its whole
    /// transaction, as all of them did before #1747. It needs another Bundle to
    /// commit between this one's first search and its lock. Giving the key back
    /// would need a savepoint around a search, and a search flushes buffered
    /// creates, which a rollback would lose. The same holds for a Bundle that
    /// waited, missed, took the key with `hold_criteria` and then matched on its
    /// third search: it keeps the key to COMMIT too. When the holder rolls back
    /// (a deadlock victim, a 503, a failed entry), its waiters all miss and take
    /// the key one after another, each keeping it to its own COMMIT, as before
    /// #1747. Waiters carry on together only when the holder commits a match
    /// (test (m) in `postgres_tests.rs`,
    /// `postgres_integration_bundle_lock_waiters_of_a_rolled_back_creator_create_exactly_once`).
    ///
    /// # What this closes, and what it does not
    ///
    /// The lock closes the race between two Bundles that create on the *same*
    /// criteria. It does not make a Bundle's `ifNoneExist` search exclusive of
    /// every writer, which is what the exclusive tenant gate did for Bundles
    /// before the lock plan (#1637). A writer that does not take this lock can
    /// create a match, or turn a resource into one, while the search runs, and
    /// the Bundle then creates a duplicate:
    ///
    /// * a plain `POST` or `PUT` in another Bundle (its entries carry no
    ///   criteria), or a `PATCH` that makes a resource match;
    /// * a single-resource create, update or `PATCH`, which holds the tenant
    ///   gate shared plus its own resource key, and so runs beside this Bundle.
    ///
    /// That is the same class as the race the lock already leaves open between
    /// Bundles whose criteria differ but match one resource (`identifier=...`
    /// against `name=...`), and as the one that existed before #1487 took any
    /// lock at all. Also reopened, with a smaller effect: a resource the search
    /// matched can be deleted by a concurrent Bundle holding its key before this
    /// one commits, so the Bundle then writes references to a deleted resource.
    pub(crate) async fn lock_criteria(
        &mut self,
        resource_type: &str,
        criteria: &str,
    ) -> StorageResult<CriteriaLock> {
        let Some(key) = self.criteria_key_to_take(resource_type, criteria)? else {
            return Ok(CriteriaLock::Unneeded);
        };
        // The outcome is computed before `self` is touched, so the borrow of
        // the client ends first.
        let outcome = match self.client() {
            Ok(client) => match try_criteria_lock(client, key).await {
                Ok(true) => Ok(CriteriaLock::Held),
                Ok(false) => wait_for_criteria_lock(client, key)
                    .await
                    .map(|()| CriteriaLock::Waited),
                Err(error) => Err(error),
            },
            Err(error) => Err(error),
        };
        match outcome {
            Ok(lock) => {
                if lock == CriteriaLock::Held {
                    self.criteria_held.insert(key);
                }
                Ok(lock)
            }
            Err(error) => {
                self.poisoned = true;
                Err(error)
            }
        }
    }

    /// Takes the criteria lock `EXCLUSIVE`, waiting for its holder, after
    /// [`PostgresTransaction::lock_criteria`] returned [`CriteriaLock::Waited`]
    /// and the search that followed still found nothing.
    ///
    /// Returns `true` when the key was taken and is held to COMMIT: the caller
    /// must search again and create only if that still misses. Returns `false`
    /// when there is nothing to take (see [`CriteriaLock::Unneeded`]). Failures
    /// are as for `lock_criteria`.
    pub(crate) async fn hold_criteria(
        &mut self,
        resource_type: &str,
        criteria: &str,
    ) -> StorageResult<bool> {
        let Some(key) = self.criteria_key_to_take(resource_type, criteria)? else {
            return Ok(false);
        };
        let outcome = match self.client() {
            Ok(client) => acquire_criteria_lock(client, key).await,
            Err(error) => Err(error),
        };
        if let Err(error) = outcome {
            self.poisoned = true;
            return Err(error);
        }
        self.criteria_held.insert(key);
        Ok(true)
    }

    /// The criteria key a conditional create must still take, if any: `None`
    /// when this transaction takes no criteria locks, the criteria name nothing
    /// to match on, or the key is already held.
    fn criteria_key_to_take(
        &mut self,
        resource_type: &str,
        criteria: &str,
    ) -> StorageResult<Option<i32>> {
        self.ensure_usable()?;
        if !self.criteria_locks {
            return Ok(None);
        }
        match criteria_key_for(self.tenant.tenant_id().as_str(), resource_type, criteria) {
            Ok(Some(key)) if self.criteria_held.contains(&key) => Ok(None),
            Ok(key) => Ok(key),
            Err(error) => {
                self.poisoned = true;
                Err(error)
            }
        }
    }

    /// Sends every buffered create.
    ///
    /// # Why buffer at all
    ///
    /// A transaction bundle is the import path, and run 33029355759's import
    /// wrote 1,630,685 resources through 1,630,685 executions of the
    /// single-resource insert (1,018 s of Postgres execution) and ~1.6M
    /// executions of the index insert. Each carried one bind, one executor
    /// start/stop and one round trip for a payload of one resource. Buffering
    /// [`MAX_PENDING_RESOURCES`] of them turns a 1,632-entry bundle's 3,264
    /// statements into 26 — the same rows, the same order, ~99.2% fewer
    /// statements.
    ///
    /// # Why a conflict can be reported late
    ///
    /// `create` used to learn on the spot that its row conflicted, because it
    /// sent the insert itself. Buffered, it cannot: the conflict is discovered
    /// when the batch lands. The two are equivalent for a transaction bundle —
    /// it is all-or-nothing, so an entry that conflicts rolls the whole bundle
    /// back either way, and the entry index is preserved through
    /// [`DeferredConflict::ordinal`].
    ///
    /// They are *not* equivalent for a caller that catches the error and
    /// commits anyway: entries the unbatched path would never have attempted
    /// are already inserted by the time the conflict is seen. So a conflict
    /// poisons the transaction — [`Transaction::commit`] refuses and rolls
    /// back instead. The one caller that does contain per-entry failures, the
    /// bulk-submit batch ingest, scopes each entry in a savepoint whose
    /// [`rollback_to_savepoint`](Self::rollback_to_savepoint) undoes the
    /// conflicting batch and lifts the poison — see `savepoint` for why that
    /// batch can only ever hold the one entry's creates.
    pub(crate) async fn flush(&mut self) -> StorageResult<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let pending = std::mem::take(&mut self.pending);
        self.pending_index_rows = 0;

        let conflict = {
            let client = self.client()?;
            let tenant_id = self.tenant.tenant_id().as_str();
            match flush_pending(client, tenant_id, &pending).await {
                Ok(conflict) => conflict,
                Err(error) => {
                    self.poisoned = true;
                    return Err(error);
                }
            }
        };

        if let Some(conflict) = conflict {
            let message = format!("{}/{} already exists", conflict.resource_type, conflict.id);
            let resource_type = conflict.resource_type.clone();
            let id = conflict.id.clone();
            self.conflict = Some(conflict);
            tracing::debug!("transaction flush found a conflicting create: {}", message);
            return Err(StorageError::Resource(ResourceError::AlreadyExists {
                resource_type,
                id,
            }));
        }

        if self.defer_search_indexing && !self.search_offloaded {
            // One ledger row per type at commit, as for deferred updates: a
            // transaction sends its creates in several batches, and a row
            // per type for each batch adds up over a bulk load.
            for created in &pending {
                match self.deferred_dirty.get_mut(&created.resource_type) {
                    Some(earliest) => *earliest = (*earliest).min(created.last_updated),
                    None => {
                        self.deferred_dirty
                            .insert(created.resource_type.clone(), created.last_updated);
                    }
                }
            }
        }

        {
            let client = self.client()?;
            let tenant_id = self.tenant.tenant_id().as_str();
            let dirty_res: StorageResult<()> = async {
                if self.search_offloaded {
                    let mut seen: HashSet<&str> = HashSet::new();
                    for created in &pending {
                        if seen.insert(created.resource_type.as_str()) {
                            mark_search_index_dirty_offloaded_pg(
                                client,
                                tenant_id,
                                &created.resource_type,
                            )
                            .await?;
                        }
                    }
                } else if !self.defer_search_indexing {
                    let mut incomplete_types: HashSet<&str> = HashSet::new();
                    for created in &pending {
                        if created.extraction_incomplete
                            && incomplete_types.insert(created.resource_type.as_str())
                        {
                            mark_search_index_dirty_pg(
                                client,
                                tenant_id,
                                &created.resource_type,
                                None,
                            )
                            .await?;
                        }
                    }
                }
                let overlay_sps: Vec<&Value> = pending
                    .iter()
                    .filter(|created| {
                        created.resource_type == "SearchParameter"
                            && self
                                .backend
                                .tenant_registries()
                                .create_affects_overlay(&created.data)
                    })
                    .map(|created| &created.data)
                    .collect();
                if !overlay_sps.is_empty() {
                    mark_search_parameter_dirty_pg(client, tenant_id, &overlay_sps).await?;
                }
                Ok(())
            }
            .await;
            if let Err(error) = dirty_res {
                self.poisoned = true;
                return Err(error);
            }
        }

        if !self.search_offloaded && !self.defer_search_indexing {
            let client = self.client()?;
            let tenant_id = self.tenant.tenant_id().as_str();
            for created in &pending {
                if let Err(error) = self
                    .backend
                    .index_fts_content_guarded(
                        client,
                        tenant_id,
                        &created.resource_type,
                        &created.id,
                        &created.data,
                    )
                    .await
                {
                    self.poisoned = true;
                    return Err(error);
                }
            }
        }

        Ok(())
    }

    /// Refuses to keep using a transaction that has already lost an entry.
    fn ensure_usable(&self) -> StorageResult<()> {
        if !self.active || self.conflict.is_some() || self.poisoned {
            return Err(StorageError::Transaction(
                TransactionError::InvalidTransaction,
            ));
        }
        Ok(())
    }

    /// Refuses a resource the transaction's lock plan does not cover.
    ///
    /// `minted` is true for a `create` of an id this transaction generated. It
    /// needs no key when the plan says so ([`LockPlan::minted_creates`]): the
    /// identity is unpublished until `COMMIT`, so no other transaction can
    /// address it, and the primary key still arbitrates if one somehow did. A
    /// SearchParameter is refused regardless, minted or not, because its writer
    /// needs the exclusive gate.
    fn ensure_planned_key(
        &mut self,
        resource_type: &str,
        id: &str,
        minted: bool,
    ) -> StorageResult<()> {
        let Some(keys) = &self.planned_keys else {
            return Ok(());
        };
        let covered = (minted && self.minted_creates)
            || keys.contains(&(resource_type.to_string(), id.to_string()));
        if resource_type == "SearchParameter" || !covered {
            self.poisoned = true;
            let reason =
                format!("resource {resource_type}/{id} was not in the transaction lock plan");
            self.plan_violation = Some(reason.clone());
            return Err(StorageError::Transaction(TransactionError::RolledBack {
                reason,
            }));
        }
        Ok(())
    }

    async fn refresh_search_snapshot_if_dirty(&mut self) -> StorageResult<()> {
        if self.search_snapshot_dirty {
            self.flush().await?;
            let extracts = !self.search_offloaded && !self.defer_search_indexing;
            let extractor = match self
                .backend
                // The snapshot is dirty because this transaction wrote a
                // SearchParameter: read it, but keep it out of the cache
                // until the commit (see `write_extractor`).
                .write_extractor(
                    self.client()?,
                    self.tenant.tenant_id().as_str(),
                    extracts,
                    true,
                )
                .await
            {
                Ok(extractor) => extractor,
                Err(error) => {
                    self.poisoned = true;
                    return Err(error);
                }
            };
            self.search_extractor = Arc::new(extractor);
            self.search_snapshot_dirty = false;
        }
        Ok(())
    }
}

/// Writes one batch of buffered creates.
///
/// Returns the first create (in `create` order) whose row was not inserted
/// because its key was already taken. On that path the index rows are
/// deliberately *not* written: the caller poisons the transaction, so the only
/// way out is a rollback, and writing 3,000 index rows that are about to be
/// discarded would be pure cost.
async fn flush_pending(
    client: &deadpool_postgres::Client,
    tenant_id: &str,
    pending: &[PendingCreate],
) -> StorageResult<Option<DeferredConflict>> {
    for p in pending {
        debug_assert!(
            !p.data.is_object() || p.data.get("id").and_then(|v| v.as_str()) == Some(p.id.as_str()),
            "PostgreSQL flush_pending data.id invariant violated: column id={:?}, data.id={:?}",
            p.id,
            p.data.get("id")
        );
    }
    let resource_types: Vec<&str> = pending.iter().map(|p| p.resource_type.as_str()).collect();
    let ids: Vec<&str> = pending.iter().map(|p| p.id.as_str()).collect();
    let version_ids: Vec<&str> = pending.iter().map(|p| p.version_id.as_str()).collect();
    let data: Vec<&Value> = pending.iter().map(|p| &p.data).collect();
    let last_updated: Vec<DateTime<Utc>> = pending.iter().map(|p| p.last_updated).collect();
    let fhir_versions: Vec<&str> = pending.iter().map(|p| p.fhir_version.as_str()).collect();

    let inserted = query_cached(
        client,
        INSERT_RESOURCES_SQL,
        &[
            &tenant_id,
            &resource_types,
            &ids,
            &version_ids,
            &data,
            &last_updated,
            &fhir_versions,
        ],
    )
    .await
    .map_err(|e| internal_error(format!("Failed to insert resources: {}", e)))?;

    let mut inserted_keys: HashSet<(String, String)> = HashSet::with_capacity(inserted.len());
    for row in &inserted {
        inserted_keys.insert((row.get::<_, String>(0), row.get::<_, String>(1)));
    }

    let attempted: Vec<(&str, &str)> = pending
        .iter()
        .map(|p| (p.resource_type.as_str(), p.id.as_str()))
        .collect();
    if let Some(position) = first_unaccounted_key(&attempted, &mut inserted_keys) {
        let entry = &pending[position];
        return Ok(Some(DeferredConflict {
            ordinal: entry.ordinal,
            resource_type: entry.resource_type.clone(),
            id: entry.id.clone(),
        }));
    }

    let batches: Vec<(&str, &str, &[IndexRow])> = pending
        .iter()
        .filter(|p| !p.index_rows.is_empty())
        .map(|p| {
            (
                p.resource_type.as_str(),
                p.id.as_str(),
                p.index_rows.as_slice(),
            )
        })
        .collect();
    PostgresSearchIndexWriter::insert_rows_multi(client, tenant_id, &batches).await?;

    Ok(None)
}

/// Position of the first attempted key that `inserted` cannot account for.
///
/// `inserted` is the set of keys the statement reported as inserted, and it is
/// *consumed* as it matches. A primary key can come back at most once, so when
/// the same key was attempted twice in one batch the first attempt takes the
/// single match and the second is reported as the conflict — which is exactly
/// what the unbatched path did, where the first `create` inserted the row and
/// the second saw `ON CONFLICT DO NOTHING` skip it.
fn first_unaccounted_key(
    attempted: &[(&str, &str)],
    inserted: &mut HashSet<(String, String)>,
) -> Option<usize> {
    attempted.iter().position(|(resource_type, id)| {
        !inserted.remove(&((*resource_type).to_string(), (*id).to_string()))
    })
}

#[async_trait]
impl Transaction for PostgresTransaction {
    async fn create(
        &mut self,
        resource_type: &str,
        resource: Value,
    ) -> StorageResult<StoredResource> {
        self.tenant
            .check_permission(Operation::Create, resource_type)?;

        self.ensure_usable()?;

        // Get or generate ID
        let payload_id = resource
            .get("id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let minted = payload_id.as_ref().is_none_or(|id| {
            self.pinned_mints
                .contains(&(resource_type.to_string(), id.clone()))
        });
        let id = payload_id.unwrap_or_else(crate::types::new_resource_id);
        self.ensure_planned_key(resource_type, &id, minted)?;
        self.refresh_search_snapshot_if_dirty().await?;

        // Build the resource with id and resourceType
        let mut data = resource;
        if let Some(obj) = data.as_object_mut() {
            obj.insert("id".to_string(), Value::String(id.clone()));
            obj.insert(
                "resourceType".to_string(),
                Value::String(resource_type.to_string()),
            );
        }
        debug_assert!(
            !data.is_object() || data.get("id").and_then(Value::as_str) == Some(id.as_str()),
            "resources.data->>'id' must match resources.id on transaction create"
        );

        let now = Utc::now();
        let version_id = "1";
        let fhir_version_str = self.fhir_version.as_mime_param();

        // The index rows are built here rather than at flush time so that an
        // extraction failure is still raised by the `create` call that caused
        // it — it is the one per-entry error on this path that is not a
        // conflict, and it must keep naming its own entry.
        let (index_rows, extraction_incomplete) =
            if self.search_offloaded || self.defer_search_indexing {
                (Vec::new(), false)
            } else {
                let (values, incomplete) = self
                    .search_extractor
                    .extract_checked(&data, resource_type)
                    .map_err(|e| {
                        internal_error(format!("Search parameter extraction failed: {}", e))
                    })?;
                let mut rows = PostgresSearchIndexWriter::build_rows(
                    resource_type,
                    &id,
                    now,
                    self.index_layout,
                    self.max_composite_rows,
                    values,
                );
                for contained in self.search_extractor.extract_contained(&data) {
                    rows.extend(PostgresSearchIndexWriter::build_contained_rows(
                        (resource_type, &id),
                        (&contained.contained_type, &contained.local_id),
                        &contained.values,
                    ));
                }
                (rows, incomplete)
            };

        let ordinal = self.creates_seen;
        self.creates_seen += 1;
        self.pending_index_rows += index_rows.len();
        self.pending.push(PendingCreate {
            ordinal,
            resource_type: resource_type.to_string(),
            id: id.clone(),
            version_id: version_id.to_string(),
            data: data.clone(),
            last_updated: now,
            fhir_version: fhir_version_str.to_string(),
            index_rows,
            extraction_incomplete,
        });
        if resource_type == "SearchParameter" {
            self.search_snapshot_dirty = true;
        }

        if self.pending.len() >= MAX_PENDING_RESOURCES
            || self.pending_index_rows >= MAX_PENDING_INDEX_ROWS
        {
            self.flush().await?;
        }

        Ok(StoredResource::from_storage(
            resource_type,
            &id,
            version_id,
            self.tenant.tenant_id().clone(),
            data,
            now,
            now,
            None,
            self.fhir_version,
        ))
    }

    async fn read(
        &mut self,
        resource_type: &str,
        id: &str,
    ) -> StorageResult<Option<StoredResource>> {
        self.read_resource(resource_type, id, false).await
    }

    async fn update(
        &mut self,
        current: &StoredResource,
        mut resource: Value,
    ) -> StorageResult<StoredResource> {
        // Tags and security labels the update leaves out are kept (#2562).
        merge_update_meta(current.content(), &mut resource);
        self.write_revision(current, resource, false).await
    }

    async fn delete(&mut self, resource_type: &str, id: &str) -> StorageResult<()> {
        self.tenant
            .check_permission(Operation::Delete, resource_type)?;

        self.ensure_usable()?;
        self.ensure_planned_key(resource_type, id, false)?;

        // Buffered creates must be visible to everything that is not another
        // create. This is what keeps `read`/`update`/`delete` — and therefore a
        // bundle's PUT and DELETE entries, conditional or not — seeing exactly
        // what they saw before: the batch is a wire-level optimisation, never a
        // change of visibility inside the transaction.
        self.flush().await?;
        self.poisoned = true;

        let client = self.client()?;
        let tenant_id = self.tenant.tenant_id().as_str();

        // Check if resource exists
        let row = query_opt_cached(
            client,
            "SELECT version_id, data, fhir_version FROM resources
                 WHERE tenant_id = $1 AND resource_type = $2 AND id = $3 AND is_deleted = FALSE",
            &[&tenant_id, &resource_type, &id],
        )
        .await
        .map_err(|e| internal_error(format!("Failed to check resource: {}", e)))?;

        let (current_version, data, fhir_version_str) = match row {
            Some(row) => {
                let v: String = row.get(0);
                let d: serde_json::Value = row.get(1);
                let f: String = row.get(2);
                (v, d, f)
            }
            None => {
                // Nothing to delete. Only a `SELECT` has run since the flush,
                // so the transaction is as usable as before this call, and a
                // caller that answers this as a no-op (#2523) must still be able
                // to commit.
                self.poisoned = false;
                return Err(StorageError::Resource(ResourceError::NotFound {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                }));
            }
        };

        let now = Utc::now();
        let new_version: u64 = current_version.parse().unwrap_or(0) + 1;
        let new_version_str = new_version.to_string();
        let is_deleted = true;

        // Soft delete the resource
        execute_cached(
                client,
                "UPDATE resources SET is_deleted = TRUE, deleted_at = $1, version_id = $2, last_updated = $1
                 WHERE tenant_id = $3 AND resource_type = $4 AND id = $5",
                &[&now, &new_version_str, &tenant_id, &resource_type, &id],
            )
            .await
            .map_err(|e| internal_error(format!("Failed to delete resource: {}", e)))?;

        // Insert deletion record into history
        execute_cached(
                client,
                "INSERT INTO resource_history (tenant_id, resource_type, id, version_id, data, last_updated, is_deleted, fhir_version)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
                &[&tenant_id, &resource_type, &id, &new_version_str, &data, &now, &is_deleted, &fhir_version_str],
            )
            .await
            .map_err(|e| internal_error(format!("Failed to insert deletion history: {}", e)))?;

        if !self.search_offloaded {
            execute_cached(
                client,
                "DELETE FROM search_index WHERE tenant_id = $1 AND resource_type = $2 AND resource_id = $3",
                &[&tenant_id, &resource_type, &id],
            )
            .await
            .map_err(|e| internal_error(format!("Failed to delete search index: {e}")))?;
            execute_cached(
                client,
                "DELETE FROM resource_fts WHERE tenant_id = $1 AND resource_type = $2 AND resource_id = $3",
                &[&tenant_id, &resource_type, &id],
            )
            .await
            .map_err(|e| internal_error(format!("Failed to delete FTS index: {e}")))?;
        }
        if resource_type == "SearchParameter" {
            mark_search_parameter_dirty_pg(client, tenant_id, &[&data]).await?;
            self.search_snapshot_dirty = true;
        }
        self.poisoned = false;

        Ok(())
    }

    async fn commit(mut self: Box<Self>) -> StorageResult<()> {
        if !self.active {
            return Err(StorageError::Transaction(
                TransactionError::InvalidTransaction,
            ));
        }

        // A transaction that lost an entry to a conflict cannot be committed:
        // see `flush`. Roll it back here rather than leaving it to `Drop`, so
        // the caller gets a definite answer.
        if self.conflict.is_some() || self.poisoned {
            let rolled_back = match self.client.as_ref() {
                Some(client) => client.batch_execute("ROLLBACK").await.is_ok(),
                None => false,
            };
            self.active = !rolled_back;
            self.pending.clear();
            return Err(StorageError::Transaction(TransactionError::RolledBack {
                reason: "a bundle entry conflicted or violated its lock plan".to_string(),
            }));
        }

        // Anything still buffered is part of this commit. A failure here leaves
        // `active` set, so `Drop` still rolls the transaction back.
        self.flush().await?;
        self.flush_deferred_dirty().await?;

        if let Some(client) = self.client.as_ref() {
            client.batch_execute("COMMIT").await.map_err(|e| {
                StorageError::Transaction(TransactionError::RolledBack {
                    reason: format!("Commit failed: {}", e),
                })
            })?;
        }

        self.active = false;
        Ok(())
    }

    async fn rollback(mut self: Box<Self>) -> StorageResult<()> {
        if !self.active {
            return Err(StorageError::Transaction(
                TransactionError::InvalidTransaction,
            ));
        }

        // Buffered creates were never sent, so a rollback simply drops them.
        self.pending.clear();
        self.pending_index_rows = 0;

        if let Some(client) = self.client.as_ref() {
            client.batch_execute("ROLLBACK").await.map_err(|e| {
                StorageError::Transaction(TransactionError::RolledBack {
                    reason: format!("Rollback failed: {}", e),
                })
            })?;
        }

        self.active = false;
        Ok(())
    }

    fn tenant(&self) -> &TenantContext {
        &self.tenant
    }

    fn is_active(&self) -> bool {
        self.active
    }
}

impl Drop for PostgresTransaction {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        self.pending.clear();
        let Some(client) = self.client.take() else {
            return;
        };
        self.backend.cleanup_tracker.settle_on_drop(client, None);
    }
}

/// The transaction-scoped search surface (#859).
///
/// Runs the backend's search body on this transaction's client, so the match
/// set includes what earlier entries of the same bundle wrote (#511).
/// Buffered creates are flushed first, exactly as `read` does, so they are
/// visible too; a bundle that resolves criteria on every entry therefore
/// forfeits create batching, which is the correct trade.
#[async_trait]
impl ConditionalTransaction for PostgresTransaction {
    async fn find_matching(
        &mut self,
        resource_type: &str,
        criteria: &[SearchParameter],
    ) -> StorageResult<Vec<StoredResource>> {
        if criteria.is_empty() {
            return Ok(Vec::new());
        }
        let query = conditional_query(resource_type, criteria);
        self.flush().await?;
        let client = self.client()?;
        let result = self
            .backend
            .search_with_client(client, &self.tenant, &query, None)
            .await?;
        Ok(result.resources.items)
    }
}

#[async_trait]
impl TransactionProvider for PostgresBackend {
    type Transaction = PostgresTransaction;

    async fn begin_transaction(
        &self,
        tenant: &TenantContext,
        options: TransactionOptions,
    ) -> StorageResult<Self::Transaction> {
        let client = self.get_client().await?;
        PostgresTransaction::new(
            self,
            client,
            tenant.clone(),
            None,
            options,
            false,
            OverlayFreshness::WithinTtl,
        )
        .await
    }
}

#[cfg(test)]
mod reindex_groups_tests {
    use super::*;
    use crate::backends::postgres::PostgresConfig;
    use crate::tenant::{TenantId, TenantPermissions};
    use serde_json::json;
    use testcontainers::ImageExt;
    use testcontainers::runners::AsyncRunner;
    use testcontainers_modules::postgres::Postgres;
    use tokio::sync::OnceCell;

    struct SharedPg {
        host: String,
        port: u16,
        _container: testcontainers::ContainerAsync<Postgres>,
    }

    static SHARED_PG: OnceCell<SharedPg> = OnceCell::const_new();

    async fn backend() -> PostgresBackend {
        let pg = SHARED_PG
            .get_or_init(|| async {
                let run_id = std::env::var("GITHUB_RUN_ID").unwrap_or_default();
                let container = crate::container_cleanup::with_cleanup_label(
                    Postgres::default()
                        .with_tag("16-alpine")
                        .with_label("github.run_id", &run_id),
                )
                .start()
                .await
                .expect("start PostgreSQL 16 testcontainer");
                SharedPg {
                    host: container.get_host().await.expect("host").to_string(),
                    port: container.get_host_port_ipv4(5432).await.expect("port"),
                    _container: container,
                }
            })
            .await;
        let backend = PostgresBackend::new(PostgresConfig {
            host: pg.host.clone(),
            port: pg.port,
            dbname: "postgres".into(),
            user: "postgres".into(),
            password: Some("postgres".into()),
            max_connections: 2,
            ..Default::default()
        })
        .await
        .expect("backend");
        backend.init_schema().await.expect("schema");
        backend
    }

    async fn assert_restore_rows(
        tx: &PostgresTransaction,
        versions: &[(&str, bool)],
        tag: Option<&str>,
    ) {
        let client = tx.client().unwrap();
        let rows = client
            .query(
                "SELECT version_id, is_deleted FROM resource_history
             WHERE tenant_id = $1 AND resource_type = 'Patient' AND id = 'restored'
             ORDER BY version_id::integer",
                &[&tx.tenant.tenant_id().as_str()],
            )
            .await
            .unwrap();
        let actual: Vec<(String, bool)> = rows.iter().map(|row| (row.get(0), row.get(1))).collect();
        assert_eq!(
            actual,
            versions
                .iter()
                .map(|(v, deleted)| (v.to_string(), *deleted))
                .collect::<Vec<_>>()
        );
        let rows = client
            .query(
                "SELECT value_token_code FROM search_index
             WHERE tenant_id = $1 AND resource_type = 'Patient' AND resource_id = 'restored'
               AND param_name = '_tag'",
                &[&tx.tenant.tenant_id().as_str()],
            )
            .await
            .unwrap();
        let tags: Vec<String> = rows.iter().map(|row| row.get(0)).collect();
        assert_eq!(
            tags,
            tag.into_iter().map(str::to_string).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn restore_handles_a_legacy_tombstone_without_deleted_at() {
        let backend = backend().await;
        let tenant = TenantContext::new(
            TenantId::new("restore-legacy-tombstone"),
            TenantPermissions::full_access(),
        );
        let mut tx = backend
            .begin_transaction(&tenant, TransactionOptions::default())
            .await
            .unwrap();
        let body = json!({"resourceType":"Patient", "id":"legacy-tombstone"});
        tx.create("Patient", body.clone()).await.unwrap();
        tx.delete("Patient", "legacy-tombstone").await.unwrap();
        tx.transaction_client()
            .await
            .unwrap()
            .execute(
                "UPDATE resources SET deleted_at = NULL WHERE tenant_id = $1 \
                 AND id = 'legacy-tombstone'",
                &[&tenant.tenant_id().as_str()],
            )
            .await
            .unwrap();
        assert!(
            tx.read("Patient", "legacy-tombstone")
                .await
                .unwrap()
                .is_none()
        );
        let deleted = tx
            .read_including_deleted("Patient", "legacy-tombstone")
            .await
            .unwrap()
            .unwrap();
        assert!(deleted.is_deleted());
        assert_eq!(deleted.deleted_at(), Some(deleted.last_modified()));
        let restored = tx.restore(&deleted, body).await.unwrap();
        assert_eq!(restored.version_id(), "3");
        assert!(!restored.is_deleted());
        Box::new(tx).rollback().await.unwrap();
    }

    #[tokio::test]
    async fn restore_preserves_history_and_indexes_across_commit_and_rollback() {
        let backend = backend().await;
        let tenant = TenantContext::new(
            TenantId::new("restore-revisions"),
            TenantPermissions::full_access(),
        );
        let body = |tag| {
            json!({"resourceType":"Patient", "id":"restored",
            "meta":{"tag":[{"system":"http://example.com/tags", "code":tag}]}})
        };
        let mut tx = backend
            .begin_transaction(&tenant, TransactionOptions::default())
            .await
            .unwrap();
        let created = tx.create("Patient", body("original")).await.unwrap();
        // This also exercises PostgreSQL's buffered-create flush.
        assert_eq!(
            tx.read_including_deleted("Patient", "restored")
                .await
                .unwrap()
                .unwrap()
                .version_id(),
            "1"
        );
        assert!(matches!(
            tx.restore(&created, body("invalid")).await,
            Err(StorageError::Validation(_))
        ));
        tx.delete("Patient", "restored").await.unwrap();
        assert!(tx.read("Patient", "restored").await.unwrap().is_none());
        let deleted = tx
            .read_including_deleted("Patient", "restored")
            .await
            .unwrap()
            .unwrap();
        assert!(deleted.is_deleted());
        assert!(deleted.deleted_at().is_some());
        assert_eq!(deleted.version_id(), "2");
        assert_restore_rows(&tx, &[("1", false), ("2", true)], None).await;
        Box::new(tx).commit().await.unwrap();

        let mut tx = backend
            .begin_transaction(&tenant, TransactionOptions::default())
            .await
            .unwrap();
        let restored = tx.restore(&deleted, body("rolled-back")).await.unwrap();
        assert_eq!(restored.version_id(), "3");
        assert!(!restored.is_deleted());
        assert_eq!(restored.fhir_version(), created.fhir_version());
        assert_eq!(
            tx.read("Patient", "restored")
                .await
                .unwrap()
                .unwrap()
                .version_id(),
            "3"
        );
        assert_restore_rows(
            &tx,
            &[("1", false), ("2", true), ("3", false)],
            Some("rolled-back"),
        )
        .await;
        Box::new(tx).rollback().await.unwrap();

        let mut tx = backend
            .begin_transaction(&tenant, TransactionOptions::default())
            .await
            .unwrap();
        assert!(tx.read("Patient", "restored").await.unwrap().is_none());
        assert_eq!(
            tx.read_including_deleted("Patient", "restored")
                .await
                .unwrap()
                .unwrap()
                .version_id(),
            "2"
        );
        assert_restore_rows(&tx, &[("1", false), ("2", true)], None).await;
        tx.restore(&deleted, body("committed")).await.unwrap();
        Box::new(tx).commit().await.unwrap();

        let mut tx = backend
            .begin_transaction(&tenant, TransactionOptions::default())
            .await
            .unwrap();
        let read = tx.read("Patient", "restored").await.unwrap().unwrap();
        assert_eq!(read.version_id(), "3");
        assert_eq!(read.fhir_version(), created.fhir_version());
        assert_eq!(read.content(), &body("committed"));
        assert_restore_rows(
            &tx,
            &[("1", false), ("2", true), ("3", false)],
            Some("committed"),
        )
        .await;
        assert!(matches!(
            tx.restore(&deleted, body("must-not-overwrite-live")).await,
            Err(StorageError::Resource(ResourceError::NotFound { .. }))
        ));
        Box::new(tx).rollback().await.unwrap();
        let mut tx = backend
            .begin_transaction(&tenant, TransactionOptions::default())
            .await
            .unwrap();
        assert_eq!(
            tx.read("Patient", "restored")
                .await
                .unwrap()
                .unwrap()
                .version_id(),
            "3"
        );
        tx.delete("Patient", "restored").await.unwrap();
        Box::new(tx).commit().await.unwrap();

        // The same old tombstone must not overwrite a later delete revision.
        let mut tx = backend
            .begin_transaction(&tenant, TransactionOptions::default())
            .await
            .unwrap();
        assert!(matches!(
            tx.restore(&deleted, body("stale")).await,
            Err(StorageError::Concurrency(ConcurrencyError::VersionConflict {
                expected_version,
                actual_version,
                ..
            })) if expected_version == "2" && actual_version == "4"
        ));
        Box::new(tx).rollback().await.unwrap();
        let mut tx = backend
            .begin_transaction(&tenant, TransactionOptions::default())
            .await
            .unwrap();
        assert_eq!(
            tx.read_including_deleted("Patient", "restored")
                .await
                .unwrap()
                .unwrap()
                .version_id(),
            "4"
        );
        assert_restore_rows(
            &tx,
            &[("1", false), ("2", true), ("3", false), ("4", true)],
            None,
        )
        .await;
        Box::new(tx).rollback().await.unwrap();
    }

    #[tokio::test]
    async fn restore_rejects_a_tombstone_from_another_tenant() {
        let backend = backend().await;
        let tenant = TenantContext::new(
            TenantId::new("restore-tenant-validation"),
            TenantPermissions::full_access(),
        );
        let mut tx = backend
            .begin_transaction(&tenant, TransactionOptions::default())
            .await
            .unwrap();
        tx.create("Patient", json!({"id":"restored"}))
            .await
            .unwrap();
        tx.delete("Patient", "restored").await.unwrap();
        let deleted = tx
            .read_including_deleted("Patient", "restored")
            .await
            .unwrap()
            .unwrap();
        Box::new(tx).commit().await.unwrap();
        let other = TenantContext::new(
            TenantId::new("restore-other-tenant"),
            TenantPermissions::full_access(),
        );
        let mut tx = backend
            .begin_transaction(&other, TransactionOptions::default())
            .await
            .unwrap();
        assert!(matches!(
            tx.restore(&deleted, json!({"resourceType":"Patient"}))
                .await,
            Err(StorageError::Validation(_))
        ));
        assert!(
            tx.read_including_deleted("Patient", "restored")
                .await
                .unwrap()
                .is_none()
        );
        Box::new(tx).rollback().await.unwrap();
    }

    #[tokio::test]
    async fn transaction_client_flushes_buffered_writes_and_rolls_back_extensions() {
        let backend = backend().await;
        let tenant = TenantContext::new(
            TenantId::new("transaction-client-extension"),
            TenantPermissions::full_access(),
        );
        let mut transaction = backend
            .begin_transaction(&tenant, TransactionOptions::default())
            .await
            .unwrap();
        transaction
            .create(
                "Patient",
                json!({"resourceType":"Patient","id":"buffered-extension"}),
            )
            .await
            .unwrap();
        assert_eq!(
            transaction.pending.len(),
            1,
            "fixture must exercise buffered create"
        );
        let before: i64 = transaction
            .client()
            .unwrap()
            .query_one(
                "SELECT COUNT(*) FROM resources WHERE tenant_id = $1 AND id = 'buffered-extension'",
                &[&tenant.tenant_id().as_str()],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(
            before, 0,
            "create must not reach SQL before the extension accessor"
        );

        let table = format!("extension_{}", uuid::Uuid::new_v4().simple());
        let client = transaction.transaction_client().await.unwrap();
        let visible = client
            .query_one(
                "SELECT (SELECT COUNT(*) FROM resources WHERE tenant_id = $1 \
                 AND id = 'buffered-extension'),
                    (SELECT COUNT(*) FROM resource_history WHERE tenant_id = $1 \
                    AND id = 'buffered-extension')",
                &[&tenant.tenant_id().as_str()],
            )
            .await
            .unwrap();
        assert_eq!(visible.get::<_, i64>(0), 1);
        assert_eq!(visible.get::<_, i64>(1), 1);
        client
            .batch_execute(&format!("CREATE TABLE {table}(resource_id TEXT NOT NULL)"))
            .await
            .unwrap();
        client
            .execute(
                &format!(
                    "INSERT INTO {table} SELECT id FROM resources WHERE tenant_id = $1 \
                     AND id = 'buffered-extension'"
                ),
                &[&tenant.tenant_id().as_str()],
            )
            .await
            .unwrap();
        let extension_rows: i64 = client
            .query_one(&format!("SELECT COUNT(*) FROM {table}"), &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(extension_rows, 1);
        assert!(transaction.pending.is_empty());
        Box::new(transaction).rollback().await.unwrap();

        let observer = backend.get_client().await.unwrap();
        let remaining = observer
            .query_one(
                "SELECT (SELECT COUNT(*) FROM resources WHERE tenant_id = $1 \
                 AND id = 'buffered-extension'),
                    (SELECT COUNT(*) FROM resource_history WHERE tenant_id = $1 \
                    AND id = 'buffered-extension'),
                    to_regclass($2::text) IS NULL",
                &[&tenant.tenant_id().as_str(), &table],
            )
            .await
            .unwrap();
        assert_eq!(remaining.get::<_, i64>(0), 0);
        assert_eq!(remaining.get::<_, i64>(1), 0);
        assert!(
            remaining.get::<_, bool>(2),
            "extension DDL must roll back with raw/history writes"
        );
    }

    #[tokio::test]
    async fn unexpected_key_poison_prevents_commit() {
        let backend = backend().await;
        let tenant = TenantContext::new(
            TenantId::new("planned-poison"),
            TenantPermissions::full_access(),
        );
        let mut transaction = backend
            .begin_planned_transaction(
                &tenant,
                TransactionOptions::default(),
                vec![("Patient".into(), "allowed".into())],
            )
            .await
            .expect("begin planned transaction");
        transaction
            .create("Patient", json!({"resourceType":"Patient","id":"allowed"}))
            .await
            .expect("planned create");
        let error = transaction
            .create(
                "Patient",
                json!({"resourceType":"Patient","id":"unexpected"}),
            )
            .await
            .expect_err("unplanned key rejected");
        assert!(
            error
                .to_string()
                .contains("not in the transaction lock plan")
        );
        assert!(Box::new(transaction).commit().await.is_err());
        let client = backend.get_client().await.expect("observer");
        let count: i64 = client
            .query_one(
                "SELECT count(*) FROM resources WHERE tenant_id = $1 AND resource_type = 'Patient'",
                &[&tenant.tenant_id().as_str()],
            )
            .await
            .expect("count durable resources")
            .get(0);
        assert_eq!(
            count, 0,
            "poisoned transaction must roll back earlier writes"
        );
    }

    #[tokio::test]
    async fn savepoint_rollback_clears_unexpected_key_poison() {
        let backend = backend().await;
        let tenant = TenantContext::new(
            TenantId::new("planned-savepoint"),
            TenantPermissions::full_access(),
        );
        let mut transaction = backend
            .begin_planned_transaction(
                &tenant,
                TransactionOptions::default(),
                vec![("Patient".into(), "allowed".into())],
            )
            .await
            .expect("begin planned transaction");
        transaction
            .create("Patient", json!({"resourceType":"Patient","id":"allowed"}))
            .await
            .expect("planned create");
        transaction
            .savepoint("reindex_test_entry")
            .await
            .expect("savepoint");
        assert!(
            transaction
                .create(
                    "Patient",
                    json!({"resourceType":"Patient","id":"unexpected"})
                )
                .await
                .is_err()
        );
        transaction
            .rollback_to_savepoint("reindex_test_entry")
            .await
            .expect("entry rollback");
        transaction
            .release_savepoint("reindex_test_entry")
            .await
            .expect("release entry savepoint");
        Box::new(transaction)
            .commit()
            .await
            .expect("commit planned work");
        let client = backend.get_client().await.expect("observer");
        let count: i64 = client
            .query_one(
                "SELECT count(*) FROM resources WHERE tenant_id = $1 AND resource_type = 'Patient' AND id = 'allowed'",
                &[&tenant.tenant_id().as_str()],
            )
            .await
            .expect("count durable planned resource")
            .get(0);
        assert_eq!(count, 1);
    }

    fn bundle_plan(keys: &[(&str, &str)]) -> LockPlan {
        LockPlan {
            resources: keys
                .iter()
                .map(|(t, i)| ((*t).to_string(), (*i).to_string()))
                .collect(),
            minted_creates: true,
            criteria_locks: true,
        }
    }

    async fn patient_count(backend: &PostgresBackend, tenant: &TenantContext) -> i64 {
        backend
            .get_client()
            .await
            .expect("observer")
            .query_one(
                "SELECT count(*) FROM resources WHERE tenant_id = $1 AND resource_type = 'Patient'",
                &[&tenant.tenant_id().as_str()],
            )
            .await
            .expect("count")
            .get(0)
    }

    /// A Bundle plan lets a create under an id the transaction minted through
    /// without a key — nothing else can address it before commit — while a
    /// payload id the plan does not name still poisons the transaction.
    #[tokio::test]
    async fn a_bundle_plan_allows_minted_creates_but_not_unplanned_payload_ids() {
        let backend = backend().await;
        let tenant = TenantContext::new(
            TenantId::new("bundle-plan-minted"),
            TenantPermissions::full_access(),
        );
        let mut transaction = backend
            .begin_bundle_transaction(
                &tenant,
                TransactionOptions::default(),
                bundle_plan(&[("Patient", "planned")]),
            )
            .await
            .expect("begin bundle transaction");
        let minted = transaction
            .create("Patient", json!({"resourceType":"Patient"}))
            .await
            .expect("a minted id needs no key");
        assert!(!minted.id().is_empty());
        transaction
            .create("Patient", json!({"resourceType":"Patient","id":"planned"}))
            .await
            .expect("a payload id the plan names");
        let error = transaction
            .create(
                "Patient",
                json!({"resourceType":"Patient","id":"unplanned"}),
            )
            .await
            .expect_err("a payload id outside the plan is refused");
        assert!(
            error
                .to_string()
                .contains("not in the transaction lock plan")
        );
        // Recorded for the Bundle driver, which ends the Bundle as a server
        // error rather than blaming the entry.
        assert!(
            transaction
                .plan_violation()
                .is_some_and(|reason| reason.contains("Patient/unplanned"))
        );
        assert!(Box::new(transaction).commit().await.is_err());
        assert_eq!(patient_count(&backend, &tenant).await, 0);
    }

    /// Bulk submit keeps its complete-key-set rule: a create it did not plan,
    /// minted or not, is refused.
    #[tokio::test]
    async fn a_bulk_plan_still_rejects_minted_creates() {
        let backend = backend().await;
        let tenant = TenantContext::new(
            TenantId::new("bulk-plan-minted"),
            TenantPermissions::full_access(),
        );
        let mut transaction = backend
            .begin_planned_transaction(
                &tenant,
                TransactionOptions::default(),
                vec![("Patient".into(), "allowed".into())],
            )
            .await
            .expect("begin planned transaction");
        let error = transaction
            .create("Patient", json!({"resourceType":"Patient"}))
            .await
            .expect_err("a bulk plan has no minted-id exemption");
        assert!(
            error
                .to_string()
                .contains("not in the transaction lock plan")
        );
        assert!(Box::new(transaction).commit().await.is_err());
    }

    /// A SearchParameter is refused under any plan, minted id or not: its
    /// writer needs the exclusive gate.
    #[tokio::test]
    async fn a_minted_search_parameter_create_is_refused_in_a_bundle_plan() {
        let backend = backend().await;
        let tenant = TenantContext::new(
            TenantId::new("bundle-plan-search-parameter"),
            TenantPermissions::full_access(),
        );
        let mut transaction = backend
            .begin_bundle_transaction(&tenant, TransactionOptions::default(), bundle_plan(&[]))
            .await
            .expect("begin bundle transaction");
        let error = transaction
            .create(
                "SearchParameter",
                json!({"resourceType":"SearchParameter","code":"x"}),
            )
            .await
            .expect_err("a SearchParameter needs the exclusive gate");
        assert!(
            error
                .to_string()
                .contains("not in the transaction lock plan")
        );
        assert!(Box::new(transaction).commit().await.is_err());
    }

    /// Whether `key` is free in the criteria namespace, probed from a second
    /// session. Takes and gives back the lock when it is.
    async fn criteria_lock_is_free(client: &deadpool_postgres::Client, key: i32) -> bool {
        let namespace = super::super::lock_protocol::CRITERIA_LOCK_NAMESPACE;
        let free: bool = client
            .query_one("SELECT pg_try_advisory_lock($1, $2)", &[&namespace, &key])
            .await
            .expect("probe")
            .get(0);
        if free {
            client
                .query_one("SELECT pg_advisory_unlock($1, $2)", &[&namespace, &key])
                .await
                .expect("unlock probe");
        }
        free
    }

    /// `lock_criteria` returns `CriteriaLock::Held` once per key and
    /// `Unneeded` afterwards, so `hold_criteria` then has nothing to take. No
    /// lock is taken for criteria with nothing to match on, nor under a plan
    /// without criteria locks (a bulk batch).
    #[tokio::test]
    async fn lock_criteria_takes_each_lock_once_and_only_when_enabled() {
        let backend = backend().await;
        let tenant = TenantContext::new(
            TenantId::new("criteria-once"),
            TenantPermissions::full_access(),
        );
        let key = criteria_key_for(
            tenant.tenant_id().as_str(),
            "Organization",
            "identifier=a|1",
        )
        .unwrap()
        .unwrap();
        let probe = backend.get_client().await.expect("probe session");

        let mut transaction = backend
            .begin_bundle_transaction(&tenant, TransactionOptions::default(), bundle_plan(&[]))
            .await
            .expect("begin bundle transaction");
        assert!(criteria_lock_is_free(&probe, key).await);
        assert_eq!(
            transaction
                .lock_criteria("Organization", "identifier=a|1")
                .await
                .unwrap(),
            CriteriaLock::Held,
            "the first lock must be followed by a second search"
        );
        assert!(!criteria_lock_is_free(&probe, key).await, "lock is held");
        assert_eq!(
            transaction
                .lock_criteria("Organization", "identifier=a|1")
                .await
                .unwrap(),
            CriteriaLock::Unneeded,
            "already held: the search that missed ran under it"
        );
        assert!(
            !transaction
                .hold_criteria("Organization", "identifier=a|1")
                .await
                .unwrap(),
            "already held: nothing more to take"
        );
        assert_eq!(
            transaction.lock_criteria("Organization", "").await.unwrap(),
            CriteriaLock::Unneeded,
            "nothing to match on, nothing to lock"
        );
        Box::new(transaction).rollback().await.unwrap();
        assert!(
            criteria_lock_is_free(&probe, key).await,
            "ending the transaction releases the lock"
        );

        let mut bulk = backend
            .begin_planned_transaction(&tenant, TransactionOptions::default(), Vec::new())
            .await
            .expect("begin planned transaction");
        assert_eq!(
            bulk.lock_criteria("Organization", "identifier=a|1")
                .await
                .unwrap(),
            CriteriaLock::Unneeded
        );
        assert!(
            !bulk
                .hold_criteria("Organization", "identifier=a|1")
                .await
                .unwrap()
        );
        assert!(criteria_lock_is_free(&probe, key).await);
        Box::new(bulk).rollback().await.unwrap();
    }

    /// Waits, bounded, until some session is queued (not granted) on the
    /// criteria lock `key`, read straight out of `pg_locks`. The key is derived
    /// from a tenant of the calling test's own, so no other test's waiter can
    /// satisfy it.
    async fn wait_for_ungranted_criteria_lock(observer: &deadpool_postgres::Client, key: i32) {
        // `classid` and `objid` are unsigned `oid`s: a negative key is read
        // back as `key + 2^32`.
        let namespace = i64::from(super::super::lock_protocol::CRITERIA_LOCK_NAMESPACE);
        let object = i64::from(key as u32);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            let queued: i64 = observer
                .query_one(
                    "SELECT COUNT(*) FROM pg_locks
                     WHERE locktype = 'advisory' AND objsubid = 2 AND NOT granted
                       AND classid::bigint = $1 AND objid::bigint = $2",
                    &[&namespace, &object],
                )
                .await
                .expect("observe pg_locks")
                .get(0);
            if queued > 0 {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no session queued on the criteria lock within 15 s"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// `lock_criteria` waits for the lock's holder instead of giving up, and
    /// proceeds the moment the holder's transaction ends, holding nothing
    /// (#1747); `hold_criteria` then takes the key.
    #[tokio::test]
    async fn lock_criteria_waits_for_the_holder_and_keeps_nothing() {
        let backend = backend().await;
        let tenant = TenantContext::new(
            TenantId::new("criteria-blocks"),
            TenantPermissions::full_access(),
        );
        let key = criteria_key_for(
            tenant.tenant_id().as_str(),
            "Organization",
            "identifier=b|1",
        )
        .unwrap()
        .unwrap();
        let holder = backend.get_client().await.expect("holder session");
        holder
            .batch_execute(&format!(
                "BEGIN; SELECT pg_advisory_xact_lock({}, {key})",
                super::super::lock_protocol::CRITERIA_LOCK_NAMESPACE
            ))
            .await
            .expect("hold the criteria lock");

        let mut transaction = backend
            .begin_bundle_transaction(&tenant, TransactionOptions::default(), bundle_plan(&[]))
            .await
            .expect("begin bundle transaction");
        let waiter = tokio::spawn(async move {
            let result = transaction
                .lock_criteria("Organization", "identifier=b|1")
                .await;
            (transaction, result)
        });
        // Not a sleep: the waiter has to be seen queued on the lock, or
        // "still running" would also be true of a task that never started.
        // The holder's own session observes: `pg_locks` is server-wide, and the
        // pool has no third connection to spare.
        wait_for_ungranted_criteria_lock(&holder, key).await;
        assert!(!waiter.is_finished(), "lock_criteria did not wait");

        holder.batch_execute("ROLLBACK").await.expect("release");
        let (mut transaction, result) = waiter.await.expect("waiter task");
        assert_eq!(
            result.expect("wait ends once the holder is gone"),
            CriteriaLock::Waited
        );
        assert!(
            criteria_lock_is_free(&holder, key).await,
            "the wait gave its shared lock back"
        );
        assert!(
            transaction
                .hold_criteria("Organization", "identifier=b|1")
                .await
                .expect("the transaction is still usable"),
            "a miss after the wait takes the key"
        );
        assert!(!criteria_lock_is_free(&holder, key).await, "key is held");
        Box::new(transaction).rollback().await.unwrap();
        assert!(criteria_lock_is_free(&holder, key).await);
    }

    /// A planned transaction -- a transaction Bundle's, and bulk submit's, which
    /// shares the constructor -- runs at `READ COMMITTED` whatever the session
    /// defaults to, so the criteria lock's re-search is a new snapshot. The
    /// exclusive path (`begin_transaction`) is left as it was and follows the
    /// session default.
    #[tokio::test]
    async fn a_planned_transaction_pins_read_committed_and_the_exclusive_one_does_not() {
        let backend = backend().await;
        let tenant = TenantContext::new(
            TenantId::new("isolation-pin"),
            TenantPermissions::full_access(),
        );
        // Both of the pool's sessions now default to `repeatable read`.
        {
            let first = backend.get_client().await.expect("first session");
            let second = backend.get_client().await.expect("second session");
            for session in [&first, &second] {
                session
                    .batch_execute("SET default_transaction_isolation = 'repeatable read'")
                    .await
                    .expect("change the session default");
            }
        }
        async fn isolation(transaction: &PostgresTransaction) -> String {
            transaction
                .client()
                .expect("open transaction")
                .query_one("SHOW transaction_isolation", &[])
                .await
                .expect("show the isolation level")
                .get(0)
        }

        let bundle = backend
            .begin_bundle_transaction(&tenant, TransactionOptions::default(), bundle_plan(&[]))
            .await
            .expect("begin bundle transaction");
        assert_eq!(isolation(&bundle).await, "read committed");
        Box::new(bundle).rollback().await.unwrap();

        let bulk = backend
            .begin_planned_transaction(&tenant, TransactionOptions::default(), Vec::new())
            .await
            .expect("begin planned transaction");
        assert_eq!(isolation(&bulk).await, "read committed");
        Box::new(bulk).rollback().await.unwrap();

        let exclusive = backend
            .begin_transaction(&tenant, TransactionOptions::default())
            .await
            .expect("begin exclusive transaction");
        assert_eq!(isolation(&exclusive).await, "repeatable read");
        Box::new(exclusive).rollback().await.unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key_set(keys: &[(&str, &str)]) -> HashSet<(String, String)> {
        keys.iter()
            .map(|(t, i)| ((*t).to_string(), (*i).to_string()))
            .collect()
    }

    #[test]
    fn every_key_inserted_is_no_conflict() {
        let attempted = [("Patient", "a"), ("Observation", "b")];
        let mut inserted = key_set(&attempted);
        assert_eq!(first_unaccounted_key(&attempted, &mut inserted), None);
    }

    /// The batch's whole point: one bad entry must still be identifiable, not
    /// collapse the batch into an anonymous failure.
    #[test]
    fn a_key_the_statement_skipped_is_named_by_position() {
        let attempted = [("Patient", "a"), ("Patient", "taken"), ("Patient", "c")];
        let mut inserted = key_set(&[("Patient", "a"), ("Patient", "c")]);
        assert_eq!(first_unaccounted_key(&attempted, &mut inserted), Some(1));
    }

    /// Two entries creating the same id: `ON CONFLICT DO NOTHING` inserts the
    /// first and skips the second, and the key comes back once. Attributing the
    /// conflict to the *second* attempt is what the unbatched path did.
    #[test]
    fn a_duplicate_within_one_batch_is_attributed_to_the_later_attempt() {
        let attempted = [("Patient", "dup"), ("Patient", "other"), ("Patient", "dup")];
        let mut inserted = key_set(&[("Patient", "dup"), ("Patient", "other")]);
        assert_eq!(first_unaccounted_key(&attempted, &mut inserted), Some(2));
    }

    /// A key that exists in another resource type is a different key.
    #[test]
    fn the_key_includes_the_resource_type() {
        let attempted = [("Patient", "x")];
        let mut inserted = key_set(&[("Observation", "x")]);
        assert_eq!(first_unaccounted_key(&attempted, &mut inserted), Some(0));
    }
}
