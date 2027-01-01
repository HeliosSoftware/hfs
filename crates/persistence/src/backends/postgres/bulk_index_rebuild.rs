//! Index-free `search_index` rebuild for PostgreSQL (`ReindexRequest::bulk_index_rebuild`,
//! `HFS_BULK_SUBMIT_BULK_INDEX_REBUILD`).
//!
//! A run that asks for it drops the `search_index` value indexes before its
//! pages and builds them once, sorted, when it ends, instead of maintaining
//! ~20 b-trees row by row. With `HFS_PG_BULK_INDEX_REBUILD_FTS` set it does
//! the same for the two `resource_fts` GIN indexes (`idx_fts_content`,
//! `idx_fts_narrative`); without it `resource_fts` keeps every index. What
//! stays either way:
//!
//! * every unique / primary-key / constraint index (`ON CONFLICT` targets,
//!   `idx_fts_lookup` on `resource_fts` among them);
//! * `idx_search_resource` (tenant_id, resource_type, resource_id), which
//!   the writer's per-resource `DELETE` seeks — without it every reindex
//!   group would scan the table.
//!
//! # Bookkeeping and crash safety
//!
//! The definition of every dropped index (`pg_get_indexdef`) is recorded in
//! `search_index_deferred_indexes` in the same transaction as the `DROP`, so
//! the set to rebuild never depends on this binary's idea of the schema, and
//! a process that dies inside the window leaves a durable to-do list:
//! [`PostgresBackend::heal_deferred_indexes`] rebuilds it at the next
//! startup, and the next run's end rebuilds it too. Each index is rebuilt
//! with `CREATE INDEX IF NOT EXISTS` and its row deleted in one transaction,
//! so a rebuild that fails part-way leaves exactly the unfinished rows.
//!
//! # Concurrent runs, in this process and others
//!
//! Runs are counted with a session-level advisory lock held for the run on a
//! connection taken out of the pool (so the lock dies with the process, not
//! with a pooled connection's next borrower):
//!
//! * begin: `pg_try_advisory_lock` (exclusive). Granted means no other run
//!   holds the lock anywhere: drop the indexes, then downgrade to the shared
//!   lock. Not granted means another run is active (it dropped them) or is
//!   building them: wait for the shared lock and run with whatever exists.
//! * end: release the shared lock, then `pg_try_advisory_lock` again.
//!   Granted means this was the last run: build the recorded indexes while
//!   holding it (a run that begins meanwhile waits in its shared request and
//!   then runs with the indexes present). Not granted: another run is still
//!   active and its end builds them.
//!
//! Inside one process the runs share one session through a reference count,
//! as SQLite's `BULK_INDEX_REBUILDS` does.
//!
//! While the window is open, search on this database is unindexed for every
//! tenant and type (correct, slower), which is why the mode is opt-in.
//!
//! # The patient export index during a bulk ingest
//!
//! `idx_resources_patient_refs_v1` on `resources` is maintained on every write
//! by default (`HFS_PG_PATIENT_EXPORT_INDEX=eager`). When an operator opts into
//! `deferred` or `on_demand`, a qualifying bulk-submit ingest defers it around
//! the ingest (`SubmitWorkerStorage::begin_bulk_ingest` / `end_bulk_ingest`).
//! It is a GIN index over an expression that walks the whole JSON document, so
//! keeping it current row by row is a large share of the cost of a bulk write
//! into `resources`, and only Patient and Group `$export` read it.
//!
//! It shares the bookkeeping table and the advisory-lock protocol above, and
//! differs in:
//!
//! * its rows carry `scope = 'patient_export_index'`, and its window has its
//!   own advisory-lock key, so it and a `search_index` rebuild neither wait
//!   for nor rebuild each other (and SQL-on-FHIR prefilter checks only
//!   `scope = 'search_index'`);
//! * a manifest that is small against a large table keeps the index
//!   ([`should_defer_patient_export_index`]): the rebuild reads the whole
//!   table, however little the manifest added;
//! * the `DROP INDEX` runs under a bounded `lock_timeout` (2 s per attempt,
//!   up to 3 attempts with 250 ms / 500 ms backoff) so behind a long reader
//!   it queues `resources` traffic for at most 2 s per attempt before rolling
//!   back and keeping the index active;
//! * the rebuild uses `CREATE INDEX CONCURRENTLY` so writes on `resources` for
//!   all tenants stay unblocked throughout the build, and waiters poll
//!   non-blocking `pg_try_advisory_lock*` while idle so they never hold a
//!   snapshot that `CREATE INDEX CONCURRENTLY` would wait on;
//! * while the window is open, patient-scoped exports fall back to the
//!   tenant-scoped JSON predicate (same rows, no index).

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use tokio_postgres::GenericClient;

use crate::error::{BackendError, StorageError, StorageResult};

use super::PostgresBackend;

fn internal_error(message: String) -> StorageError {
    StorageError::Backend(BackendError::Internal {
        backend_name: "postgres".to_string(),
        message,
        source: None,
    })
}

/// Advisory-lock namespace of the bulk index rebuild session lock ("HFSI").
const BULK_REBUILD_LOCK_NAMESPACE: i32 = 0x4846_5349;
/// Key in [`BULK_REBUILD_LOCK_NAMESPACE`] of the `search_index` (and, when
/// opted in via `HFS_PG_BULK_INDEX_REBUILD_FTS`, `resource_fts` GIN) window.
const BULK_REBUILD_LOCK_KEY: i32 = 1;
/// Key in [`BULK_REBUILD_LOCK_NAMESPACE`] of the patient export index window.
const PATIENT_EXPORT_DEFER_LOCK_KEY: i32 = 2;

/// `search_index_deferred_indexes.scope` of a `search_index` value index.
pub(crate) const SCOPE_SEARCH_INDEX: &str = "search_index";
/// `search_index_deferred_indexes.scope` of the patient export index.
pub(crate) const SCOPE_PATIENT_EXPORT_INDEX: &str = "patient_export_index";

/// Estimated rows of `resources` up to which every bulk ingest defers the
/// patient export index: rebuilding it over a table this small is cheap.
const PATIENT_EXPORT_DEFER_LARGE_TABLE_ROWS: u64 = 100_000;
/// On a larger table, an ingest defers the index only when it adds at least
/// one row for every this many already there (20: 5%). Below that the index
/// is kept: the rebuild reads the whole table, however small the manifest.
const PATIENT_EXPORT_DEFER_MIN_RATIO_DIVISOR: u64 = 20;

/// The index the reindex writer's per-resource `DELETE` needs; never dropped.
const KEPT_LOOKUP_INDEX: &str = "idx_search_resource";

const CREATE_DEFERRED_TABLE_SQL: &str = "CREATE TABLE IF NOT EXISTS search_index_deferred_indexes (
    index_name TEXT PRIMARY KEY,
    definition TEXT NOT NULL,
    dropped_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    scope TEXT NOT NULL DEFAULT 'search_index'
)";

const ADD_DEFERRED_TABLE_SCOPE_SQL: &str = "ALTER TABLE search_index_deferred_indexes
    ADD COLUMN IF NOT EXISTS scope TEXT NOT NULL DEFAULT 'search_index'";

/// Checks whether `search_index_deferred_indexes` exists using the single
/// `to_regclass` probe without referencing `pg_attribute`.
pub(crate) async fn deferred_indexes_table_exists<C>(
    client: &C,
) -> Result<bool, tokio_postgres::Error>
where
    C: GenericClient + Sync,
{
    Ok(client
        .query_one(
            "SELECT to_regclass('search_index_deferred_indexes') IS NOT NULL",
            &[],
        )
        .await?
        .get(0))
}

/// Checks whether an existing `search_index_deferred_indexes` table carries
/// the `scope` column. Only called after [`deferred_indexes_table_exists`]
/// returns `true`.
pub(crate) async fn deferred_indexes_has_scope_column<C>(
    client: &C,
) -> Result<bool, tokio_postgres::Error>
where
    C: GenericClient + Sync,
{
    Ok(client
        .query_one(
            "SELECT EXISTS (
                 SELECT 1 FROM pg_attribute
                 WHERE attrelid = 'search_index_deferred_indexes'::regclass
                   AND attname = 'scope'
                   AND NOT attisdropped
             )",
            &[],
        )
        .await?
        .get(0))
}

/// Ensures `search_index_deferred_indexes` exists with its `scope` column.
///
/// Once the table already carries `scope`, this performs only catalog checks
/// and runs no DDL, so repeated bulk index rebuilds or deferred ingests never
/// take an `ACCESS EXCLUSIVE` lock on the bookkeeping table.
async fn ensure_deferred_table_with_scope<C>(client: &C) -> Result<(), tokio_postgres::Error>
where
    C: GenericClient + Sync,
{
    if !deferred_indexes_table_exists(client).await? {
        client.batch_execute(CREATE_DEFERRED_TABLE_SQL).await?;
    } else if !deferred_indexes_has_scope_column(client).await? {
        client.batch_execute(ADD_DEFERRED_TABLE_SCOPE_SQL).await?;
    }
    Ok(())
}

/// Droppable indexes of `search_index` (default bulk index rebuild mode): not
/// unique, not primary, not backing a constraint, not `idx_search_resource`.
const DROPPABLE_SEARCH_INDEXES_SQL: &str = "SELECT c.relname::text, pg_get_indexdef(c.oid)
    FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
    WHERE i.indrelid = to_regclass('search_index')
      AND NOT i.indisunique AND NOT i.indisprimary
      AND c.relname <> $1
      AND NOT EXISTS (SELECT 1 FROM pg_constraint k WHERE k.conindid = c.oid)
    ORDER BY c.relname";

/// Droppable indexes of `search_index` and the two `resource_fts` GIN indexes
/// (opt-in via `HFS_PG_BULK_INDEX_REBUILD_FTS=true`): keeps `idx_search_resource`,
/// `idx_fts_lookup` (UNIQUE), and any other custom indexes on `resource_fts`;
/// drops the `search_index` value b-trees plus `idx_fts_content` and
/// `idx_fts_narrative`.
const DROPPABLE_SEARCH_AND_FTS_INDEXES_SQL: &str = "SELECT c.relname::text, pg_get_indexdef(c.oid)
    FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
    WHERE (
        i.indrelid = to_regclass('search_index')
        OR (
            i.indrelid = to_regclass('resource_fts')
            AND c.relname IN ('idx_fts_content', 'idx_fts_narrative')
        )
    )
      AND NOT i.indisunique AND NOT i.indisprimary
      AND c.relname <> $1
      AND NOT EXISTS (SELECT 1 FROM pg_constraint k WHERE k.conindid = c.oid)
    ORDER BY c.relname";

/// Default `maintenance_work_mem` for each sorted index build
/// (`HFS_PG_BULK_INDEX_MAINTENANCE_WORK_MEM`).
pub(crate) const DEFAULT_BUILD_MAINTENANCE_WORK_MEM: &str = "256MB";
/// Default number of index builds run at once
/// (`HFS_PG_BULK_INDEX_BUILD_CONCURRENCY`).
pub(crate) const DEFAULT_BUILD_CONCURRENCY: usize = 4;

/// Per-backend (shared by clones) state of the bulk index rebuild mode.
#[derive(Default)]
pub(crate) struct BulkIndexRebuildState {
    /// Runs of this process currently inside the window.
    active: usize,
    /// The connection holding this process's shared session lock while
    /// `active > 0`. Out of the pool: dropping it closes the connection and
    /// with it every session lock.
    session: Option<deadpool_postgres::ClientWrapper>,
}

pub(crate) type BulkIndexRebuild = Arc<tokio::sync::Mutex<BulkIndexRebuildState>>;

/// Whether a `pg_get_indexdef` string targets `resource_fts`.
pub(crate) fn is_fts_index_definition(definition: &str) -> bool {
    definition.contains(" ON public.resource_fts ")
        || definition.contains(" ON resource_fts ")
        || definition.contains(".resource_fts ")
}

/// `maintenance_work_mem` for the builds: `HFS_PG_BULK_INDEX_MAINTENANCE_WORK_MEM`
/// when it is a plain size (`512MB`, `2GB`, `65536kB`, digits only = kB), the
/// default otherwise. Validated because it is spliced into `SET LOCAL`.
pub(crate) fn build_maintenance_work_mem(raw: Option<&str>) -> String {
    let valid = |value: &str| {
        let digits = value.trim_end_matches(|c: char| c.is_ascii_alphabetic());
        let unit = &value[digits.len()..];
        !digits.is_empty()
            && digits.bytes().all(|b| b.is_ascii_digit())
            && matches!(unit, "" | "kB" | "MB" | "GB")
    };
    match raw.map(str::trim) {
        Some(value) if valid(value) => value.to_string(),
        _ => DEFAULT_BUILD_MAINTENANCE_WORK_MEM.to_string(),
    }
}

/// Index builds run at once: `HFS_PG_BULK_INDEX_BUILD_CONCURRENCY` (≥ 1).
pub(crate) fn build_concurrency(raw: Option<&str>) -> usize {
    raw.and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|value| *value >= 1)
        .unwrap_or(DEFAULT_BUILD_CONCURRENCY)
}

/// Default per-attempt PostgreSQL `lock_timeout` when dropping
/// `idx_resources_patient_refs_v1` at the start of a deferred bulk ingest.
///
/// `DROP INDEX` takes `ACCESS EXCLUSIVE` on `resources`; bounding the wait
/// ensures that behind a long-running reader the drop queues subsequent reads
/// and writes on `resources` for at most 2 s per attempt (up to 3 attempts)
/// before rolling back and keeping the index active.
pub(super) const DEFAULT_PATIENT_EXPORT_DROP_LOCK_TIMEOUT: Duration = Duration::from_secs(2);
/// Maximum attempts to acquire `ACCESS EXCLUSIVE` for the patient export index
/// drop before leaving the index active for this ingest.
const DEFAULT_PATIENT_EXPORT_DROP_MAX_ATTEMPTS: usize = 3;
/// Base backoff between `DROP INDEX` lock-timeout retries (doubles each retry).
pub(super) const DEFAULT_PATIENT_EXPORT_DROP_RETRY_BACKOFF: Duration = Duration::from_millis(250);
/// Idle poll interval while another process holds the exclusive patient export
/// index lock (dropping or running `CREATE INDEX CONCURRENTLY`). Sleeping in
/// Rust keeps the session idle (`backend_xmin = NULL`) so `CREATE INDEX
/// CONCURRENTLY` never waits on this session.
const PATIENT_EXPORT_LOCK_POLL_INTERVAL: Duration = Duration::from_millis(250);
/// Maximum time `begin_patient_export_index_defer_pg` waits for another
/// process's exclusive lock before giving up deferral and keeping the index
/// active for this ingest.
const PATIENT_EXPORT_LOCK_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

/// `CREATE INDEX name ON …` → `CREATE INDEX IF NOT EXISTS name ON …`, so a
/// rebuild that races another (or repeats after a partial failure) is a no-op
/// for the indexes that already exist.
pub(crate) fn idempotent_index_definition(definition: &str) -> String {
    match definition.strip_prefix("CREATE INDEX ") {
        Some(rest) if !rest.starts_with("IF NOT EXISTS ") => {
            format!("CREATE INDEX IF NOT EXISTS {rest}")
        }
        _ => definition.to_string(),
    }
}

/// `CREATE INDEX name ON …` → `CREATE INDEX CONCURRENTLY name ON …` so
/// rebuilding `idx_resources_patient_refs_v1` never blocks writes on
/// `resources` for any tenant.
pub(crate) fn concurrent_index_definition(definition: &str) -> String {
    let trimmed = definition.trim_start();
    if trimmed.starts_with("CREATE INDEX CONCURRENTLY ") {
        trimmed.to_string()
    } else if let Some(rest) = trimmed.strip_prefix("CREATE INDEX IF NOT EXISTS ") {
        format!("CREATE INDEX CONCURRENTLY IF NOT EXISTS {rest}")
    } else if let Some(rest) = trimmed.strip_prefix("CREATE INDEX ") {
        format!("CREATE INDEX CONCURRENTLY {rest}")
    } else {
        trimmed.to_string()
    }
}

/// Non-blocking cross-process exclusive lock for `idx_resources_patient_refs_v1`
/// mutations (defer drop, rebuild, startup heal, and on-demand build).
pub(super) async fn try_exclusive_patient_export_lock(
    client: &tokio_postgres::Client,
) -> StorageResult<bool> {
    Ok(client
        .query_one(
            &lock_sql_for("pg_try_advisory_lock", PATIENT_EXPORT_DEFER_LOCK_KEY),
            &[],
        )
        .await
        .map_err(|e| internal_error(format!("patient export index exclusive lock: {e}")))?
        .get(0))
}

/// Releases the cross-process exclusive lock acquired by
/// [`try_exclusive_patient_export_lock`].
pub(super) async fn unlock_exclusive_patient_export_lock(
    client: &tokio_postgres::Client,
) -> StorageResult<bool> {
    Ok(client
        .query_one(
            &lock_sql_for("pg_advisory_unlock", PATIENT_EXPORT_DEFER_LOCK_KEY),
            &[],
        )
        .await
        .map_err(|e| internal_error(format!("patient export index unlock: {e}")))?
        .get(0))
}

fn is_lock_timeout_error(err: &tokio_postgres::Error) -> bool {
    err.code() == Some(&tokio_postgres::error::SqlState::LOCK_NOT_AVAILABLE)
}

/// `SELECT <function>(namespace, key)` for one of the advisory-lock functions.
fn lock_sql_for(function: &str, key: i32) -> String {
    format!("SELECT {function}({BULK_REBUILD_LOCK_NAMESPACE}, {key})")
}

fn lock_sql(function: &str) -> String {
    lock_sql_for(function, BULK_REBUILD_LOCK_KEY)
}

/// The statements that turn the exclusive lock on `key` into the shared one.
/// The shared lock is taken before the exclusive one is released, so no other
/// run can take the exclusive lock in between.
fn downgrade_lock_sql(key: i32) -> String {
    format!(
        "{}; {}",
        lock_sql_for("pg_advisory_lock_shared", key),
        lock_sql_for("pg_advisory_unlock", key)
    )
}

/// Whether an ingest of about `estimated_resources` into a `resources` table
/// of about `existing_rows` should drop the patient export index and rebuild
/// it at the end, rather than maintain it row by row.
///
/// The rebuild reads the whole table, so it pays off on a small table and for
/// a manifest that is a real share of a large one. An ingest of unknown size
/// defers.
pub(crate) fn should_defer_patient_export_index(
    existing_rows: u64,
    estimated_resources: Option<u64>,
) -> bool {
    if existing_rows <= PATIENT_EXPORT_DEFER_LARGE_TABLE_ROWS {
        return true;
    }
    match estimated_resources {
        Some(est) => est.saturating_mul(PATIENT_EXPORT_DEFER_MIN_RATIO_DIVISOR) >= existing_rows,
        None => true,
    }
}

/// What the first bulk ingest into the patient export index window found.
enum PatientExportIndexDefer {
    /// Nothing to rebuild when the ingest ends: there is no index to drop, or
    /// the manifest is too small to be worth a rebuild. No window opens.
    Kept,
    /// This call recorded the index and dropped it.
    Dropped,
    /// A run that never reached its end left the index recorded and dropped.
    /// This ingest opens the window, so that its end rebuilds the index.
    LeftDropped,
}

/// How one attempt to record and drop the patient export index ended.
enum PatientExportDropAttempt {
    /// The record and the drop are committed.
    Dropped,
    /// A statement waited longer than `lock_timeout` for its lock, and the
    /// attempt was rolled back. `step` says what it was doing, for the log.
    LockTimeout { step: &'static str },
}

impl PostgresBackend {
    /// A connection out of the pool for a session lock, with no statement
    /// timeout (the shared request may wait for another process's build).
    async fn bulk_rebuild_session(&self) -> StorageResult<deadpool_postgres::ClientWrapper> {
        let session = deadpool_postgres::Object::take(self.get_client().await?);
        session
            .batch_execute("SET statement_timeout = 0")
            .await
            .map_err(|e| internal_error(format!("bulk index rebuild session: {e}")))?;
        Ok(session)
    }

    async fn try_exclusive_lock_key<C>(session: &C, key: i32) -> StorageResult<bool>
    where
        C: GenericClient + Sync,
    {
        Ok(session
            .query_one(&lock_sql_for("pg_try_advisory_lock", key), &[])
            .await
            .map_err(|e| internal_error(format!("bulk index rebuild lock: {e}")))?
            .get(0))
    }

    async fn try_shared_lock_key<C>(session: &C, key: i32) -> StorageResult<bool>
    where
        C: GenericClient + Sync,
    {
        Ok(session
            .query_one(&lock_sql_for("pg_try_advisory_lock_shared", key), &[])
            .await
            .map_err(|e| internal_error(format!("bulk index rebuild shared lock: {e}")))?
            .get(0))
    }

    async fn try_exclusive_bulk_rebuild_lock<C>(session: &C) -> StorageResult<bool>
    where
        C: GenericClient + Sync,
    {
        Self::try_exclusive_lock_key(session, BULK_REBUILD_LOCK_KEY).await
    }

    /// Records and drops the droppable `search_index` (and, when opted in via
    /// `include_fts`, `resource_fts` GIN) indexes in one transaction; returns
    /// `(dropped_count, included_fts)`.
    async fn drop_search_value_indexes(
        session: &mut deadpool_postgres::ClientWrapper,
        include_fts: bool,
    ) -> StorageResult<(usize, bool)> {
        let transaction = session
            .transaction()
            .await
            .map_err(|e| internal_error(format!("bulk index rebuild: {e}")))?;
        ensure_deferred_table_with_scope(&*transaction)
            .await
            .map_err(|e| internal_error(format!("bulk index rebuild bookkeeping: {e}")))?;
        let query_sql = if include_fts {
            DROPPABLE_SEARCH_AND_FTS_INDEXES_SQL
        } else {
            DROPPABLE_SEARCH_INDEXES_SQL
        };
        let indexes = transaction
            .query(query_sql, &[&KEPT_LOOKUP_INDEX])
            .await
            .map_err(|e| internal_error(format!("bulk index rebuild: list indexes: {e}")))?;
        let mut dropped_fts = false;
        for row in &indexes {
            let name: String = row.get(0);
            let definition: String = row.get(1);
            dropped_fts |= is_fts_index_definition(&definition);
            transaction
                .execute(
                    "INSERT INTO search_index_deferred_indexes (index_name, definition, scope)
                     VALUES ($1, $2, $3) ON CONFLICT (index_name) DO NOTHING",
                    &[&name, &definition, &SCOPE_SEARCH_INDEX],
                )
                .await
                .map_err(|e| internal_error(format!("bulk index rebuild bookkeeping: {e}")))?;
            // The name comes from pg_class; quote it as an identifier.
            transaction
                .batch_execute(&format!(
                    "DROP INDEX IF EXISTS \"{}\"",
                    name.replace('"', "\"\"")
                ))
                .await
                .map_err(|e| internal_error(format!("bulk index rebuild: drop {name}: {e}")))?;
        }
        transaction
            .commit()
            .await
            .map_err(|e| internal_error(format!("bulk index rebuild: commit drop: {e}")))?;
        Ok((indexes.len(), dropped_fts))
    }

    /// Builds every index recorded in `search_index_deferred_indexes` for
    /// `scope`, up to `HFS_PG_BULK_INDEX_BUILD_CONCURRENCY` at once, each in a
    /// transaction that also deletes its bookkeeping row. Returns `(built_count,
    /// included_fts)` where `included_fts` is computed only for
    /// [`SCOPE_SEARCH_INDEX`]. The caller holds the exclusive lock for `scope`.
    ///
    /// The `patient_export_index` scope is the exception: its one index is
    /// built outside a transaction, by
    /// [`Self::rebuild_patient_export_index_concurrently`].
    pub(crate) async fn rebuild_deferred_indexes_for_scope(
        &self,
        scope: &str,
    ) -> StorageResult<(usize, bool)> {
        let client = self.get_client().await?;
        let pg_client: &tokio_postgres::Client = &client;
        if !deferred_indexes_table_exists(pg_client)
            .await
            .map_err(|e| internal_error(format!("bulk index rebuild: {e}")))?
        {
            return Ok((0, false));
        }
        // A table created by an older binary lacks `scope`; every row in such
        // a table is a `search_index` index.
        let has_scope_column = deferred_indexes_has_scope_column(pg_client)
            .await
            .map_err(|e| internal_error(format!("bulk index rebuild: {e}")))?;
        let recorded = if has_scope_column {
            client
                .query(
                    "SELECT index_name, definition FROM search_index_deferred_indexes
                     WHERE scope = $1
                     ORDER BY index_name",
                    &[&scope],
                )
                .await
        } else if scope == SCOPE_SEARCH_INDEX {
            client
                .query(
                    "SELECT index_name, definition FROM search_index_deferred_indexes
                     ORDER BY index_name",
                    &[],
                )
                .await
        } else {
            Ok(Vec::new())
        };
        let pending: Vec<(String, String)> = recorded
            .map_err(|e| internal_error(format!("bulk index rebuild: {e}")))?
            .into_iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect();
        drop(client);
        if pending.is_empty() {
            return Ok((0, false));
        }

        if scope == SCOPE_PATIENT_EXPORT_INDEX {
            let built = self
                .rebuild_patient_export_index_concurrently(pending)
                .await?;
            return Ok((built, false));
        }

        let includes_fts = scope == SCOPE_SEARCH_INDEX
            && pending
                .iter()
                .any(|(_, definition)| is_fts_index_definition(definition));
        let built = self.rebuild_search_index_rows(pending).await?;
        Ok((built, includes_fts))
    }

    /// Rebuilds the given `search_index` rows in parallel (up to
    /// `HFS_PG_BULK_INDEX_BUILD_CONCURRENCY` at once), deleting each row in the
    /// same transaction as its `CREATE INDEX IF NOT EXISTS`.
    async fn rebuild_search_index_rows(
        &self,
        pending: Vec<(String, String)>,
    ) -> StorageResult<usize> {
        let work_mem = build_maintenance_work_mem(
            std::env::var("HFS_PG_BULK_INDEX_MAINTENANCE_WORK_MEM")
                .ok()
                .as_deref(),
        );
        let concurrency = build_concurrency(
            std::env::var("HFS_PG_BULK_INDEX_BUILD_CONCURRENCY")
                .ok()
                .as_deref(),
        );
        let total = pending.len();
        let results: Vec<StorageResult<()>> = futures::stream::iter(pending)
            .map(|(name, definition)| {
                let work_mem = work_mem.clone();
                async move {
                    let started = std::time::Instant::now();
                    let mut client = self.get_client().await?;
                    let transaction = client
                        .transaction()
                        .await
                        .map_err(|e| internal_error(format!("build {name}: {e}")))?;
                    transaction
                        .batch_execute(&format!(
                            "SET LOCAL statement_timeout = 0; \
                             SET LOCAL maintenance_work_mem = '{work_mem}'; {}",
                            idempotent_index_definition(&definition)
                        ))
                        .await
                        .map_err(|e| internal_error(format!("build {name}: {e}")))?;
                    transaction
                        .execute(
                            "DELETE FROM search_index_deferred_indexes WHERE index_name = $1",
                            &[&name],
                        )
                        .await
                        .map_err(|e| internal_error(format!("build {name}: {e}")))?;
                    transaction
                        .commit()
                        .await
                        .map_err(|e| internal_error(format!("build {name}: {e}")))?;
                    tracing::debug!(
                        index = %name,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        "bulk index rebuild: index built"
                    );
                    Ok(())
                }
            })
            .buffer_unordered(concurrency)
            .collect()
            .await;
        let mut built = 0;
        let mut first_error = None;
        for result in results {
            match result {
                Ok(()) => built += 1,
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        match first_error {
            Some(error) => {
                tracing::warn!(
                    built,
                    total,
                    "bulk index rebuild: some {SCOPE_SEARCH_INDEX} indexes were not rebuilt; \
                     they stay recorded and are rebuilt at the next run end or startup: {error}"
                );
                Err(error)
            }
            None => Ok(built),
        }
    }

    /// The `patient_export_index` half of
    /// [`Self::rebuild_deferred_indexes_for_scope`]: `pending` is the recorded
    /// `(index name, definition)` rows of that scope, at most the one index.
    ///
    /// The index sits on `resources`, which serves live CRUD writes for every
    /// tenant, so it is rebuilt with `CREATE INDEX CONCURRENTLY`, which keeps
    /// those writes unblocked and cannot run in a transaction. The caller
    /// holds the exclusive advisory lock on a session that stays idle, so
    /// that session has no snapshot for the build to wait on; the build runs
    /// on a connection of its own, taken out of the pool, and the bookkeeping
    /// row goes only once the new index is verified valid.
    async fn rebuild_patient_export_index_concurrently(
        &self,
        pending: Vec<(String, String)>,
    ) -> StorageResult<usize> {
        let mut built = 0;
        let mut first_error = None;
        for (name, definition) in pending {
            let started = std::time::Instant::now();
            let pooled = match self.get_client().await {
                Ok(c) => c,
                Err(e) => {
                    first_error.get_or_insert(e);
                    continue;
                }
            };
            let build_conn = deadpool_postgres::Object::take(pooled);
            match super::schema::rebuild_patient_export_index_concurrently_locked(
                &build_conn,
                Some(&definition),
            )
            .await
            {
                Ok(super::schema::EnsurePatientExportIndexOutcome::Ready) => {
                    built += 1;
                    tracing::debug!(
                        index = %name,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        "bulk index rebuild: patient export index built concurrently"
                    );
                }
                Ok(_) => {
                    first_error.get_or_insert_with(|| {
                        internal_error(format!("concurrent build of {name} did not succeed"))
                    });
                }
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        match first_error {
            Some(error) => {
                tracing::warn!(
                    built,
                    "bulk index rebuild: {SCOPE_PATIENT_EXPORT_INDEX} index was not rebuilt concurrently; \
                     it stays recorded for the next run end, startup heal, or on-demand export: {error}"
                );
                Err(error)
            }
            None => Ok(built),
        }
    }

    /// Startup self-heal: rebuilds the indexes a bulk rebuild or a bulk ingest
    /// that never reached its end (a crashed process) left recorded — unless a
    /// run in another process is inside its window right now, whose end will.
    ///
    /// Reads `search_index_deferred_indexes` once, under the `search_index`
    /// advisory lock, and rebuilds the `search_index` rows it holds. The
    /// patient export index has an advisory lock of its own, taken on a second
    /// session, and only when there may be a `patient_export_index` row to
    /// heal. A database that never deferred an index has no such table, so
    /// this costs it what it did before the patient export index could be
    /// deferred: the lock session, one advisory lock and one catalog query.
    ///
    /// `build_patient_export_index` is false for an audit-only store, which
    /// never has that index and so leaves its rows alone.
    pub(crate) async fn heal_deferred_indexes(
        &self,
        build_patient_export_index: bool,
        mode: super::PostgresPatientExportIndexMode,
    ) -> StorageResult<usize> {
        let mut built = 0;
        let mut first_error = None;
        let mut patient_export_index_recorded = false;

        let session = self.bulk_rebuild_session().await?;
        let search_index_lock_acquired =
            Self::try_exclusive_lock_key(&*session, BULK_REBUILD_LOCK_KEY).await?;
        if search_index_lock_acquired {
            let client = self.get_client().await?;
            let pg_client: &tokio_postgres::Client = &client;
            let exists = deferred_indexes_table_exists(pg_client)
                .await
                .map_err(|e| internal_error(format!("bulk index rebuild: {e}")))?;
            if exists {
                let has_scope_column = deferred_indexes_has_scope_column(pg_client)
                    .await
                    .map_err(|e| internal_error(format!("bulk index rebuild: {e}")))?;
                let mut search_pending = Vec::new();
                if has_scope_column {
                    let rows = client
                        .query(
                            "SELECT index_name, definition, scope
                             FROM search_index_deferred_indexes
                             ORDER BY index_name",
                            &[],
                        )
                        .await
                        .map_err(|e| internal_error(format!("bulk index rebuild: {e}")))?;
                    for row in rows {
                        let name: String = row.get(0);
                        let definition: String = row.get(1);
                        let scope: String = row.get(2);
                        if scope == SCOPE_PATIENT_EXPORT_INDEX {
                            patient_export_index_recorded = true;
                        } else if scope == SCOPE_SEARCH_INDEX {
                            search_pending.push((name, definition));
                        }
                    }
                } else {
                    // This runs before the migrations, so the table may still
                    // lack `scope`. Every row of such a table is a
                    // `search_index` index: nothing else was recorded then.
                    let rows = client
                        .query(
                            "SELECT index_name, definition
                             FROM search_index_deferred_indexes
                             ORDER BY index_name",
                            &[],
                        )
                        .await
                        .map_err(|e| internal_error(format!("bulk index rebuild: {e}")))?;
                    for row in rows {
                        search_pending.push((row.get(0), row.get(1)));
                    }
                }
                // Back to the pool before the rebuild, which takes connections
                // of its own.
                drop(client);
                if !search_pending.is_empty() {
                    let started = std::time::Instant::now();
                    let includes_fts = search_pending
                        .iter()
                        .any(|(_, definition)| is_fts_index_definition(definition));
                    match self.rebuild_search_index_rows(search_pending).await {
                        Ok(n) => {
                            built += n;
                            if n > 0 {
                                if includes_fts {
                                    tracing::warn!(
                                        built = n,
                                        elapsed_ms = started.elapsed().as_millis() as u64,
                                        "bulk index rebuild: rebuilt search_index and resource_fts \
                                         indexes left dropped by an interrupted run"
                                    );
                                } else {
                                    tracing::warn!(
                                        built = n,
                                        elapsed_ms = started.elapsed().as_millis() as u64,
                                        "bulk index rebuild: rebuilt {SCOPE_SEARCH_INDEX} indexes \
                                         left dropped by an interrupted run"
                                    );
                                }
                            }
                        }
                        Err(error) => {
                            first_error.get_or_insert(error);
                        }
                    }
                }
            }
        }
        // Dropping the session closes the connection and releases the
        // `search_index` lock.
        drop(session);

        // The patient export index has a lock and a session of its own. They
        // are taken when the read above found the index recorded. They are
        // also taken when another process's `search_index` rebuild held the
        // lock, so that nothing was read, but only in a mode that defers the
        // index: `eager` never records it, and must not pay for a second
        // session at every startup that meets such a rebuild.
        let need_patient_export_heal = build_patient_export_index
            && (patient_export_index_recorded
                || (!search_index_lock_acquired
                    && mode != super::PostgresPatientExportIndexMode::Eager));
        if need_patient_export_heal {
            match self.heal_patient_export_index_record(mode).await {
                Ok(n) => built += n,
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }

        if let Some(error) = first_error {
            return Err(error);
        }
        Ok(built)
    }

    /// The patient export index half of [`Self::heal_deferred_indexes`]: what
    /// to do at startup with a `patient_export_index` row an interrupted bulk
    /// ingest left. Returns how many indexes were rebuilt.
    ///
    /// `on_demand` never builds the index at startup, so it only clears the
    /// row, and a failure to clear it is logged, not returned: the next
    /// patient export builds the index either way. The other modes rebuild.
    async fn heal_patient_export_index_record(
        &self,
        mode: super::PostgresPatientExportIndexMode,
    ) -> StorageResult<usize> {
        if mode == super::PostgresPatientExportIndexMode::OnDemand {
            if let Err(error) = self.clear_orphaned_patient_export_defer_record().await {
                tracing::warn!(
                    "could not clear orphaned patient_export_index defer record on startup: {error}"
                );
            }
            return Ok(0);
        }
        self.heal_deferred_scope(PATIENT_EXPORT_DEFER_LOCK_KEY, SCOPE_PATIENT_EXPORT_INDEX)
            .await
    }

    /// Rebuilds the indexes recorded for `scope` if no run holds `lock_key`,
    /// the lock of that scope's window.
    async fn heal_deferred_scope(&self, lock_key: i32, scope: &str) -> StorageResult<usize> {
        let session = self.bulk_rebuild_session().await?;
        if !Self::try_exclusive_lock_key(&*session, lock_key).await? {
            return Ok(0);
        }
        let started = std::time::Instant::now();
        let result = self.rebuild_deferred_indexes_for_scope(scope).await;
        if let Ok((built, includes_fts)) = &result
            && *built > 0
        {
            if *includes_fts {
                tracing::warn!(
                    built,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "bulk index rebuild: rebuilt search_index and resource_fts indexes left \
                     dropped by an interrupted run"
                );
            } else {
                tracing::warn!(
                    built,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "bulk index rebuild: rebuilt {scope} indexes left dropped by an \
                     interrupted run"
                );
            }
        }
        // Dropping the session closes the connection and releases the lock.
        drop(session);
        result.map(|(built, _)| built)
    }

    /// Clears an orphaned `patient_export_index` row from
    /// `search_index_deferred_indexes` on `on_demand` startup when no process
    /// holds the patient export index advisory lock.
    ///
    /// Unlike [`Self::heal_deferred_indexes`], this does not build the index at
    /// startup (preserving `on_demand`'s zero-startup-build contract); it only
    /// removes the stale defer record left by a crashed bulk ingest so the next
    /// Patient/Group `$export` can build the index on demand.
    pub(crate) async fn clear_orphaned_patient_export_defer_record(&self) -> StorageResult<bool> {
        let session = self.bulk_rebuild_session().await?;
        if !Self::try_exclusive_lock_key(&*session, PATIENT_EXPORT_DEFER_LOCK_KEY).await? {
            return Ok(false);
        }
        let result = super::schema::delete_patient_export_defer_record(&session).await;
        if let Ok(true) = &result {
            tracing::warn!(
                index = %super::schema::PATIENT_EXPORT_INDEX_NAME,
                "bulk index rebuild: cleared orphaned patient_export_index defer record \
                 from an interrupted run; the next patient export will build it on demand"
            );
        }
        drop(session);
        result
    }

    /// Coordinates startup deferred-index healing and the opt-in covering
    /// reference index upgrade (`HFS_PG_COVERING_REFERENCE_INDEX`) under the
    /// exclusive `search_index` bulk-index-rebuild advisory lock, while still
    /// running independent `patient_export_index` startup healing whenever
    /// needed.
    ///
    /// - If another process holds the `search_index` bulk-rebuild window
    ///   (shared or exclusive lock), logs a warning, heals any
    ///   `patient_export_index` defer record when applicable, and returns
    ///   `Ok(None)` so startup skips the covering upgrade without interfering
    ///   with the active rebuild.
    /// - If the exclusive `search_index` lock is acquired and
    ///   `search_index_deferred_indexes` has pending `scope = 'search_index'`
    ///   rows (or any rows in a legacy 3-column table without `scope`),
    ///   rebuilds only `SCOPE_SEARCH_INDEX` while still holding the exclusive
    ///   lock, releases the session, heals any `patient_export_index` defer
    ///   record when applicable, logs a warning, and returns `Ok(None)` so the
    ///   covering upgrade is skipped for this startup without stranding
    ///   deferred `search_index` indexes.
    /// - Persistent `scope = 'patient_export_index'` rows alone never skip the
    ///   covering reference index upgrade: their independent startup healing
    ///   runs (clearing orphaned records under `on_demand` or rebuilding
    ///   concurrently under `deferred`/`eager` if unlocked), and
    ///   `Ok(Some(session))` is returned so schema initialization upgrades
    ///   `idx_search_reference_pattern` under the held `search_index` lock.
    ///   Dropping the returned `ClientWrapper` closes the out-of-pool session
    ///   and structurally releases the lock on every exit path.
    pub(super) async fn prepare_covering_reference_index_upgrade(
        &self,
        build_patient_export_index: bool,
        patient_export_index_mode: super::PostgresPatientExportIndexMode,
    ) -> StorageResult<Option<deadpool_postgres::ClientWrapper>> {
        let session = self.bulk_rebuild_session().await?;
        if !Self::try_exclusive_bulk_rebuild_lock(&*session).await? {
            tracing::warn!(
                "covering reference index skipped: another bulk index rebuild holds the \
                 search_index window"
            );
            drop(session);
            if build_patient_export_index
                && patient_export_index_mode != super::PostgresPatientExportIndexMode::Eager
                && let Err(error) = self
                    .heal_patient_export_index_record(patient_export_index_mode)
                    .await
            {
                tracing::warn!(
                    "could not heal deferred {SCOPE_PATIENT_EXPORT_INDEX} index left by an \
                     interrupted run: {error}"
                );
            }
            return Ok(None);
        }

        let table_exists = deferred_indexes_table_exists(&*session)
            .await
            .map_err(|e| internal_error(format!("covering reference index lock check: {e}")))?;

        let (has_search_pending, has_patient_export_pending) = if table_exists {
            let has_scope_column =
                deferred_indexes_has_scope_column(&*session)
                    .await
                    .map_err(|e| {
                        internal_error(format!("covering reference index scope check: {e}"))
                    })?;
            if has_scope_column {
                let row = session
                    .query_one(
                        "SELECT EXISTS (
                             SELECT 1 FROM search_index_deferred_indexes WHERE scope = $1
                         ),
                         EXISTS (
                             SELECT 1 FROM search_index_deferred_indexes WHERE scope = $2
                         )",
                        &[&SCOPE_SEARCH_INDEX, &SCOPE_PATIENT_EXPORT_INDEX],
                    )
                    .await
                    .map_err(|e| {
                        internal_error(format!("covering reference index deferred check: {e}"))
                    })?;
                (row.get::<_, bool>(0), row.get::<_, bool>(1))
            } else {
                // Legacy 3-column table without `scope`: every row is a
                // `search_index` index.
                let has_pending: bool = session
                    .query_one(
                        "SELECT EXISTS (SELECT 1 FROM search_index_deferred_indexes)",
                        &[],
                    )
                    .await
                    .map_err(|e| {
                        internal_error(format!("covering reference index deferred check: {e}"))
                    })?
                    .get(0);
                (has_pending, false)
            }
        } else {
            (false, false)
        };

        if has_search_pending {
            let started = std::time::Instant::now();
            let rebuilt = self
                .rebuild_deferred_indexes_for_scope(SCOPE_SEARCH_INDEX)
                .await;
            let _ = session.batch_execute(&lock_sql("pg_advisory_unlock")).await;
            drop(session);
            if build_patient_export_index
                && has_patient_export_pending
                && let Err(error) = self
                    .heal_patient_export_index_record(patient_export_index_mode)
                    .await
            {
                tracing::warn!(
                    "could not heal deferred {SCOPE_PATIENT_EXPORT_INDEX} index left by an \
                     interrupted run: {error}"
                );
            }
            return match rebuilt {
                Ok((built, includes_fts)) => {
                    if includes_fts {
                        tracing::warn!(
                            built,
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            "bulk index rebuild: rebuilt pending deferred search_index and \
                             resource_fts indexes; skipping covering reference index upgrade for \
                             this startup"
                        );
                    } else {
                        tracing::warn!(
                            built,
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            "bulk index rebuild: rebuilt pending deferred {SCOPE_SEARCH_INDEX} \
                             indexes; skipping covering reference index upgrade for this startup"
                        );
                    }
                    Ok(None)
                }
                Err(error) => Err(error),
            };
        }

        if build_patient_export_index
            && has_patient_export_pending
            && let Err(error) = self
                .heal_patient_export_index_record(patient_export_index_mode)
                .await
        {
            tracing::warn!(
                "could not heal deferred {SCOPE_PATIENT_EXPORT_INDEX} index left by an \
                 interrupted run: {error}"
            );
        }

        Ok(Some(session))
    }

    /// Records and drops the patient export index for a bulk ingest, unless
    /// there is nothing worth rebuilding afterwards, or no attempt gets the
    /// `ACCESS EXCLUSIVE` lock `DROP INDEX` needs within `lock_timeout`
    /// (`retry_backoff` apart, doubling); the index then stays. The caller
    /// holds the exclusive lock of the window on `session`.
    async fn drop_patient_export_index(
        session: &mut deadpool_postgres::ClientWrapper,
        estimated_resources: Option<u64>,
        lock_timeout: Duration,
        retry_backoff: Duration,
    ) -> StorageResult<PatientExportIndexDefer> {
        let index_name = super::schema::PATIENT_EXPORT_INDEX_NAME;
        let existing_def: Option<String> = session
            .query_opt(
                "SELECT pg_get_indexdef(c.oid)
                 FROM pg_class c
                 JOIN pg_namespace n ON n.oid = c.relnamespace
                 JOIN pg_index i ON i.indexrelid = c.oid
                 WHERE n.nspname = current_schema()
                   AND c.relname = $1
                   AND i.indrelid = 'resources'::regclass",
                &[&index_name],
            )
            .await
            .map_err(|e| internal_error(format!("bulk ingest inspect patient index: {e}")))?
            .map(|r| r.get(0));
        let Some(definition) = existing_def else {
            // No index and no record of one is `on_demand` before the first
            // patient export: the ingest must not be what builds it. No index
            // but a record is what an interrupted run left behind.
            return Ok(
                if super::schema::is_patient_export_index_deferred(session).await? {
                    PatientExportIndexDefer::LeftDropped
                } else {
                    PatientExportIndexDefer::Kept
                },
            );
        };

        // `reltuples` is the planner's estimate (-1 on a table never analyzed,
        // read as empty): the threshold needs a magnitude, not a count.
        let reltuples: f32 = session
            .query_one(
                "SELECT COALESCE(reltuples, 0)::real
                 FROM pg_class WHERE oid = 'resources'::regclass",
                &[],
            )
            .await
            .map_err(|e| internal_error(format!("bulk ingest reltuples: {e}")))?
            .get(0);
        let existing_rows = if reltuples > 0.0 { reltuples as u64 } else { 0 };
        if !should_defer_patient_export_index(existing_rows, estimated_resources) {
            return Ok(PatientExportIndexDefer::Kept);
        }

        let lock_timeout_ms = lock_timeout.as_millis().clamp(1, i32::MAX as u128);
        let lock_timeout_sql = format!("SET LOCAL lock_timeout = '{lock_timeout_ms}ms'");
        for attempt in 1..=DEFAULT_PATIENT_EXPORT_DROP_MAX_ATTEMPTS {
            match Self::try_record_and_drop_patient_export_index(
                session,
                &definition,
                &lock_timeout_sql,
            )
            .await?
            {
                PatientExportDropAttempt::Dropped => return Ok(PatientExportIndexDefer::Dropped),
                PatientExportDropAttempt::LockTimeout { step }
                    if attempt < DEFAULT_PATIENT_EXPORT_DROP_MAX_ATTEMPTS =>
                {
                    let wait = retry_backoff.saturating_mul(1u32 << (attempt - 1));
                    tracing::debug!(
                        attempt,
                        step,
                        lock_timeout_ms = lock_timeout_ms as u64,
                        retry_after_ms = wait.as_millis() as u64,
                        "bulk ingest: lock_timeout deferring {index_name}; backing off"
                    );
                    tokio::time::sleep(wait).await;
                }
                // The last attempt: the loop ends and the index is kept.
                PatientExportDropAttempt::LockTimeout { step } => {
                    tracing::warn!(
                        attempts = attempt,
                        step,
                        lock_timeout_ms = lock_timeout_ms as u64,
                        "bulk ingest: timed out waiting for a lock to defer {index_name}; \
                         keeping index active for this ingest"
                    );
                }
            }
        }
        Ok(PatientExportIndexDefer::Kept)
    }

    /// One attempt of [`Self::drop_patient_export_index`]: records
    /// `definition` and drops the index in a transaction whose lock waits
    /// `lock_timeout_sql` bounds.
    ///
    /// A lock timeout is an outcome, not an error, so that the caller can
    /// retry: the transaction is rolled back, and neither the record nor the
    /// drop happened.
    async fn try_record_and_drop_patient_export_index(
        session: &mut deadpool_postgres::ClientWrapper,
        definition: &str,
        lock_timeout_sql: &str,
    ) -> StorageResult<PatientExportDropAttempt> {
        let index_name = super::schema::PATIENT_EXPORT_INDEX_NAME;
        let transaction = session
            .transaction()
            .await
            .map_err(|e| internal_error(format!("bulk ingest defer tx: {e}")))?;
        transaction
            .batch_execute(lock_timeout_sql)
            .await
            .map_err(|e| internal_error(format!("bulk ingest defer lock_timeout: {e}")))?;
        // On an older bookkeeping table lacking `scope`, the one-time
        // `ALTER TABLE` takes `ACCESS EXCLUSIVE` on the bookkeeping table and
        // can time out behind a reader of that table too. Once `scope` exists,
        // no DDL runs here.
        if let Err(err) = ensure_deferred_table_with_scope(&*transaction).await {
            let _ = transaction.rollback().await;
            if is_lock_timeout_error(&err) {
                return Ok(PatientExportDropAttempt::LockTimeout {
                    step: "prepare the bookkeeping table",
                });
            }
            return Err(internal_error(format!(
                "bulk ingest defer bookkeeping: {err}"
            )));
        }
        if let Err(err) = transaction
            .execute(
                "INSERT INTO search_index_deferred_indexes (index_name, definition, scope)
                     VALUES ($1, $2, $3) ON CONFLICT (index_name) DO NOTHING",
                &[&index_name, &definition, &SCOPE_PATIENT_EXPORT_INDEX],
            )
            .await
        {
            let _ = transaction.rollback().await;
            return Err(internal_error(format!("bulk ingest defer record: {err}")));
        }
        if let Err(err) = transaction
            .batch_execute(&format!("DROP INDEX IF EXISTS \"{index_name}\""))
            .await
        {
            let _ = transaction.rollback().await;
            if is_lock_timeout_error(&err) {
                return Ok(PatientExportDropAttempt::LockTimeout {
                    step: "drop the index",
                });
            }
            return Err(internal_error(format!(
                "bulk ingest drop {index_name}: {err}"
            )));
        }
        transaction
            .commit()
            .await
            .map_err(|e| internal_error(format!("bulk ingest commit drop: {e}")))?;
        Ok(PatientExportDropAttempt::Dropped)
    }

    /// `SubmitWorkerStorage::begin_bulk_ingest` for PostgreSQL: opens the
    /// patient export index window for one bulk-submit ingest, dropping the
    /// index if this is the first run in.
    ///
    /// `Ok(true)` means the run is inside the window and must leave it through
    /// [`Self::end_patient_export_index_defer_pg`]. `Ok(false)` means the
    /// index stays as it is: the mode is `eager`, there is no index to drop,
    /// the manifest is too small ([`should_defer_patient_export_index`]), or
    /// `DROP INDEX` hit its `lock_timeout` behind a long reader.
    pub(crate) async fn begin_patient_export_index_defer_pg(
        &self,
        estimated_resources: Option<u64>,
    ) -> StorageResult<bool> {
        if self.config().patient_export_index == super::PostgresPatientExportIndexMode::Eager {
            return Ok(false);
        }
        let mut state = self.patient_export_defer.lock().await;
        if state.active > 0 {
            state.active += 1;
            return Ok(true);
        }
        let mut session = self.bulk_rebuild_session().await?;
        // Use only non-blocking `pg_try_advisory_lock*` probes separated by
        // idle sleeps in Rust. A blocking `SELECT pg_advisory_lock_shared(...)`
        // holds an active snapshot (`backend_xmin`) while waiting, which would
        // deadlock a concurrent `CREATE INDEX CONCURRENTLY` holding the
        // exclusive lock on another session. Cap the wait so a long concurrent
        // build in another process does not stall this ingest indefinitely.
        let wait_deadline = std::time::Instant::now() + PATIENT_EXPORT_LOCK_WAIT_TIMEOUT;
        loop {
            if Self::try_exclusive_lock_key(&*session, PATIENT_EXPORT_DEFER_LOCK_KEY).await? {
                let started = std::time::Instant::now();
                let defer = Self::drop_patient_export_index(
                    &mut session,
                    estimated_resources,
                    self.patient_export_drop_lock_timeout,
                    self.patient_export_drop_retry_backoff,
                )
                .await?;
                if matches!(defer, PatientExportIndexDefer::Kept) {
                    // Dropping the session releases the exclusive lock.
                    return Ok(false);
                }
                session
                    .batch_execute(&downgrade_lock_sql(PATIENT_EXPORT_DEFER_LOCK_KEY))
                    .await
                    .map_err(|e| internal_error(format!("bulk ingest defer downgrade: {e}")))?;
                if matches!(defer, PatientExportIndexDefer::Dropped) {
                    tracing::info!(
                        index = %super::schema::PATIENT_EXPORT_INDEX_NAME,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        "bulk ingest: deferred idx_resources_patient_refs_v1 for bulk write"
                    );
                }
                break;
            }
            if Self::try_shared_lock_key(&*session, PATIENT_EXPORT_DEFER_LOCK_KEY).await? {
                tracing::info!(
                    "bulk ingest: another run holds the patient_export_index defer window; joining it"
                );
                break;
            }
            if std::time::Instant::now() >= wait_deadline {
                tracing::warn!(
                    wait_secs = PATIENT_EXPORT_LOCK_WAIT_TIMEOUT.as_secs(),
                    "bulk ingest: timed out waiting for patient_export_index advisory lock; \
                     keeping index active for this ingest"
                );
                return Ok(false);
            }
            // Another process holds the exclusive lock (dropping or running
            // `CREATE INDEX CONCURRENTLY`). Keep `session` idle while waiting.
            tokio::time::sleep(PATIENT_EXPORT_LOCK_POLL_INTERVAL).await;
        }
        // Exports in this process stop asking for the index until it is back.
        self.set_patient_export_index_ready(false);
        state.session = Some(session);
        state.active = 1;
        Ok(true)
    }

    /// `SubmitWorkerStorage::end_bulk_ingest` for PostgreSQL: leaves the
    /// window [`Self::begin_patient_export_index_defer_pg`] opened. The last
    /// run out, across every process, rebuilds the index.
    pub(crate) async fn end_patient_export_index_defer_pg(&self) -> StorageResult<()> {
        let mut state = self.patient_export_defer.lock().await;
        state.active = state.active.saturating_sub(1);
        if state.active > 0 {
            return Ok(());
        }
        let Some(session) = state.session.take() else {
            return Ok(());
        };
        session
            .batch_execute(&lock_sql_for(
                "pg_advisory_unlock_shared",
                PATIENT_EXPORT_DEFER_LOCK_KEY,
            ))
            .await
            .map_err(|e| internal_error(format!("bulk ingest defer unlock: {e}")))?;
        if !Self::try_exclusive_lock_key(&*session, PATIENT_EXPORT_DEFER_LOCK_KEY).await? {
            tracing::info!(
                "bulk ingest: another run is still inside the patient_export_index defer \
                 window; it rebuilds"
            );
            return Ok(());
        }
        let started = std::time::Instant::now();
        let result = self
            .rebuild_deferred_indexes_for_scope(SCOPE_PATIENT_EXPORT_INDEX)
            .await;
        if let Ok((built, _)) = &result
            && *built > 0
        {
            self.set_patient_export_index_ready(true);
            tracing::info!(
                built,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "bulk ingest: rebuilt idx_resources_patient_refs_v1"
            );
        }
        drop(session);
        result.map(|_| ())
    }

    /// `ReindexTarget::begin_bulk_index_rebuild` for PostgreSQL.
    pub(crate) async fn begin_bulk_index_rebuild_pg(&self) -> StorageResult<()> {
        if self.is_search_offloaded() {
            return Ok(());
        }
        let mut state = self.bulk_index_rebuild.lock().await;
        if state.active > 0 {
            state.active += 1;
            return Ok(());
        }
        let mut session = self.bulk_rebuild_session().await?;
        if Self::try_exclusive_bulk_rebuild_lock(&*session).await? {
            let started = std::time::Instant::now();
            let (dropped, dropped_fts) =
                Self::drop_search_value_indexes(&mut session, self.bulk_index_rebuild_fts).await?;
            session
                .batch_execute(&format!(
                    "{}; {}",
                    lock_sql("pg_advisory_lock_shared"),
                    lock_sql("pg_advisory_unlock")
                ))
                .await
                .map_err(|e| internal_error(format!("bulk index rebuild lock: {e}")))?;
            if dropped_fts {
                tracing::info!(
                    dropped,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "bulk index rebuild: search_index and resource_fts indexes dropped for the run"
                );
            } else {
                tracing::info!(
                    dropped,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "bulk index rebuild: search_index value indexes dropped for the run"
                );
            }
        } else {
            session
                .batch_execute(&lock_sql("pg_advisory_lock_shared"))
                .await
                .map_err(|e| internal_error(format!("bulk index rebuild lock: {e}")))?;
            tracing::info!(
                "bulk index rebuild: another run holds the search_index window; joining it"
            );
        }
        state.session = Some(session);
        state.active = 1;
        Ok(())
    }

    /// `ReindexTarget::end_bulk_index_rebuild` for PostgreSQL.
    pub(crate) async fn end_bulk_index_rebuild_pg(&self) -> StorageResult<()> {
        if self.is_search_offloaded() {
            return Ok(());
        }
        let mut state = self.bulk_index_rebuild.lock().await;
        state.active = state.active.saturating_sub(1);
        if state.active > 0 {
            return Ok(());
        }
        let Some(session) = state.session.take() else {
            return Ok(());
        };
        session
            .batch_execute(&lock_sql("pg_advisory_unlock_shared"))
            .await
            .map_err(|e| internal_error(format!("bulk index rebuild unlock: {e}")))?;
        if !Self::try_exclusive_bulk_rebuild_lock(&*session).await? {
            tracing::info!(
                "bulk index rebuild: another run is still inside the window; it rebuilds"
            );
            return Ok(());
        }
        let started = std::time::Instant::now();
        let result = self
            .rebuild_deferred_indexes_for_scope(SCOPE_SEARCH_INDEX)
            .await;
        if let Ok((built, rebuilt_fts)) = &result {
            if *rebuilt_fts {
                tracing::info!(
                    built,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "bulk index rebuild: search_index and resource_fts indexes rebuilt"
                );
            } else {
                tracing::info!(
                    built,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "bulk index rebuild: search_index value indexes rebuilt"
                );
            }
        }
        drop(session);
        result.map(|_| ())
    }

    /// `ReindexTarget::restore_bulk_indexes` for PostgreSQL: joins the window
    /// without dropping anything and leaves it, so the last run out builds what
    /// is still recorded. The shared request waits for a build under way and
    /// for the session of a failed one, which the server closes asynchronously.
    pub(crate) async fn restore_bulk_indexes_pg(&self) -> StorageResult<()> {
        if self.is_search_offloaded() {
            return Ok(());
        }
        {
            let mut state = self.bulk_index_rebuild.lock().await;
            if state.active == 0 {
                let session = self.bulk_rebuild_session().await?;
                session
                    .batch_execute(&lock_sql("pg_advisory_lock_shared"))
                    .await
                    .map_err(|e| internal_error(format!("bulk index rebuild lock: {e}")))?;
                state.session = Some(session);
            }
            state.active += 1;
        }
        self.end_bulk_index_rebuild_pg().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fts_index_definition_detection_is_accurate() {
        assert!(is_fts_index_definition(
            "CREATE INDEX idx_fts_content ON public.resource_fts USING gin (content_tsvector)"
        ));
        assert!(is_fts_index_definition(
            "CREATE INDEX idx_fts_narrative ON resource_fts USING gin (narrative_tsvector)"
        ));
        assert!(!is_fts_index_definition(
            "CREATE INDEX idx_search_date ON public.search_index USING btree (tenant_id)"
        ));
    }

    #[test]
    fn fts_droppable_sql_restricts_resource_fts_to_allowlisted_gin_indexes() {
        assert!(
            DROPPABLE_SEARCH_AND_FTS_INDEXES_SQL
                .contains("i.indrelid = to_regclass('resource_fts')"),
            "FTS drop SQL must match resource_fts explicitly"
        );
        assert!(
            DROPPABLE_SEARCH_AND_FTS_INDEXES_SQL
                .contains("AND c.relname IN ('idx_fts_content', 'idx_fts_narrative')"),
            "FTS drop SQL must restrict resource_fts drops to the two GIN indexes"
        );
        assert!(
            !DROPPABLE_SEARCH_AND_FTS_INDEXES_SQL
                .contains("IN (to_regclass('search_index'), to_regclass('resource_fts'))"),
            "FTS drop SQL must not drop arbitrary non-unique indexes on resource_fts"
        );
    }

    #[test]
    fn maintenance_work_mem_accepts_plain_sizes_only() {
        assert_eq!(build_maintenance_work_mem(Some("1GB")), "1GB");
        assert_eq!(build_maintenance_work_mem(Some(" 512MB ")), "512MB");
        assert_eq!(build_maintenance_work_mem(Some("65536")), "65536");
        assert_eq!(build_maintenance_work_mem(Some("65536kB")), "65536kB");
        for bad in ["", "MB", "1 GB", "1TB", "1GB'; DROP TABLE x; --", "-1MB"] {
            assert_eq!(
                build_maintenance_work_mem(Some(bad)),
                DEFAULT_BUILD_MAINTENANCE_WORK_MEM,
                "{bad:?}"
            );
        }
        assert_eq!(
            build_maintenance_work_mem(None),
            DEFAULT_BUILD_MAINTENANCE_WORK_MEM
        );
    }

    #[test]
    fn build_concurrency_defaults_and_floor() {
        assert_eq!(build_concurrency(None), DEFAULT_BUILD_CONCURRENCY);
        assert_eq!(build_concurrency(Some("0")), DEFAULT_BUILD_CONCURRENCY);
        assert_eq!(build_concurrency(Some("x")), DEFAULT_BUILD_CONCURRENCY);
        assert_eq!(build_concurrency(Some("8")), 8);
    }

    #[test]
    fn patient_export_defer_keeps_the_index_for_a_small_manifest_on_a_large_table() {
        // An empty or small table always defers: the rebuild is cheap.
        assert!(should_defer_patient_export_index(0, Some(10)));
        assert!(should_defer_patient_export_index(50_000, Some(100)));
        // A manifest under 5% of a large table keeps the index.
        assert!(!should_defer_patient_export_index(1_000_000, Some(500)));
        assert!(!should_defer_patient_export_index(
            20_000_000,
            Some(100_000)
        ));
        // From 5% up it defers.
        assert!(should_defer_patient_export_index(1_000_000, Some(50_000)));
        assert!(should_defer_patient_export_index(1_000_000, Some(250_000)));
        // So does a manifest of unknown size.
        assert!(should_defer_patient_export_index(1_000_000, None));
    }

    #[test]
    fn index_definitions_become_idempotent() {
        assert_eq!(
            idempotent_index_definition(
                "CREATE INDEX idx_search_date ON public.search_index USING btree (tenant_id)"
            ),
            "CREATE INDEX IF NOT EXISTS idx_search_date ON public.search_index USING btree (tenant_id)"
        );
        let already = "CREATE INDEX IF NOT EXISTS x ON search_index (a)";
        assert_eq!(idempotent_index_definition(already), already);
    }

    #[test]
    fn index_definitions_become_concurrent() {
        assert_eq!(
            concurrent_index_definition(
                "CREATE INDEX idx_resources_patient_refs_v1 ON public.resources USING gin (hfs_patient_references_v1(data)) WHERE (is_deleted = false)"
            ),
            "CREATE INDEX CONCURRENTLY idx_resources_patient_refs_v1 ON public.resources USING gin (hfs_patient_references_v1(data)) WHERE (is_deleted = false)"
        );
        assert_eq!(
            concurrent_index_definition("CREATE INDEX IF NOT EXISTS x ON resources (id)"),
            "CREATE INDEX CONCURRENTLY IF NOT EXISTS x ON resources (id)"
        );
        let already = "CREATE INDEX CONCURRENTLY x ON resources (id)";
        assert_eq!(concurrent_index_definition(already), already);
    }
}
