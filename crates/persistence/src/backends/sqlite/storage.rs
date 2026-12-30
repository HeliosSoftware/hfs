//! ResourceStorage and VersionedStorage implementations for SQLite.

use crate::core::transaction::BundleTransactionState;
use crate::core::{BundleEntryTarget, parse_bundle_entry_target};

use crate::backends::sql_literal::sql_string_literal;
use async_trait::async_trait;
use chrono::Utc;
use helios_fhir::FhirVersion;
use rusqlite::{ToSql, params};
use serde_json::Value;

use crate::core::history::{
    DifferentialHistoryProvider, HistoryEntry, HistoryMethod, HistoryPage, HistoryParams,
    InstanceHistoryProvider, SystemHistoryProvider, TypeHistoryProvider,
};
use crate::core::transaction::{
    BundleEntry, BundleEntryResult, BundleMethod, BundleProvider, BundleResult, BundleType,
    PatchCandidateValidator, patch_update_result, prepare_bundle_patch,
};
use crate::core::{
    ConditionalCreateResult, ConditionalDeleteResult, ConditionalStorage, ConditionalUpdateResult,
    PurgableStorage, ResourceStorage, SearchProvider, VersionedStorage, bundle_if_match_gate,
    if_match_field_satisfied, normalize_etag,
};
use crate::error::TransactionError;
use crate::error::{
    BackendError, ConcurrencyError, QueryErrorExt, ResourceError, StorageError, StorageResult,
};
use crate::search::reindex::{
    ReindexIdRange, ReindexSource, ReindexTarget, ResourcePage, SkippedResource,
};
use crate::tenant::{Operation, TenantContext};
use crate::types::Pagination;
use crate::types::SearchQuery;
use crate::types::{CursorValue, Page, PageCursor, PageInfo, StoredResource, merge_update_meta};

use super::SqliteBackend;
use super::bulk_submit::{
    delete_reindex_checkpoint, retry_bookkeeping_on_busy_async,
    retry_bookkeeping_read_on_busy_async,
};
use super::search::writer::{SqlValue, SqliteSearchIndexWriter};
use super::search_impl::invalid_cursor;

/// How long the tenant registry admin paths (`count_by_tenant`,
/// `list_tenants`, `register_tenant`, `deregister_tenant`,
/// `purge_tenant_data`) keep retrying a busy/locked statement (#1827).
///
/// What this covers is the shared-cache in-memory database
/// ([`SqliteBackend::in_memory`]). There locking is per table, and a statement
/// that meets a table another connection is reading (or writing) fails at once
/// with `SQLITE_LOCKED_SHAREDCACHE`: SQLite never calls the busy handler for
/// that code, so `busy_timeout` does not help. With the tenant reads on
/// blocking threads, an inventory refresh can overlap a tenant delete and
/// fail it. The conflicting statement is short, so a brief retry outlasts it.
/// On a file database a busy only surfaces after the whole `busy_timeout`,
/// which by default is far past this budget, so no retry is added there.
const TENANT_ADMIN_LOCK_RETRY_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);

fn internal_error(message: String) -> StorageError {
    StorageError::Backend(BackendError::Internal {
        backend_name: "sqlite".to_string(),
        message,
        source: None,
    })
}

/// How many times a reindex page waits for the write lock, `busy_timeout` each,
/// before it is given up on.
const REINDEX_BEGIN_ATTEMPTS: u32 = 5;

/// The per-resource errors for a reindex page whose `BEGIN` or `COMMIT`
/// failed. Busy/locked means another writer held the lock past
/// `busy_timeout`: nothing was written and an unchanged retry usually
/// succeeds, so it is [`BackendError::Unavailable`], which the reindex driver
/// records as retryable — the same verdict `classify_sqlite_error` gives
/// every other busy statement. Before, the whole page came back `Internal`
/// and the automatic retry skipped it as permanent.
fn reindex_page_errors(
    context: &str,
    err: &rusqlite::Error,
    count: usize,
) -> Vec<StorageResult<usize>> {
    let message = format!("{context}: {err}");
    let busy = crate::error::is_sqlite_busy_or_locked(err);
    (0..count)
        .map(|_| {
            Err(if busy {
                StorageError::Backend(crate::error::sqlite_unavailable(context, err))
            } else {
                internal_error(message.clone())
            })
        })
        .collect()
}

fn serialization_error(message: String) -> StorageError {
    StorageError::Backend(BackendError::SerializationError { message })
}

/// The database-free product of indexing one resource: every `search_index`
/// row's bound parameters (or the extraction error that sends the write to
/// the minimal fallback), the contained resources' rows, and the full-text
/// content. Built by [`SqliteBackend::prepare_index`], written by
/// [`SqliteBackend::write_prepared_index`].
pub(crate) struct PreparedIndex {
    rows: Result<Vec<Vec<SqlValue>>, String>,
    contained_rows: Vec<Vec<SqlValue>>,
    fts: Option<super::search::fts::SearchableContent>,
    incomplete: bool,
}

/// SQLite's json_each unwraps strings. When a view walks code.coding.where(...),
/// the next json_extract can therefore read a stringified object that token
/// extraction skipped. A primitive code field is itself a legitimate string.
fn has_stringified_coding(resource: &Value, resource_type: &str, version: FhirVersion) -> bool {
    ["code", "vaccineCode"].iter().any(|field| {
        let Some(value) = resource.get(*field) else {
            return false;
        };
        let concepts = value
            .as_array()
            .map_or(std::slice::from_ref(value), Vec::as_slice);
        concepts.iter().any(|concept| {
            if let Some(text) = concept.as_str() {
                return text.contains('{')
                    && matches!(
                        helios_fhir::get_field_type(version, resource_type, field),
                        Some(("CodeableConcept", _))
                    );
            }
            concept
                .get("coding")
                .and_then(Value::as_array)
                .is_some_and(|codings| codings.iter().any(Value::is_string))
        })
    })
}

/// Batches below this size are prepared on the calling thread.
const PARALLEL_PREPARE_MIN_BATCH: usize = 16;

/// Runs currently inside a bulk index rebuild, process-wide: the indexes are
/// per database, not per run, so the first run in drops them and the last
/// one out rebuilds them. Held across the DROP / CREATE so two runs cannot
/// race each other's transition.
static BULK_INDEX_REBUILDS: parking_lot::Mutex<usize> = parking_lot::Mutex::new(0);

/// The pool [`SqliteBackend::prepare_index_batch`] runs on. Its own pool
/// rather than rayon's global one so its width can be set independently of
/// anything else in the process that uses rayon: `HFS_INDEX_THREADS`,
/// defaulting to the machine's parallelism.
fn index_prepare_pool() -> &'static rayon::ThreadPool {
    static POOL: std::sync::OnceLock<rayon::ThreadPool> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        let threads = std::env::var("HFS_INDEX_THREADS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or_else(|| {
                std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(4)
            });
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("hfs-index-{i}"))
            .build()
            .expect("build index thread pool")
    })
}

/// Whether the optional `resource_fts` FTS5 virtual table exists on this
/// database.
///
/// FTS5 is an optional SQLite compile-time feature. `create_fts_table`
/// (`schema.rs`) succeeds silently when it is absent, so `resource_fts` may
/// legitimately not exist — and a database created by an FTS5-less build keeps
/// no table even once reopened by an FTS5-capable one, because the `v2 -> v3`
/// migration is already recorded as done.
///
/// Callers therefore probe before touching the table, and treat "table absent"
/// (a determinate fact: there is nothing indexed, so nothing to erase) very
/// differently from "the statement failed" (an unknown, which must never be
/// swallowed on a purge path — see the `DELETE FROM resource_fts` call sites).
///
/// Cheap: `sqlite_master` is answered from the connection's in-memory schema
/// cache and does not touch disk.
/// Any `SQLITE_CONSTRAINT` failure (primary key, unique, NOT NULL, foreign
/// key). The plain-INSERT-first paths (`resource_fts_map` here, the bulk
/// receipts in `bulk_submit.rs`) retry with their conflict-resolving statement
/// on this, which then reports whatever is really wrong.
pub(crate) fn is_constraint_violation(e: &rusqlite::Error) -> bool {
    matches!(
        e,
        rusqlite::Error::SqliteFailure(f, _) if f.code == rusqlite::ErrorCode::ConstraintViolation
    )
}

pub(crate) fn fts_table_exists(conn: &rusqlite::Connection) -> StorageResult<bool> {
    use rusqlite::OptionalExtension;

    conn.prepare_cached("SELECT 1 FROM sqlite_master WHERE type='table' AND name='resource_fts'")
        .and_then(|mut stmt| stmt.query_row([], |_| Ok(())).optional())
        .map(|found| found.is_some())
        .or_query_error("Failed to probe for resource_fts")
}

/// Whether the `search_index_fts` external-content table — the
/// `:text-advanced` index the `search_index_fts_*` triggers feed — exists on
/// this database. Absent when FTS5 was unavailable at schema creation, in
/// which case the triggers are absent too. The same schema-cache probe as
/// [`fts_table_exists`].
pub(crate) fn search_index_fts_exists(conn: &rusqlite::Connection) -> StorageResult<bool> {
    use rusqlite::OptionalExtension;

    conn.prepare_cached(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name='search_index_fts'",
    )
    .and_then(|mut stmt| stmt.query_row([], |_| Ok(())).optional())
    .map(|found| found.is_some())
    .map_err(|e| internal_error(format!("Failed to probe for search_index_fts: {e}")))
}

/// Switches a per-connection `sqlite3_db_config` flag off and back on when
/// dropped.
///
/// The reindex page write turns trigger and foreign-key enforcement off on
/// its connection for one page (see
/// [`SqliteBackend::write_reindex_page_fast`]). Both are connection
/// settings, and the connection goes back to a pool shared with every
/// foreground writer, so they must come back on on every exit path —
/// success, error and unwind alike — which a guard guarantees and a sequence
/// of statements would not. SQLite expires the connection's prepared
/// statements on each flip, so a statement compiled with the flag on is
/// recompiled without it, and vice versa.
struct DbConfigRestore<'a> {
    conn: &'a rusqlite::Connection,
    flag: rusqlite::config::DbConfig,
    /// Whether the flag was on before the switch: a connection configured
    /// without it (`enable_foreign_keys: false`) is left that way.
    was_on: bool,
}

impl<'a> DbConfigRestore<'a> {
    fn switch_off(
        conn: &'a rusqlite::Connection,
        flag: rusqlite::config::DbConfig,
    ) -> StorageResult<Self> {
        let was_on = conn
            .db_config(flag)
            .map_err(|e| internal_error(format!("read {flag:?}: {e}")))?;
        if was_on {
            conn.set_db_config(flag, false)
                .map_err(|e| internal_error(format!("switch {flag:?} off: {e}")))?;
        }
        Ok(Self { conn, flag, was_on })
    }
}

impl Drop for DbConfigRestore<'_> {
    fn drop(&mut self) {
        if !self.was_on {
            return;
        }
        if let Err(e) = self.conn.set_db_config(self.flag, true) {
            tracing::error!(
                flag = ?self.flag,
                error = %e,
                "failed to switch a connection flag back on after a reindex page"
            );
        }
    }
}

/// Orders the `search_index` rows of one page the way the value indexes are
/// keyed — `param_name`, then the value columns each partial index leads
/// with, then `resource_key` — so consecutive inserts into each index land
/// on the same or an adjacent leaf instead of a random descent per row.
/// Pure ordering: the row set written is unchanged.
fn cmp_index_rows(a: &[SqlValue], b: &[SqlValue]) -> std::cmp::Ordering {
    // Column positions in `SqliteSearchIndexWriter::insert_sql`, in the
    // order the partial indexes of `schema::SEARCH_VALUE_INDEXES` lead with
    // them. A row populates the columns of one search parameter type, so
    // within a `param_name` the first populated columns decide.
    const KEY: [usize; 21] = [
        3,  // param_name
        5,  // value_string                  idx_search_string
        23, // value_string_folded           idx_search_string_folded
        7,  // value_token_code              idx_search_token (code-first, v46)
        6,  // value_token_system
        9,  // value_date                    idx_search_date
        25, // value_date_end                idx_search_date_end
        27, // value_date_start              idx_search_date_start
        11, // value_number                  idx_search_number
        12, // value_quantity_value          idx_search_quantity
        13, // value_quantity_unit
        29, // value_quantity_high           idx_search_quantity_high
        22, // value_quantity_canonical_unit idx_search_quantity_canonical
        21, // value_quantity_canonical_value
        30, // value_quantity_canonical_high  idx_search_quantity_canonical_high
        15, // value_reference               idx_search_reference
        20, // value_reference_display       idx_search_reference_display
        16, // value_uri                     idx_search_uri
        18, // value_identifier_type_system  idx_search_identifier_type
        19, // value_identifier_type_code
        24, // resource_key
    ];
    for ix in KEY {
        let ordering = cmp_sql_values(&a[ix], &b[ix]);
        if ordering != std::cmp::Ordering::Equal {
            return ordering;
        }
    }
    std::cmp::Ordering::Equal
}

/// A total order over [`SqlValue`]s: NULL first, then numbers, then text —
/// SQLite's own storage-class order, which is all the page sort needs.
fn cmp_sql_values(a: &SqlValue, b: &SqlValue) -> std::cmp::Ordering {
    fn class(v: &SqlValue) -> (u8, Option<f64>, Option<&str>) {
        match v {
            SqlValue::Null | SqlValue::OptString(None) | SqlValue::OptInt(None) => (0, None, None),
            SqlValue::Int(i) | SqlValue::OptInt(Some(i)) => (1, Some(*i as f64), None),
            SqlValue::Float(f) => (1, Some(*f), None),
            SqlValue::String(s) | SqlValue::OptString(Some(s)) => (2, None, Some(s.as_str())),
        }
    }
    let (class_a, number_a, text_a) = class(a);
    let (class_b, number_b, text_b) = class(b);
    class_a
        .cmp(&class_b)
        .then_with(|| match (number_a, number_b) {
            (Some(x), Some(y)) => x.total_cmp(&y),
            _ => std::cmp::Ordering::Equal,
        })
        .then_with(|| text_a.cmp(&text_b))
}

/// `HFS_SQLITE_INDEX_BUILD_THREADS`: worker threads SQLite's sorter may use
/// for each `CREATE INDEX` of a bulk index rebuild's tail (`PRAGMA threads`
/// on the building connection only). Default 4; `0` keeps SQLite's
/// single-threaded sort.
const INDEX_BUILD_THREADS_DEFAULT: i64 = 4;

/// `HFS_SQLITE_INDEX_BUILD_CACHE_KB`: page cache, in KiB, of the building
/// connection for that tail. It also sizes the sorter's in-memory runs, and
/// the sorter keeps up to `threads + 1` of them, so the tail's working
/// memory is about `(threads + 1) × min(cache, 512 MiB)`: 256 MiB with four
/// threads is ~1.25 GB, measured to cut the sort part of the tail by a third
/// on a 72k rebuild. Reset to the pool's value afterwards.
const INDEX_BUILD_CACHE_KB_DEFAULT: i64 = 262_144;

fn env_i64(name: &str, default: i64) -> i64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|v| *v >= 0)
        .unwrap_or(default)
}

/// The `CREATE INDEX` tail of a bulk index rebuild: every missing
/// `search_index` value index, built on `conn` with the sorter settings
/// above and the pool's settings restored afterwards whatever happened.
fn build_search_value_indexes(conn: &rusqlite::Connection) -> StorageResult<usize> {
    let threads = env_i64(
        "HFS_SQLITE_INDEX_BUILD_THREADS",
        INDEX_BUILD_THREADS_DEFAULT,
    );
    let cache_kb = env_i64(
        "HFS_SQLITE_INDEX_BUILD_CACHE_KB",
        INDEX_BUILD_CACHE_KB_DEFAULT,
    );
    conn.execute_batch(&format!(
        "PRAGMA threads = {threads}; PRAGMA cache_size = -{cache_kb};"
    ))
    .map_err(|e| internal_error(format!("index build pragmas: {e}")))?;
    let built = super::schema::ensure_search_value_indexes(conn);
    let reset = conn.execute_batch(&format!(
        "PRAGMA threads = 0; PRAGMA cache_size = -{};",
        super::backend::connection_cache_kb()
    ));
    let built = built?;
    reset.map_err(|e| internal_error(format!("index build pragma reset: {e}")))?;
    Ok(built)
}

/// Cap on [`WriteMarker::recent_writes`](crate::core::WriteMarker): the count is
/// a change detector, not a figure, so it stops at this many rows (#1078).
const WRITE_MARKER_RECENT_CAP: i64 = 10_000;

/// The tenant's newest history timestamp: one descending probe of the
/// `(tenant_id, last_updated)` index (`idx_history_updated`), no sort.
const LATEST_WRITE_SQL: &str = "SELECT last_updated FROM resource_history \
     WHERE tenant_id = ?1 ORDER BY last_updated DESC LIMIT 1";

/// History rows at or after `?2`, counted over the same index range and
/// stopped after `?3` rows by the inner `LIMIT`.
const RECENT_WRITES_SQL: &str = "SELECT COUNT(*) FROM (SELECT 1 FROM resource_history \
     WHERE tenant_id = ?1 AND last_updated >= ?2 LIMIT ?3)";

/// One type's bucketed history deltas (`count_deltas_by_bucket`): `?1`
/// tenant, `?2` type, `?3` window bound, `?4` bucket width. The unary `+` keeps
/// the planner off `idx_history_resource` (present on databases created before
/// schema v45, which drops it), whose `(tenant_id, resource_type)`
/// equality looks better unanalysed but visits every version of the type with
/// a table read each; `idx_history_updated` covers the query (schema v40,
/// #2107), so it reads only the window, from the index alone.
const COUNT_DELTAS_BY_BUCKET_SQL: &str = "SELECT (CAST(strftime('%s', last_updated) AS INTEGER) / ?4) * ?4 AS bucket, \
            SUM(CASE WHEN is_deleted = 1 THEN -1 \
                     WHEN version_id = '1' THEN 1 \
                     ELSE 0 END) AS delta \
     FROM resource_history \
     WHERE tenant_id = ?1 AND +resource_type = ?2 AND last_updated >= ?3 \
     GROUP BY bucket HAVING delta != 0 ORDER BY bucket";

/// Several types' bucketed history deltas in one range read
/// (`count_deltas_by_type_and_bucket`): `?1` tenant, `?2` window bound, `?3`
/// bucket width, then one placeholder per type from `?4`. Answered from
/// `idx_history_updated` alone (schema v40, #2107); the `+` as in
/// [`COUNT_DELTAS_BY_BUCKET_SQL`].
fn count_deltas_by_type_and_bucket_sql(types: usize) -> String {
    let placeholders = (0..types)
        .map(|i| format!("?{}", i + 4))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "SELECT resource_type, \
                (CAST(strftime('%s', last_updated) AS INTEGER) / ?3) * ?3 AS bucket, \
                SUM(CASE WHEN is_deleted = 1 THEN -1 \
                         WHEN version_id = '1' THEN 1 \
                         ELSE 0 END) AS delta \
         FROM resource_history \
         WHERE tenant_id = ?1 AND last_updated >= ?2 \
           AND +resource_type IN ({placeholders}) \
         GROUP BY resource_type, bucket HAVING delta != 0 \
         ORDER BY resource_type, bucket"
    )
}

impl SqliteBackend {
    /// [`ResourceStorage::latest_write_marker`] with the `recent_writes` cap as
    /// a parameter, so tests can exercise the cap without 10,000 writes.
    async fn latest_write_marker_capped(
        &self,
        tenant: &TenantContext,
        recent_since: Option<chrono::DateTime<Utc>>,
        cap: i64,
    ) -> StorageResult<Option<crate::core::WriteMarker>> {
        use rusqlite::OptionalExtension;

        // Owned copies: the probes run in a blocking task (#959).
        let tenant_id = tenant.tenant_id().as_str().to_string();
        // Formatted the same RFC3339 way rows are written, so the raw-column
        // `last_updated >= ?2` range compares like-for-like and stays sargable
        // (see `count_deltas_by_bucket`).
        let since_bound = recent_since.map(|since| since.to_rfc3339());

        self.run_blocking(move |conn| {
            let latest: Option<String> = conn
                .prepare_cached(LATEST_WRITE_SQL)
                .and_then(|mut stmt| {
                    stmt.query_row(params![tenant_id], |row| row.get(0))
                        .optional()
                })
                .or_query_error("Failed to query latest write marker")?;
            let latest = latest
                .map(|s| {
                    chrono::DateTime::parse_from_rfc3339(&s)
                        .map(|dt| dt.with_timezone(&Utc))
                        .map_err(|e| internal_error(format!("Failed to parse last_updated: {}", e)))
                })
                .transpose()?;

            let recent_writes = match since_bound {
                Some(bound) => {
                    let n: i64 = conn
                        .prepare_cached(RECENT_WRITES_SQL)
                        .and_then(|mut stmt| {
                            stmt.query_row(params![tenant_id, bound, cap], |row| row.get(0))
                        })
                        .or_query_error("Failed to count recent writes")?;
                    Some(n.max(0) as u64)
                }
                None => None,
            };

            Ok(Some(crate::core::WriteMarker {
                latest,
                recent_writes,
            }))
        })
        .await
    }
}

/// Runs a `DELETE FROM resource_fts …` on a purge path, skipping it when FTS5
/// is unavailable and propagating any other failure.
///
/// The error handling is the point. Elsewhere in this backend an FTS delete is
/// best-effort (`let _ = …`), which is tolerable on an index-maintenance path
/// where the worst case is a stale entry. On a *purge* path it is not: a
/// swallowed failure means the API answers `200` — "the record is gone" — while
/// the resource's full text is still on disk. That is a false erasure
/// attestation, and it is the same class of defect issue #386 reports, just
/// reached by a different route. So: probe, then be strict.
fn purge_fts_rows(
    conn: &rusqlite::Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> StorageResult<()> {
    if !fts_table_exists(conn)? {
        return Ok(());
    }
    conn.execute(sql, params)
        .or_query_error("purge fts delete")?;
    Ok(())
}

/// Turns the FTS5 `secure-delete` option on for the full-text tables a purge
/// (of a tenant, a type or one resource) deletes from, `resource_fts` directly
/// and `search_index_fts` through the `search_index` triggers, and returns the
/// tables it changed for [`restore_fts_secure_delete`] (#3666).
///
/// Without the option an FTS5 delete only adds a delete marker, and the term
/// stays in its segment until a merge rewrites that segment. With it, the
/// delete removes the entries from the segments, and the connection's
/// `secure_delete` zeroes the bytes that frees.
///
/// This covers only the entries the purge itself deletes. A document that an
/// ordinary update or delete removed before the purge, with the option off,
/// left its entries in an older segment behind a delete marker; those stay in
/// live segment pages until FTS5 merges the segment (#3666 stays open for
/// that). It also makes the purge slower: measured at 10,000 resources, 15 to
/// 40 times the time without it, all under the write lock.
///
/// The option is stored in the table's `_config` shadow table, so it applies
/// to every connection. Call this inside the purge's transaction: a rollback
/// then undoes it, and no other writer runs while it is on.
///
/// A table that does not exist is skipped (see [`fts_table_exists`]), and so
/// is one that already has the option on, which then stays on.
fn enable_fts_secure_delete(conn: &rusqlite::Connection) -> StorageResult<Vec<&'static str>> {
    use rusqlite::OptionalExtension;

    let mut enabled = Vec::new();
    for (table, exists) in [
        ("resource_fts", fts_table_exists(conn)?),
        ("search_index_fts", search_index_fts_exists(conn)?),
    ] {
        if !exists {
            continue;
        }
        let already_on = conn
            .query_row(
                &format!("SELECT CAST(v AS INTEGER) FROM {table}_config WHERE k = 'secure-delete'"),
                [],
                |row| row.get::<_, Option<i64>>(0),
            )
            .optional()
            .or_query_error("purge fts secure-delete probe")?
            .flatten()
            .is_some_and(|v| v != 0);
        if already_on {
            continue;
        }
        conn.execute(
            &format!("INSERT INTO {table}({table}, rank) VALUES('secure-delete', 1)"),
            [],
        )
        .or_query_error("purge fts secure-delete on")?;
        enabled.push(table);
    }
    Ok(enabled)
}

/// Turns the FTS5 `secure-delete` option back off for `tables`, so ordinary
/// deletes and updates keep their cost.
///
/// FTS5 holds a transaction's deletes in memory and applies them to the
/// segments when it flushes, reading the option at that moment. Setting an
/// option flushes first, so the purge's deletes are applied while the option is
/// still on. Call this after the last delete and before the commit.
fn restore_fts_secure_delete(conn: &rusqlite::Connection, tables: &[&str]) -> StorageResult<()> {
    for table in tables {
        conn.execute(
            &format!("INSERT INTO {table}({table}, rank) VALUES('secure-delete', 0)"),
            [],
        )
        .or_query_error("purge fts secure-delete off")?;
    }
    Ok(())
}

/// One page of the ids `search_index` holds entries for, walked by
/// `resource_key` after `after_key`. Returns the ids and the last key seen.
fn list_index_ids_by_key(
    conn: &rusqlite::Connection,
    tenant_id: &str,
    resource_type: &str,
    after_key: i64,
    limit: i64,
) -> StorageResult<(Vec<String>, Option<i64>)> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT resource_key, MIN(resource_id) FROM search_index
              WHERE tenant_id = ?1 AND resource_type = ?2 AND resource_key > ?3
              GROUP BY resource_key ORDER BY resource_key LIMIT ?4",
        )
        .or_query_error("Failed to prepare indexed id listing")?;
    let rows = stmt
        .query_map(params![tenant_id, resource_type, after_key, limit], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .or_query_error("Failed to list indexed ids")?;
    let mut ids = Vec::new();
    let mut last = None;
    for row in rows {
        let (key, id) = row.or_query_error("Failed to read indexed id")?;
        last = Some(key);
        ids.push(id);
    }
    Ok((ids, last))
}

/// Deletes a tenant's Bulk Data Submit state, bulk export jobs and secondary
/// sync-failure ledger (#2279), children before parents.
///
/// Children are deleted explicitly even though most carry `ON DELETE CASCADE`:
/// foreign-key enforcement is configurable, and an erasure must not depend on it.
///
/// A bulk-submit or export worker holding a live lease is not stopped by the
/// purge and may write rows for the tenant afterwards; coordinating with
/// workers is out of scope here (see #2259 for ordering, #2146 for
/// transactionality).
fn purge_tenant_bulk_state(tx: &rusqlite::Connection, id: &str) -> StorageResult<()> {
    const STATEMENTS: [(&str, &str); 9] = [
        (
            "DELETE FROM bulk_submission_changes WHERE tenant_id = ?1",
            "purge bulk submission changes",
        ),
        (
            "DELETE FROM bulk_entry_results WHERE tenant_id = ?1",
            "purge bulk entry results",
        ),
        (
            "DELETE FROM bulk_manifest_file_progress WHERE tenant_id = ?1",
            "purge bulk manifest file progress",
        ),
        (
            "DELETE FROM bulk_submit_files WHERE tenant_id = ?1",
            "purge bulk submit files",
        ),
        (
            "DELETE FROM bulk_manifests WHERE tenant_id = ?1",
            "purge bulk manifests",
        ),
        (
            "DELETE FROM bulk_submissions WHERE tenant_id = ?1",
            "purge bulk submissions",
        ),
        (
            "DELETE FROM secondary_sync_failures WHERE tenant_id = ?1",
            "purge secondary sync failures",
        ),
        // These two have no tenant_id column; they hang off the job.
        (
            "DELETE FROM bulk_export_files
             WHERE job_id IN (SELECT id FROM bulk_export_jobs WHERE tenant_id = ?1)",
            "purge bulk export files",
        ),
        (
            "DELETE FROM bulk_export_progress
             WHERE job_id IN (SELECT id FROM bulk_export_jobs WHERE tenant_id = ?1)",
            "purge bulk export progress",
        ),
    ];
    for (sql, what) in STATEMENTS {
        tx.execute(sql, params![id]).or_query_error(what)?;
    }
    tx.execute(
        "DELETE FROM bulk_export_jobs WHERE tenant_id = ?1",
        params![id],
    )
    .or_query_error("purge bulk export jobs")?;
    Ok(())
}

#[async_trait]
impl ResourceStorage for SqliteBackend {
    fn backend_name(&self) -> &'static str {
        "sqlite"
    }

    async fn readiness_check(&self) -> Result<(), BackendError> {
        <Self as crate::core::Backend>::health_check(self).await
    }

    fn is_cluster_shared(&self) -> bool {
        false
    }

    fn sof_terminology_store(
        &self,
    ) -> Option<std::sync::Arc<dyn crate::core::sof_terminology::SofTerminologyStore>> {
        Some(std::sync::Arc::new(self.clone()))
    }

    fn subscription_authority_store(
        &self,
    ) -> Option<std::sync::Arc<dyn crate::core::subscription_authority::SubscriptionAuthorityStore>>
    {
        Some(std::sync::Arc::new(self.clone()))
    }

    fn sof_runner(&self) -> Option<std::sync::Arc<dyn crate::core::sof_runner::SofRunner>> {
        use crate::sof::sqlite::SqliteInDbRunner;
        let fhir_version = self.config().fhir_version;
        tracing::info!(runner = "sqlite-indb", ?fhir_version, "Creating SofRunner");
        Some(std::sync::Arc::new(
            SqliteInDbRunner::new(self.pool())
                .with_fhir_version(fhir_version)
                .with_search_offloaded(self.is_search_offloaded())
                .with_search_registries(std::sync::Arc::clone(self.tenant_registries()))
                .with_multitable_prefilter(self.config().sof_multitable_prefilter),
        ))
    }

    async fn create(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        resource: Value,
        fhir_version: FhirVersion,
    ) -> StorageResult<StoredResource> {
        tenant.check_permission(Operation::Create, resource_type)?;

        let tenant_id = tenant.tenant_id().as_str();

        // Extract or generate ID
        let id = resource
            .get("id")
            .and_then(|v| v.as_str())
            .map(String::from)
            .unwrap_or_else(crate::types::new_resource_id);

        // Ensure the resource has correct type and id
        let mut resource = resource;
        if let Some(obj) = resource.as_object_mut() {
            obj.insert(
                "resourceType".to_string(),
                Value::String(resource_type.to_string()),
            );
            obj.insert("id".to_string(), Value::String(id.clone()));
        }
        debug_assert!(
            !resource.is_object()
                || resource.get("id").and_then(Value::as_str) == Some(id.as_str()),
            "resources.data.id must match resources.id on sqlite create"
        );

        // Serialize the resource data
        let data = serde_json::to_vec(&resource)
            .map_err(|e| serialization_error(format!("Failed to serialize resource: {}", e)))?;

        // Extract the search values before taking a connection or the write
        // lock: it is pure CPU, and SQLite has one writer.
        let (resource, prepared) = self
            .prepare_index_for_write(tenant_id, resource_type, &id, resource)
            .await?;
        let mut conn = self.get_connection()?;

        let version_id = "1";
        let fhir_version_str = fhir_version.as_mime_param();

        // The resource row, its history row and its search index (with the
        // full-text rows) are ONE transaction, as update and delete already
        // are. This used to be ~17 auto-committed statements: each its own
        // WAL commit (+34% WAL per create, and one fsync per statement under
        // `synchronous=FULL`: 46 ms against 6 ms), and a failure part-way
        // left a resource with no, or half, of its search index.
        // IMMEDIATE takes the write lock up front, where the busy handler
        // applies, so the existence check below cannot race another create.
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| internal_error(format!("Failed to begin create: {}", e)))?;

        // Check if resource already exists
        let exists: bool = tx
            .query_row(
                "SELECT 1 FROM resources WHERE tenant_id = ?1 AND resource_type = ?2 AND id = ?3",
                params![tenant_id, resource_type, id],
                |_| Ok(true),
            )
            .unwrap_or(false);

        if exists {
            return Err(StorageError::Resource(ResourceError::AlreadyExists {
                resource_type: resource_type.to_string(),
                id: id.clone(),
            }));
        }

        // Stamped with the write lock held, so a create queued behind another
        // writer cannot commit with an earlier `last_updated` than one that
        // committed before it (`_since`, `_lastUpdated`, bulk export).
        let now = Utc::now();
        let last_updated = now.to_rfc3339();

        // Insert the resource
        tx.execute(
            "INSERT INTO resources (tenant_id, resource_type, id, version_id, data, last_updated, is_deleted, fhir_version)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7)",
            params![tenant_id, resource_type, id, version_id, data, last_updated, fhir_version_str],
        )
        .map_err(|e| internal_error(format!("Failed to insert resource: {}", e)))?;

        // Insert into history
        tx.execute(
            "INSERT INTO resource_history (tenant_id, resource_type, id, version_id, data, last_updated, is_deleted, fhir_version)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7)",
            params![tenant_id, resource_type, id, version_id, data, last_updated, fhir_version_str],
        )
        .map_err(|e| internal_error(format!("Failed to insert history: {}", e)))?;

        // Index the resource for search
        if let Some(prepared) = prepared {
            self.write_prepared_index(&tx, tenant_id, resource_type, &id, &resource, prepared)?;
        } else {
            mark_search_index_dirty_offloaded_sqlite(&tx, tenant_id, resource_type)?;
        }
        if resource_type == "SearchParameter"
            && self.tenant_registries().create_affects_overlay(&resource)
        {
            mark_search_parameter_dirty_sqlite(&tx, tenant_id, &[&resource])?;
        }

        tx.commit()
            .map_err(|e| internal_error(format!("Failed to commit create: {}", e)))?;

        // An overlay-affecting SearchParameter write changes this tenant's
        // registry — drop the cached copy so the next access rebuilds from
        // storage. Seeded spec copies never affect the overlay (see
        // `create_affects_overlay`), which keeps bulk seeding from triggering
        // an O(n²) rebuild storm.
        if resource_type == "SearchParameter"
            && self.tenant_registries().create_affects_overlay(&resource)
        {
            self.tenant_registries().invalidate(tenant_id);
        }

        // Return the stored resource with updated metadata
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

    async fn create_or_update(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        resource: Value,
        fhir_version: FhirVersion,
    ) -> StorageResult<(StoredResource, bool)> {
        // Every branch below is a check-then-act on the `read`: another writer
        // can create, bump, delete or restore the row in between. Each write is
        // a compare-and-swap, so a lost race surfaces as a typed error — and
        // because this method decides existence itself, none of those errors is
        // a legitimate answer from it: `VersionConflict` from `update`,
        // `AlreadyExists` from `create`, and `NotFound` from `update` (deleted
        // underneath it) or `restore_deleted` (another PUT restored the
        // tombstone first) all mean "re-read and go again". The retries are
        // bounded, the same as PostgreSQL's and MongoDB's, so the last attempt's
        // error propagates rather than spinning forever.
        const MAX_CAS_RETRIES: usize = 3;
        let mut attempts = 0;
        let mut resource = resource;
        loop {
            // Each attempt consumes a body; keep a copy only while a retry is
            // still possible so the final attempt moves rather than clones.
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
        let tenant = tenant.clone();
        let resource_type = resource_type.to_string();
        let id = id.to_string();
        self.run_read(move |conn| {
            let (tenant, resource_type, id) = (&tenant, resource_type.as_str(), id.as_str());
            let tenant_id = tenant.tenant_id().as_str();

            let result = conn.query_row(
                "SELECT version_id, data, last_updated, is_deleted, deleted_at, fhir_version
             FROM resources
             WHERE tenant_id = ?1 AND resource_type = ?2 AND id = ?3",
                params![tenant_id, resource_type, id],
                |row| {
                    let version_id: String = row.get(0)?;
                    let data: Vec<u8> = row.get(1)?;
                    let last_updated: String = row.get(2)?;
                    let is_deleted: i32 = row.get(3)?;
                    let deleted_at: Option<String> = row.get(4)?;
                    let fhir_version: String = row.get(5)?;
                    Ok((
                        version_id,
                        data,
                        last_updated,
                        is_deleted,
                        deleted_at,
                        fhir_version,
                    ))
                },
            );

            match result {
                Ok((version_id, data, last_updated, is_deleted, deleted_at, fhir_version_str)) => {
                    // If deleted, return Gone error
                    if is_deleted != 0 {
                        let deleted_at = deleted_at.and_then(|s| {
                            chrono::DateTime::parse_from_rfc3339(&s)
                                .ok()
                                .map(|dt| dt.with_timezone(&Utc))
                        });
                        return Err(StorageError::Resource(ResourceError::Gone {
                            resource_type: resource_type.to_string(),
                            id: id.to_string(),
                            deleted_at,
                        }));
                    }

                    let json_data: serde_json::Value =
                        serde_json::from_slice(&data).map_err(|e| {
                            serialization_error(format!("Failed to deserialize resource: {}", e))
                        })?;

                    let last_updated = chrono::DateTime::parse_from_rfc3339(&last_updated)
                        .map_err(|e| {
                            internal_error(format!("Failed to parse last_updated: {}", e))
                        })?
                        .with_timezone(&Utc);

                    // Parse the FHIR version from storage
                    let fhir_version = FhirVersion::from_storage(&fhir_version_str)
                        .unwrap_or_else(helios_fhir::FhirVersion::default_enabled);

                    Ok(Some(StoredResource::from_storage(
                        resource_type,
                        id,
                        version_id,
                        tenant.tenant_id().clone(),
                        json_data,
                        last_updated,
                        last_updated,
                        None,
                        fhir_version,
                    )))
                }
                Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                Err(e) => Err(internal_error(format!("Failed to read resource: {}", e))),
            }
        })
        .await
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
        self.soft_delete(tenant, resource_type, id, None)
    }

    async fn delete_versioned(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        expected_version: &str,
    ) -> StorageResult<()> {
        self.soft_delete(tenant, resource_type, id, Some(expected_version))
    }

    async fn count(
        &self,
        tenant: &TenantContext,
        resource_type: Option<&str>,
    ) -> StorageResult<u64> {
        // An unfiltered `COUNT(*)` is a full index scan — seconds on a
        // multi-million-row database — so it runs on a blocking thread rather
        // than on a tokio worker (#959). The closure must be `'static`, hence
        // the owned copies of both borrowed inputs.
        let tenant_id = tenant.tenant_id().as_str().to_string();
        let resource_type = resource_type.map(str::to_string);

        self.run_blocking(move |conn| {
            let count: i64 = if let Some(rt) = resource_type {
                conn.query_row(
                    "SELECT COUNT(*) FROM resources WHERE tenant_id = ?1 AND resource_type = ?2 AND is_deleted = 0",
                    params![tenant_id, rt],
                    |row| row.get(0),
                )
            } else {
                conn.query_row(
                    "SELECT COUNT(*) FROM resources WHERE tenant_id = ?1 AND is_deleted = 0",
                    params![tenant_id],
                    |row| row.get(0),
                )
            }
            .or_query_error("Failed to count resources")?;

            Ok(count as u64)
        })
        .await
    }

    async fn count_by_day(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        since: chrono::DateTime<chrono::Utc>,
    ) -> StorageResult<Vec<crate::core::DailyResourceCount>> {
        // Owned copies of the borrowed inputs: the aggregate below runs in a
        // blocking task (#959), whose closure must be `'static`.
        let tenant_id = tenant.tenant_id().as_str().to_string();
        let resource_type = resource_type.to_string();
        // `last_updated` is stored as an RFC3339 UTC string (Utc::now().to_rfc3339()),
        // e.g. `2026-06-01T14:30:00.123+00:00` — always `+00:00`, with a fixed-width
        // `YYYY-MM-DDTHH:MM:SS` prefix. Its first 10 characters are the UTC calendar
        // day, so we bucket on that prefix in SELECT/GROUP BY. The WHERE filter, by
        // contrast, ranges over the *raw* column so the `(tenant_id, last_updated)`
        // index can prune by date (wrapping the column in `substr(...)` would force a
        // full scan). `since_bound` is the start-of-day timestamp for `since` in the
        // stored format; since every stored value shares that fixed prefix and any
        // sub-day suffix (`.` = 0x2E or `+` = 0x2B) sorts at/after `...T00:00:00+00:00`,
        // the lexicographic `>=` selects exactly the rows the day-prefix filter did.
        let since_bound = since
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .expect("00:00:00 is always a valid time")
            .and_utc()
            .to_rfc3339();

        self.run_blocking(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT substr(last_updated, 1, 10) AS day, COUNT(*) AS n \
                     FROM resources \
                     WHERE tenant_id = ?1 AND resource_type = ?2 AND is_deleted = 0 \
                       AND last_updated >= ?3 \
                     GROUP BY day ORDER BY day",
                )
                .or_query_error("Failed to prepare count_by_day")?;

            let rows = stmt
                .query_map(params![tenant_id, resource_type, since_bound], |row| {
                    let day: String = row.get(0)?;
                    let n: i64 = row.get(1)?;
                    Ok((day, n))
                })
                .or_query_error("Failed to query count_by_day")?;

            let mut out = Vec::new();
            for row in rows {
                let (day_str, n) = row.or_query_error("Failed to read count_by_day row")?;
                if let Ok(day) = chrono::NaiveDate::parse_from_str(&day_str, "%Y-%m-%d") {
                    out.push(crate::core::DailyResourceCount {
                        day,
                        count: n.max(0) as u64,
                    });
                }
            }
            Ok(out)
        })
        .await
    }

    async fn count_deltas_by_bucket(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        since: chrono::DateTime<chrono::Utc>,
        bucket_seconds: i64,
    ) -> StorageResult<Vec<crate::core::ResourceCountDelta>> {
        if bucket_seconds <= 0 {
            return Err(internal_error(
                "count_deltas_by_bucket: bucket_seconds must be positive".to_string(),
            ));
        }
        // Owned copies of the borrowed inputs: the aggregate below runs in a
        // blocking task (#959), whose closure must be `'static`.
        let tenant_id = tenant.tenant_id().as_str().to_string();
        let resource_type = resource_type.to_string();

        // Bound the scan by the raw `last_updated` column so the
        // `(tenant_id, last_updated)` history index prunes the range (wrapping the
        // column in `strftime(...)` would force a full scan). The bound is floored
        // to a bucket boundary, and formatted the same RFC3339 way the rows are
        // written; because it lands exactly on a whole second it carries no
        // fractional part, and any stored value in that same second sorts after it
        // (`.` = 0x2E > `+` = 0x2B), so no row in the first bucket is missed.
        let since_bound = crate::core::bucket_floor(since, bucket_seconds).to_rfc3339();

        // `strftime('%s', ...)` parses the stored RFC3339 UTC string to epoch
        // seconds; integer-dividing by the bucket width and multiplying back floors
        // each version to its epoch-aligned bucket start. The delta rule mirrors the
        // trait doc: creation `+1`, delete `-1`, plain update `0`.
        self.run_blocking(move |conn| {
            let mut stmt = conn
                .prepare(COUNT_DELTAS_BY_BUCKET_SQL)
                .or_query_error("Failed to prepare count_deltas_by_bucket")?;

            let rows = stmt
                .query_map(
                    params![tenant_id, resource_type, since_bound, bucket_seconds],
                    |row| {
                        let bucket: i64 = row.get(0)?;
                        let delta: i64 = row.get(1)?;
                        Ok((bucket, delta))
                    },
                )
                .or_query_error("Failed to query count_deltas_by_bucket")?;

            let mut out = Vec::new();
            for row in rows {
                let (bucket, delta) =
                    row.or_query_error("Failed to read count_deltas_by_bucket row")?;
                if let Some(bucket_start) = chrono::DateTime::from_timestamp(bucket, 0) {
                    out.push(crate::core::ResourceCountDelta {
                        bucket_start,
                        delta,
                    });
                }
            }
            Ok(out)
        })
        .await
    }

    async fn count_deltas_by_type_and_bucket(
        &self,
        tenant: &TenantContext,
        resource_types: &[&str],
        since: chrono::DateTime<chrono::Utc>,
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
        // Owned copies of the borrowed inputs: the aggregate below runs in a
        // blocking task (#959), whose closure must be `'static`.
        let tenant_id = tenant.tenant_id().as_str().to_string();
        let mut resource_types: Vec<String> =
            resource_types.iter().map(|rt| (*rt).to_string()).collect();
        resource_types.sort();
        resource_types.dedup();

        // One scan for every requested type (#1078), bounded exactly like
        // `count_deltas_by_bucket`: the raw `last_updated` column against a
        // bucket-floored RFC3339 bound, so the `(tenant_id, last_updated)`
        // history index prunes the range, and the same strftime bucketing and
        // delta rule. The type list only filters that range and splits the
        // grouping, so each type's rows equal its per-type call's.
        let since_bound = crate::core::bucket_floor(since, bucket_seconds).to_rfc3339();

        self.run_blocking(move |conn| {
            let sql = count_deltas_by_type_and_bucket_sql(resource_types.len());
            let mut stmt = conn
                .prepare(&sql)
                .or_query_error("Failed to prepare count_deltas_by_type_and_bucket")?;

            let mut bound: Vec<&dyn ToSql> = vec![&tenant_id, &since_bound, &bucket_seconds];
            bound.extend(resource_types.iter().map(|rt| rt as &dyn ToSql));
            let rows = stmt
                .query_map(bound.as_slice(), |row| {
                    let resource_type: String = row.get(0)?;
                    let bucket: i64 = row.get(1)?;
                    let delta: i64 = row.get(2)?;
                    Ok((resource_type, bucket, delta))
                })
                .or_query_error("Failed to query count_deltas_by_type_and_bucket")?;

            let mut out = Vec::new();
            for row in rows {
                let (resource_type, bucket, delta) =
                    row.or_query_error("Failed to read count_deltas_by_type_and_bucket row")?;
                if let Some(bucket_start) = chrono::DateTime::from_timestamp(bucket, 0) {
                    out.push((
                        resource_type,
                        crate::core::ResourceCountDelta {
                            bucket_start,
                            delta,
                        },
                    ));
                }
            }
            Ok(out)
        })
        .await
    }

    async fn activity_histogram(
        &self,
        tenant: &TenantContext,
        since: chrono::DateTime<chrono::Utc>,
    ) -> StorageResult<Vec<crate::core::ActivityCell>> {
        // Owned copy of the borrowed tenant id: the aggregate below runs in a
        // blocking task (#959), whose closure must be `'static`.
        let tenant_id = tenant.tenant_id().as_str().to_string();
        // Start-of-day bound for `since` in the stored RFC3339 UTC format; see
        // `count_by_day` for why a raw-column `last_updated >= ?` range is both
        // sargable (uses the `(tenant_id, last_updated)` history index) and selects
        // exactly the same rows the old `substr(last_updated, 1, 10) >= day` filter did.
        let since_bound = since
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .expect("00:00:00 is always a valid time")
            .and_utc()
            .to_rfc3339();

        // `strftime` parses the stored RFC3339 UTC string and yields UTC weekday
        // (`%w`: 0=Sunday..6=Saturday) and hour (`%H`: 00..23).
        self.run_blocking(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT CAST(strftime('%w', last_updated) AS INTEGER) AS wd, \
                            CAST(strftime('%H', last_updated) AS INTEGER) AS hr, \
                            COUNT(*) AS n \
                     FROM resource_history \
                     WHERE tenant_id = ?1 AND last_updated >= ?2 \
                     GROUP BY wd, hr",
                )
                .or_query_error("Failed to prepare activity_histogram")?;

            let rows = stmt
                .query_map(params![tenant_id, since_bound], |row| {
                    let wd: i64 = row.get(0)?;
                    let hr: i64 = row.get(1)?;
                    let n: i64 = row.get(2)?;
                    Ok((wd, hr, n))
                })
                .or_query_error("Failed to query activity_histogram")?;

            let mut out = Vec::new();
            for row in rows {
                let (wd, hr, n) = row.or_query_error("Failed to read activity row")?;
                out.push(crate::core::ActivityCell {
                    weekday: wd.clamp(0, 6) as u8,
                    hour: hr.clamp(0, 23) as u8,
                    count: n.max(0) as u64,
                });
            }
            Ok(out)
        })
        .await
    }

    async fn count_all_types(&self, tenant: &TenantContext) -> StorageResult<Vec<(String, u64)>> {
        // This is the dashboard's single most expensive query — a grouped
        // aggregate over every live row of `resources` — so it runs on a
        // blocking thread instead of stalling a tokio worker for its full
        // duration (#959). The owned `tenant_id` is what makes the closure
        // `'static`.
        let tenant_id = tenant.tenant_id().as_str().to_string();
        self.run_blocking(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT resource_type, COUNT(*) FROM resources \
                     WHERE tenant_id = ?1 AND is_deleted = 0 \
                     GROUP BY resource_type",
                )
                .or_query_error("Failed to prepare count_all_types")?;
            let rows = stmt
                .query_map(params![tenant_id], |row| {
                    let rt: String = row.get(0)?;
                    let n: i64 = row.get(1)?;
                    Ok((rt, n.max(0) as u64))
                })
                .or_query_error("Failed to query count_all_types")?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.or_query_error("count_all_types row")?);
            }
            Ok(out)
        })
        .await
    }

    async fn count_by_types(
        &self,
        tenant: &TenantContext,
        resource_types: &[&str],
    ) -> StorageResult<Vec<(String, u64)>> {
        // An empty `IN ()` is invalid SQL; nothing to count.
        if resource_types.is_empty() {
            return Ok(Vec::new());
        }
        // Bind tenant_id as ?1 and each requested type as ?2, ?3, ...; the type
        // names are bound as parameters, never interpolated into the SQL text.
        // Building the statement text needs no connection, so it stays out here
        // and only the query itself moves onto the blocking thread (#959).
        let placeholders = (0..resource_types.len())
            .map(|i| format!("?{}", i + 2))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT resource_type, COUNT(*) FROM resources \
             WHERE tenant_id = ?1 AND is_deleted = 0 AND resource_type IN ({}) \
             GROUP BY resource_type",
            placeholders
        );

        // Positional bind values matching the `?1..?n` order above: tenant first,
        // then the requested types. Owned `String`s rather than borrowed `&str`,
        // because the blocking closure has to be `'static` and cannot hold onto
        // `tenant` or the caller's `resource_types` slice.
        let mut binds: Vec<String> = Vec::with_capacity(resource_types.len() + 1);
        binds.push(tenant.tenant_id().as_str().to_string());
        binds.extend(resource_types.iter().map(|rt| rt.to_string()));

        self.run_blocking(move |conn| {
            let mut stmt = conn
                .prepare(&sql)
                .or_query_error("Failed to prepare count_by_types")?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(binds), |row| {
                    let rt: String = row.get(0)?;
                    let n: i64 = row.get(1)?;
                    Ok((rt, n.max(0) as u64))
                })
                .or_query_error("Failed to query count_by_types")?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.or_query_error("count_by_types row")?);
            }
            Ok(out)
        })
        .await
    }

    async fn count_by_tenant(&self) -> StorageResult<Vec<(String, u64)>> {
        // Cross-tenant admin aggregate (see trait docs): no tenant filter. It
        // scans every tenant's rows, so both the pool acquire and the query run
        // on a blocking thread, as `count_all_types` does (#959, #1827). A
        // caller that stops waiting stops the scan, see `run_blocking`. A
        // shared-cache lock conflict is retried, see
        // `TENANT_ADMIN_LOCK_RETRY_BUDGET`.
        retry_bookkeeping_read_on_busy_async(
            self,
            "count_by_tenant",
            TENANT_ADMIN_LOCK_RETRY_BUDGET,
            || {
                |conn: &rusqlite::Connection| {
                    let mut stmt = conn
                        .prepare(
                            "SELECT tenant_id, COUNT(*) FROM resources \
                     WHERE is_deleted = 0 GROUP BY tenant_id",
                        )
                        .or_query_error("Failed to prepare count_by_tenant")?;
                    let rows = stmt
                        .query_map([], |row| {
                            let tid: String = row.get(0)?;
                            let n: i64 = row.get(1)?;
                            Ok((tid, n.max(0) as u64))
                        })
                        .or_query_error("Failed to query count_by_tenant")?;
                    let mut out = Vec::new();
                    for row in rows {
                        out.push(row.or_query_error("count_by_tenant row")?);
                    }
                    Ok(out)
                }
            },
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
        // `EXISTS` stops at the first live row of `idx_resources_live_type
        // (tenant_id, is_deleted, resource_type)` — one index probe, not the
        // cross-tenant `GROUP BY` of `count_by_tenant` (#1912). Off the async
        // worker like `count`, connection acquisition included.
        let tenant_id = tenant.tenant_id().as_str().to_string();
        self.run_blocking(move |conn| {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM resources WHERE tenant_id = ?1 AND is_deleted = 0)",
                params![tenant_id],
                |row| row.get::<_, bool>(0),
            )
            .or_query_error("Failed to probe tenant resources")
        })
        .await
    }

    fn supports_type_counts(&self) -> bool {
        true
    }

    async fn latest_write_marker(
        &self,
        tenant: &TenantContext,
        recent_since: Option<chrono::DateTime<Utc>>,
    ) -> StorageResult<Option<crate::core::WriteMarker>> {
        self.latest_write_marker_capped(tenant, recent_since, WRITE_MARKER_RECENT_CAP)
            .await
    }

    fn supports_tenant_registry(&self) -> bool {
        true
    }

    async fn list_tenants(&self) -> StorageResult<Vec<crate::core::TenantRecord>> {
        // The registry query itself is cheap, but acquiring a connection is
        // not when the pool is exhausted: r2d2 parks the calling thread for up
        // to the acquire timeout. Doing that on a blocking thread keeps the
        // runtime free for everything else meanwhile (#1827). Errors are
        // classified so a shared-cache lock conflict reaches the retry, see
        // `TENANT_ADMIN_LOCK_RETRY_BUDGET`.
        retry_bookkeeping_read_on_busy_async(
            self,
            "list_tenants",
            TENANT_ADMIN_LOCK_RETRY_BUDGET,
            || {
                |conn: &rusqlite::Connection| {
                    let mut stmt = conn
                        .prepare(
                            "SELECT id, display_name, created_at FROM tenants \
                             ORDER BY created_at ASC, id ASC",
                        )
                        .or_query_error("prepare list_tenants")?;
                    let rows = stmt
                        .query_map([], |row| {
                            Ok(crate::core::TenantRecord {
                                id: row.get(0)?,
                                display_name: row.get(1)?,
                                created_at: row.get(2)?,
                            })
                        })
                        .or_query_error("query list_tenants")?;
                    let mut out = Vec::new();
                    for row in rows {
                        out.push(row.or_query_error("list_tenants row")?);
                    }
                    Ok(out)
                }
            },
        )
        .await
    }

    async fn get_tenant(&self, id: &str) -> StorageResult<Option<crate::core::TenantRecord>> {
        let id = id.to_string();
        self.run_read(move |conn| {
            let id = id.as_str();
            let mut stmt = conn
                .prepare("SELECT id, display_name, created_at FROM tenants WHERE id = ?1")
                .map_err(|e| internal_error(format!("prepare get_tenant: {e}")))?;
            let mut rows = stmt
                .query_map(params![id], |row| {
                    Ok(crate::core::TenantRecord {
                        id: row.get(0)?,
                        display_name: row.get(1)?,
                        created_at: row.get(2)?,
                    })
                })
                .map_err(|e| internal_error(format!("query get_tenant: {e}")))?;
            match rows.next() {
                Some(row) => {
                    Ok(Some(row.map_err(|e| {
                        internal_error(format!("get_tenant row: {e}"))
                    })?))
                }
                None => Ok(None),
            }
        })
        .await
    }

    async fn register_tenant(
        &self,
        id: &str,
        display_name: Option<&str>,
    ) -> StorageResult<crate::core::TenantRecord> {
        // Backstop for the canonical tenant-id contract (issue #385). SQLite
        // keys tenants by an exact-match `tenant_id` column, so it has no
        // collision of its own to defend against — this guards the *registry*
        // from minting an id the other backends could not keep distinct, and
        // keeps the precondition uniform across every implementation.
        self.ensure_canonical_tenant_id(id)?;
        // One `INSERT ... RETURNING` statement rather than an INSERT and a
        // read-back, so a retried attempt (see
        // `TENANT_ADMIN_LOCK_RETRY_BUDGET`) is either the whole registration
        // or none of it, never a second INSERT after a first one landed.
        //
        // Plain INSERT so a duplicate id surfaces as a constraint error; the
        // admin handler pre-checks existence and returns 409, so reaching here
        // with a duplicate is a race and a 500 is acceptable.
        let id = id.to_owned();
        let display_name = display_name.map(str::to_owned);
        retry_bookkeeping_on_busy_async(
            self,
            "register_tenant",
            TENANT_ADMIN_LOCK_RETRY_BUDGET,
            || {
                let id = id.clone();
                let display_name = display_name.clone();
                move |conn: &rusqlite::Connection| {
                    conn.query_row(
                        "INSERT INTO tenants (id, display_name, created_at) \
                         VALUES (?1, ?2, strftime('%Y-%m-%dT%H:%M:%SZ','now')) \
                         RETURNING id, display_name, created_at",
                        params![id, display_name],
                        |row| {
                            Ok(crate::core::TenantRecord {
                                id: row.get(0)?,
                                display_name: row.get(1)?,
                                created_at: row.get(2)?,
                            })
                        },
                    )
                    .or_query_error("register_tenant")
                }
            },
        )
        .await
    }

    async fn deregister_tenant(&self, id: &str) -> StorageResult<bool> {
        crate::tenant::ensure_mutable_tenant(id)?;
        // Retried on a shared-cache lock conflict, see
        // `TENANT_ADMIN_LOCK_RETRY_BUDGET`: an inventory refresh reading the
        // registry on another connection used to fail this DELETE outright.
        let id = id.to_owned();
        let changed = retry_bookkeeping_on_busy_async(
            self,
            "deregister_tenant",
            TENANT_ADMIN_LOCK_RETRY_BUDGET,
            || {
                let id = id.clone();
                move |conn: &rusqlite::Connection| {
                    conn.execute("DELETE FROM tenants WHERE id = ?1", params![id])
                        .or_query_error("deregister_tenant")
                }
            },
        )
        .await?;
        Ok(changed > 0)
    }

    async fn purge_tenant_data(&self, id: &str) -> StorageResult<u64> {
        crate::tenant::ensure_mutable_tenant(id)?;
        // Each attempt is one transaction, rolled back when it fails, so a
        // retry on a shared-cache lock conflict (see
        // `TENANT_ADMIN_LOCK_RETRY_BUDGET`) replays the whole purge.
        let id = id.to_owned();
        let has_wal = self.wal_path().is_some();
        let truncate_owed = self.purge_truncate_owed().clone();
        retry_bookkeeping_on_busy_async(
            self,
            "purge_tenant_data",
            TENANT_ADMIN_LOCK_RETRY_BUDGET,
            || {
                let id = id.clone();
                let truncate_owed = truncate_owed.clone();
                move |conn: &rusqlite::Connection| {
                    let id = id.as_str();
                    let _secure_delete = super::wal::SecureDeleteGuard::enable(conn)
                        .or_query_error("purge secure delete")?;
                    // IMMEDIATE, not the DEFERRED default: this transaction reads (the count
                    // below) before it writes. Under WAL a deferred transaction takes a read
                    // snapshot on that first read and then fails the read-to-write upgrade
                    // with SQLITE_BUSY_SNAPSHOT if another connection committed in between —
                    // and the busy handler is *not* invoked for that code, so the configured
                    // busy_timeout does not cover it. Taking the write lock up front does.
                    let tx = rusqlite::Transaction::new_unchecked(
                        conn,
                        rusqlite::TransactionBehavior::Immediate,
                    )
                    .or_query_error("purge begin")?;
                    let fts_secure_delete = enable_fts_secure_delete(&tx)?;
                    // Count current-version rows first so we can report what was removed.
                    let removed: i64 = tx
                        .query_row(
                            "SELECT COUNT(*) FROM resources WHERE tenant_id = ?1",
                            params![id],
                            |row| row.get(0),
                        )
                        .or_query_error("purge count")?;
                    // search_index has ON DELETE CASCADE from resources, but delete it
                    // explicitly too in case foreign keys are not enforced on this handle.
                    // (That explicit delete is also what fires the `search_index_fts`
                    // triggers, though a cascade fires them too.)
                    for sql in [
                        "DELETE FROM search_index WHERE tenant_id = ?1",
                        "DELETE FROM search_index_dirty WHERE tenant_id = ?1",
                        "DELETE FROM search_reindex_checkpoints WHERE tenant_id = ?1",
                        "DELETE FROM resource_history WHERE tenant_id = ?1",
                        "DELETE FROM resources WHERE tenant_id = ?1",
                    ] {
                        tx.execute(sql, params![id])
                            .or_query_error("purge delete")?;
                    }
                    // `resource_fts` is an FTS5 *virtual* table: it can carry no foreign key,
                    // so the cascade above never reaches it and it must be deleted explicitly
                    // (issue #386). Left behind, the purged resource's narrative and its
                    // entire serialized body stay in the database, and are resurrected as a
                    // match oracle the moment a resource reuses the same logical id.
                    //
                    // Deliberately NOT gated on `is_search_offloaded()`: that flag is a
                    // write-path optimisation ("don't maintain an index nobody reads"),
                    // whereas this is an erasure guarantee. A deployment that indexed
                    // locally and later moved search to Elasticsearch still has rows here,
                    // and a purge is precisely when they must go.
                    purge_fts_rows(
                        &tx,
                        "DELETE FROM resource_fts WHERE tenant_id = ?1",
                        params![id],
                    )?;
                    // The rowid mapping (#967) is a plain table, so it neither cascades
                    // nor is reached by the FTS delete above.
                    tx.execute(
                        "DELETE FROM resource_fts_map WHERE tenant_id = ?1",
                        params![id],
                    )
                    .or_query_error("purge FTS mapping")?;
                    // SQL-on-FHIR terminology relations (#1824): plain tables named
                    // by registry id, so neither the cascade nor a tenant_id
                    // filter on resources reaches them.
                    super::sof_terminology::purge_tenant_in_txn(&tx, id)?;
                    // The recorded authority of the tenant's Subscription
                    // writers (#3021).
                    super::subscription_authority::purge_tenant_in_txn(&tx, id)?;
                    // Per-user settings are keyed by user, not tenant, so they are not swept
                    // by the deletes above — but a client stores PHI-derived query strings in
                    // them, which belong to this tenant (issue #313). Same transaction: this
                    // connection already holds the write lock, and a second one would
                    // deadlock against it.
                    // Provider-side Bulk Submit submissions are tenant-keyed rows (#772).
                    tx.execute(
                        "DELETE FROM bulk_provider_submissions WHERE tenant_id = ?1",
                        params![id],
                    )
                    .or_query_error("purge provider submissions")?;
                    // Bulk Data Submit consumer state, export jobs and the secondary
                    // sync-failure ledger are tenant-keyed too (#2279). The change log
                    // holds the full pre-update body of every ingested resource, so it
                    // must not outlive the purge.
                    purge_tenant_bulk_state(&tx, id)?;
                    let settings = SqliteBackend::purge_tenant_settings_in_txn(&tx, id)?;
                    restore_fts_secure_delete(&tx, &fts_secure_delete)?;
                    tx.commit().or_query_error("purge commit")?;
                    if has_wal {
                        super::wal::checkpoint_after_purge(conn, id, &truncate_owed);
                    }
                    if settings > 0 {
                        tracing::info!(
                            tenant = %id,
                            documents = settings,
                            "purged tenant-scoped content from user settings documents"
                        );
                    }
                    Ok(removed.max(0) as u64)
                }
            },
        )
        .await
    }
}

impl SqliteBackend {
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
        let resource_type = current.resource_type();
        tenant.check_permission(Operation::Update, resource_type)?;

        let tenant_id = tenant.tenant_id().as_str();
        let id = current.id();

        // The expected version is `current`'s, and the UPDATE below only matches
        // a row that still carries it — so the new version follows from what the
        // caller already read.
        let expected_version = current.version_id();
        let new_version: u64 = expected_version.parse().unwrap_or(0) + 1;
        let new_version_str = new_version.to_string();

        // Ensure the resource has correct type and id
        let mut resource = resource;
        if let Some(obj) = resource.as_object_mut() {
            obj.insert(
                "resourceType".to_string(),
                Value::String(resource_type.to_string()),
            );
            obj.insert("id".to_string(), Value::String(id.to_string()));
        }
        debug_assert!(
            !resource.is_object() || resource.get("id").and_then(Value::as_str) == Some(id),
            "resources.data.id must match resources.id on sqlite update"
        );

        // Serialize the resource data
        let data = serde_json::to_vec(&resource)
            .map_err(|e| serialization_error(format!("Failed to serialize resource: {}", e)))?;

        // Extract the search values before taking a connection or the write
        // lock: it is pure CPU, and SQLite has one writer.
        let (resource, prepared) = self
            .prepare_index_for_write(tenant_id, resource_type, id, resource)
            .await?;
        let mut conn = self.get_connection()?;

        let now = Utc::now();
        let last_updated = now.to_rfc3339();
        let fhir_version_str = current.fhir_version().as_mime_param();

        // Compare-and-swap, history row and search index in ONE transaction.
        //
        // This used to be a `SELECT version_id`, a comparison in Rust, and then
        // an `UPDATE` with no version in its `WHERE`, each statement
        // auto-committed on a pooled connection. Two writers holding the same
        // version on two connections both passed the comparison; the second
        // `UPDATE` then overwrote the first and committed, and only its history
        // `INSERT` failed — on `PRIMARY KEY (…, version_id)` — so that writer got
        // a 500 while its content was already the current row, under a version
        // whose history entry holds the *winner's* content (#1404).
        //
        // The version now rides in the `UPDATE`'s predicate, so the comparison
        // and the write are one statement; and everything that follows shares
        // its transaction, so a writer that loses leaves nothing behind.
        // IMMEDIATE takes the write lock up front, where the busy handler
        // applies (see `purge_tenant_data`).
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| internal_error(format!("Failed to begin update: {}", e)))?;

        let updated = tx
            .execute(
                "UPDATE resources SET version_id = ?1, data = ?2, last_updated = ?3
                 WHERE tenant_id = ?4 AND resource_type = ?5 AND id = ?6
                   AND version_id = ?7 AND is_deleted = 0",
                params![
                    new_version_str,
                    data,
                    last_updated,
                    tenant_id,
                    resource_type,
                    id,
                    expected_version
                ],
            )
            .map_err(|e| internal_error(format!("Failed to update resource: {}", e)))?;

        if updated == 0 {
            // Matched nothing; which of the two reasons it was costs a query,
            // but only on the path that is already failing.
            let actual: Result<String, _> = tx.query_row(
                "SELECT version_id FROM resources
                 WHERE tenant_id = ?1 AND resource_type = ?2 AND id = ?3 AND is_deleted = 0",
                params![tenant_id, resource_type, id],
                |row| row.get(0),
            );
            return match actual {
                Ok(actual_version) => Err(StorageError::Concurrency(
                    ConcurrencyError::VersionConflict {
                        resource_type: resource_type.to_string(),
                        id: id.to_string(),
                        expected_version: expected_version.to_string(),
                        actual_version,
                    },
                )),
                Err(rusqlite::Error::QueryReturnedNoRows) => {
                    Err(StorageError::Resource(ResourceError::NotFound {
                        resource_type: resource_type.to_string(),
                        id: id.to_string(),
                    }))
                }
                Err(e) => Err(internal_error(format!(
                    "Failed to get current version: {}",
                    e
                ))),
            };
        }

        // Insert into history (preserve the original FHIR version)
        tx.execute(
            "INSERT INTO resource_history (tenant_id, resource_type, id, version_id, data, last_updated, is_deleted, fhir_version)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7)",
            params![tenant_id, resource_type, id, new_version_str, data, last_updated, fhir_version_str],
        )
        .map_err(|e| internal_error(format!("Failed to insert history: {}", e)))?;

        // Re-index the resource (delete old entries, add new)
        if let Some(prepared) = prepared {
            self.delete_search_index(&tx, tenant_id, resource_type, id)?;
            self.write_prepared_index(&tx, tenant_id, resource_type, id, &resource, prepared)?;
        } else {
            mark_search_index_dirty_offloaded_sqlite(&tx, tenant_id, resource_type)?;
        }
        if resource_type == "SearchParameter" {
            mark_search_parameter_dirty_sqlite(&tx, tenant_id, &[current.content(), &resource])?;
        }

        tx.commit()
            .map_err(|e| internal_error(format!("Failed to commit update: {}", e)))?;

        // A SearchParameter write invalidates this tenant's cached registry.
        if resource_type == "SearchParameter" {
            self.tenant_registries().invalidate(tenant_id);
        }

        Ok(StoredResource::from_storage(
            resource_type,
            id,
            new_version_str,
            tenant.tenant_id().clone(),
            resource,
            now,
            now,
            None,
            current.fhir_version(),
        ))
    }
}

// Search Index Helpers
impl SqliteBackend {
    /// Soft-deletes a resource, optionally only at `expected_version`
    /// ([`ResourceStorage::delete`] / [`ResourceStorage::delete_versioned`]).
    ///
    /// The read of the current row, the tombstone `UPDATE`, the deletion history
    /// row and the search-index cleanup share one `IMMEDIATE` transaction. They
    /// used to be auto-committed statements: a failure after the `UPDATE` left a
    /// tombstone with no history entry, and a writer landing between the read
    /// and the `UPDATE` turned a plain delete into a spurious `NotFound`. Inside
    /// the write lock neither can happen, and `expected_version` is compared
    /// against the very row the `UPDATE` then tombstones — the comparison and
    /// the delete cannot be separated (#1404).
    fn soft_delete(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        expected_version: Option<&str>,
    ) -> StorageResult<()> {
        tenant.check_permission(Operation::Delete, resource_type)?;

        let mut conn = self.get_connection()?;
        let tenant_id = tenant.tenant_id().as_str();

        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| internal_error(format!("Failed to begin delete: {}", e)))?;

        // Check if resource exists and get its fhir_version
        let result: Result<(String, Vec<u8>, String), _> = tx.query_row(
            "SELECT version_id, data, fhir_version FROM resources
             WHERE tenant_id = ?1 AND resource_type = ?2 AND id = ?3 AND is_deleted = 0",
            params![tenant_id, resource_type, id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        );

        let (current_version, data, fhir_version_str) = match result {
            Ok(v) => v,
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                return Err(StorageError::Resource(ResourceError::NotFound {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                }));
            }
            Err(e) => {
                return Err(internal_error(format!("Failed to check resource: {}", e)));
            }
        };

        if let Some(expected) = expected_version
            && expected != current_version
        {
            return Err(StorageError::Concurrency(
                ConcurrencyError::VersionConflict {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                    expected_version: expected.to_string(),
                    actual_version: current_version,
                },
            ));
        }

        let now = Utc::now();
        let deleted_at = now.to_rfc3339();

        // Calculate new version for the deletion record
        let new_version: u64 = current_version.parse().unwrap_or(0) + 1;
        let new_version_str = new_version.to_string();

        // Soft delete the resource. The `version_id`/`is_deleted` predicates
        // keep the statement a compare-and-swap in its own right: the write
        // lock already guarantees the row is the one read above, and the
        // predicate is what would say so if that ever stopped being true.
        let updated = tx
            .execute(
                "UPDATE resources SET is_deleted = 1, deleted_at = ?1, version_id = ?2, last_updated = ?1
                 WHERE tenant_id = ?3 AND resource_type = ?4 AND id = ?5
                   AND version_id = ?6 AND is_deleted = 0",
                params![
                    deleted_at,
                    new_version_str,
                    tenant_id,
                    resource_type,
                    id,
                    current_version
                ],
            )
            .map_err(|e| internal_error(format!("Failed to delete resource: {}", e)))?;

        if updated == 0 {
            return Err(StorageError::Resource(ResourceError::NotFound {
                resource_type: resource_type.to_string(),
                id: id.to_string(),
            }));
        }

        // Insert deletion record into history (preserve fhir_version)
        tx.execute(
            "INSERT INTO resource_history (tenant_id, resource_type, id, version_id, data, last_updated, is_deleted, fhir_version)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7)",
            params![tenant_id, resource_type, id, new_version_str, data, deleted_at, fhir_version_str],
        )
        .map_err(|e| internal_error(format!("Failed to insert deletion history: {}", e)))?;

        // Delete search index entries (skip when search is offloaded). Keyed on
        // resource_key. The tenant_id/resource_type prefix is required for the
        // delete to seek idx_search_composite instead of full-scanning
        // search_index (see delete_search_index, #1197); the soft-delete keeps
        // the resources row, so the subquery resolves.
        if !self.is_search_offloaded() {
            tx.execute(
                "DELETE FROM search_index
                  WHERE tenant_id = ?1 AND resource_type = ?2
                    AND resource_key = (
                     SELECT rowid FROM resources
                      WHERE tenant_id = ?1 AND resource_type = ?2 AND id = ?3
                 )",
                params![tenant_id, resource_type, id],
            )
            .map_err(|e| internal_error(format!("Failed to delete search index: {}", e)))?;
        }
        if resource_type == "SearchParameter" {
            match serde_json::from_slice::<Value>(&data) {
                Ok(sp_val) => mark_search_parameter_dirty_sqlite(&tx, tenant_id, &[&sp_val])?,
                Err(_) => mark_search_index_dirty_sqlite(&tx, tenant_id, "*", None)?,
            }
        }

        tx.commit()
            .map_err(|e| internal_error(format!("Failed to commit delete: {}", e)))?;

        // A SearchParameter delete invalidates this tenant's cached registry.
        if resource_type == "SearchParameter" {
            self.tenant_registries().invalidate(tenant_id);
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
    /// Returns `NotFound` if no deleted row is present — the caller has already
    /// established one exists, so that only happens under a concurrent write,
    /// and `create_or_update` retries it from a fresh read.
    ///
    /// The tombstone read, the `UPDATE`, the history row and the search index
    /// share one `IMMEDIATE` transaction. They used to be auto-committed
    /// statements on a pooled connection: two PUTs onto the same tombstone both
    /// read version N, the second `UPDATE` overwrote the first, and the second
    /// history `INSERT` hit `PRIMARY KEY (…, version_id)` — a 500, with the live
    /// row and history version N+1 holding different bodies (#2111). Under the
    /// write lock the read is of the row the `UPDATE` then restores, so a racer
    /// that loses finds no tombstone and leaves nothing behind.
    async fn restore_deleted(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        resource: Value,
    ) -> StorageResult<StoredResource> {
        tenant.check_permission(Operation::Update, resource_type)?;

        let tenant_id = tenant.tenant_id().as_str();

        // Ensure the resource has correct type and id
        let mut resource = resource;
        if let Some(obj) = resource.as_object_mut() {
            obj.insert(
                "resourceType".to_string(),
                Value::String(resource_type.to_string()),
            );
            obj.insert("id".to_string(), Value::String(id.to_string()));
        }
        debug_assert!(
            !resource.is_object() || resource.get("id").and_then(Value::as_str) == Some(id),
            "resources.data.id must match resources.id on sqlite restore_deleted"
        );

        let data = serde_json::to_vec(&resource)
            .map_err(|e| serialization_error(format!("Failed to serialize resource: {}", e)))?;

        // Extract the search values before taking a connection or the write
        // lock: it is pure CPU, and SQLite has one writer.
        let (resource, prepared) = self
            .prepare_index_for_write(tenant_id, resource_type, id, resource)
            .await?;
        let mut conn = self.get_connection()?;

        // One IMMEDIATE transaction, as update and delete: the restored row,
        // its history entry and its rebuilt search index land together or not
        // at all.
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| internal_error(format!("Failed to begin restore: {}", e)))?;

        let row: Result<(String, String), _> = tx.query_row(
            "SELECT version_id, fhir_version FROM resources
             WHERE tenant_id = ?1 AND resource_type = ?2 AND id = ?3 AND is_deleted = 1",
            params![tenant_id, resource_type, id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        );

        let (deleted_version, fhir_version_str) = match row {
            Ok(v) => v,
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                return Err(StorageError::Resource(ResourceError::NotFound {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                }));
            }
            Err(e) => {
                return Err(internal_error(format!(
                    "Failed to read deleted resource: {}",
                    e
                )));
            }
        };

        let new_version: u64 = deleted_version.parse().unwrap_or(0) + 1;
        let new_version_str = new_version.to_string();

        let now = Utc::now();
        let last_updated = now.to_rfc3339();

        tx.execute(
            "UPDATE resources
             SET version_id = ?1, data = ?2, last_updated = ?3, is_deleted = 0, deleted_at = NULL
             WHERE tenant_id = ?4 AND resource_type = ?5 AND id = ?6",
            params![
                new_version_str,
                data,
                last_updated,
                tenant_id,
                resource_type,
                id
            ],
        )
        .map_err(|e| internal_error(format!("Failed to restore resource: {}", e)))?;

        tx.execute(
            "INSERT INTO resource_history (tenant_id, resource_type, id, version_id, data, last_updated, is_deleted, fhir_version)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7)",
            params![tenant_id, resource_type, id, new_version_str, data, last_updated, fhir_version_str],
        )
        .map_err(|e| internal_error(format!("Failed to insert restore history: {}", e)))?;

        // The delete dropped the search index entries; rebuild them for the
        // resource that is live again.
        if let Some(prepared) = prepared {
            self.delete_search_index(&tx, tenant_id, resource_type, id)?;
            self.write_prepared_index(&tx, tenant_id, resource_type, id, &resource, prepared)?;
        } else {
            mark_search_index_dirty_offloaded_sqlite(&tx, tenant_id, resource_type)?;
        }
        if resource_type == "SearchParameter" {
            mark_search_parameter_dirty_sqlite(&tx, tenant_id, &[&resource])?;
        }

        tx.commit()
            .map_err(|e| internal_error(format!("Failed to commit restore: {}", e)))?;

        // A restored overlay-affecting SearchParameter re-enters this tenant's
        // overlay.
        if resource_type == "SearchParameter"
            && self.tenant_registries().create_affects_overlay(&resource)
        {
            self.tenant_registries().invalidate(tenant_id);
        }

        let fhir_version = FhirVersion::from_storage(&fhir_version_str)
            .unwrap_or_else(helios_fhir::FhirVersion::default_enabled);

        Ok(StoredResource::from_storage(
            resource_type,
            id,
            new_version_str,
            tenant.tenant_id().clone(),
            resource,
            now,
            now,
            None,
            fhir_version,
        ))
    }

    /// Index a resource for search.
    ///
    /// Extracts the resource's search values with the tenant's registry-driven
    /// extractor and writes them, falling back to the hardcoded `_id` /
    /// `_lastUpdated` pair if extraction fails. The two halves are
    /// [`Self::prepare_index`] (pure CPU, no connection) and
    /// [`Self::write_prepared_index`] (the statements); bulk paths prepare a
    /// whole batch in parallel and call the second half alone.
    pub(crate) fn index_resource(
        &self,
        conn: &rusqlite::Connection,
        tenant_id: &str,
        resource_type: &str,
        resource_id: &str,
        resource: &Value,
    ) -> StorageResult<()> {
        // When search is offloaded to a secondary backend, skip local indexing
        if self.is_search_offloaded() {
            mark_search_index_dirty_offloaded_sqlite(conn, tenant_id, resource_type)?;
            return Ok(());
        }
        let prepared = self.prepare_index(tenant_id, resource_type, resource_id, resource);
        self.write_prepared_index(
            conn,
            tenant_id,
            resource_type,
            resource_id,
            resource,
            prepared,
        )
        .map(|_| ())
    }

    /// [`Self::prepare_index`] for one write, run on the blocking pool so the
    /// calling task yields while the FHIRPath extraction runs: a slow
    /// SearchParameter then holds a blocking thread, not a runtime worker, and
    /// a request timeout or a disconnect can drop the write while it waits.
    /// The extraction itself is not interrupted; it ends on its own, bounded
    /// by the extractor's time budget between parameters.
    ///
    /// Takes the resource and hands it back with its index, `None` when
    /// search is offloaded. Outside a Tokio runtime, and on the in-memory
    /// database, the extraction runs on the calling thread. The in-memory
    /// database uses a shared cache, which locks per table and fails a
    /// conflicting statement at once with `SQLITE_LOCKED_SHAREDCACHE` instead
    /// of waiting `busy_timeout`: yielding here would let another task's read
    /// start and overlap this write.
    async fn prepare_index_for_write(
        &self,
        tenant_id: &str,
        resource_type: &str,
        resource_id: &str,
        resource: Value,
    ) -> StorageResult<(Value, Option<PreparedIndex>)> {
        if self.is_search_offloaded() {
            return Ok((resource, None));
        }
        if self.is_memory() || tokio::runtime::Handle::try_current().is_err() {
            let prepared = self.prepare_index(tenant_id, resource_type, resource_id, &resource);
            return Ok((resource, Some(prepared)));
        }
        let backend = self.clone();
        let tenant_id = tenant_id.to_owned();
        let resource_type = resource_type.to_owned();
        let resource_id = resource_id.to_owned();
        tokio::task::spawn_blocking(move || {
            let prepared =
                backend.prepare_index(&tenant_id, &resource_type, &resource_id, &resource);
            (resource, Some(prepared))
        })
        .await
        .map_err(|e| internal_error(format!("Search index extraction did not complete: {}", e)))
    }

    /// The database-free half of indexing one resource: FHIRPath extraction,
    /// value normalisation, the bound parameters of every `search_index` row,
    /// and the full-text content. Holds no connection and takes no lock other
    /// than the registry's read lock, so a batch of these can be built on a
    /// thread pool while the single writer connection is busy with the
    /// previous batch (see [`Self::prepare_index_batch`]).
    pub(crate) fn prepare_index(
        &self,
        tenant_id: &str,
        resource_type: &str,
        resource_id: &str,
        resource: &Value,
    ) -> PreparedIndex {
        use super::search::fts::extract_searchable_content;
        use crate::search::converters::IndexValue;

        let _span = crate::perf::span(crate::perf::Phase::Extract);
        let extractor = self.tenant_extractor(tenant_id);
        let (rows, incomplete) = match extractor.extract_checked(resource, resource_type) {
            Ok((values, incomplete)) => {
                let marshal_span = crate::perf::span(crate::perf::Phase::IndexMarshal);
                // Composite groups missing a component can never match a
                // composite search (`GROUP BY … HAVING` needs every axis) and
                // were 6% of all rows on a Synthea load; PostgreSQL already
                // skips them.
                let values = crate::search::extractor::drop_incomplete_composites(values);
                let rows = values
                    .into_iter()
                    .map(|v| {
                        let normalized = match &v.value {
                            IndexValue::Date {
                                value: d,
                                precision,
                                end,
                            } => {
                                let mut n = v.clone();
                                n.value = IndexValue::Date {
                                    value: Self::normalize_date_for_sqlite(d),
                                    precision: *precision,
                                    end: end.clone(),
                                };
                                n
                            }
                            _ => v,
                        };
                        // `resource_key` is patched in by `write_prepared_index`
                        // (this half is connection-free); pass a placeholder.
                        SqliteSearchIndexWriter::to_sql_params(
                            tenant_id,
                            resource_type,
                            resource_id,
                            0,
                            &normalized,
                        )
                    })
                    .collect();
                drop(marshal_span);
                (Ok(rows), incomplete)
            }
            Err(e) => (Err(e.to_string()), true),
        };

        // Contained resources, for `_contained` search: each value row is
        // flagged `is_contained = 1` and carries the contained resource's
        // type and local id, with `resource_type` / `resource_id` naming the
        // container.
        let mut contained_rows = Vec::new();
        for contained in extractor.extract_contained(resource) {
            for value in &contained.values {
                let normalized = match &value.value {
                    IndexValue::Date {
                        value: d,
                        precision,
                        end,
                    } => {
                        let mut n = value.clone();
                        n.value = IndexValue::Date {
                            value: Self::normalize_date_for_sqlite(d),
                            precision: *precision,
                            end: end.clone(),
                        };
                        Some(n)
                    }
                    _ => None,
                };
                let mut params = SqliteSearchIndexWriter::to_sql_params(
                    tenant_id,
                    resource_type,
                    resource_id,
                    0, // resource_key patched in by write_prepared_index
                    normalized.as_ref().unwrap_or(value),
                );
                params.push(SqlValue::Int(1));
                params.push(SqlValue::String(contained.contained_type.clone()));
                params.push(SqlValue::String(contained.local_id.clone()));
                contained_rows.push(params);
            }
        }

        let fts = {
            let content = extract_searchable_content(resource);
            (!content.is_empty()).then_some(content)
        };

        PreparedIndex {
            rows,
            contained_rows,
            fts,
            incomplete: incomplete
                || has_stringified_coding(resource, resource_type, self.config().fhir_version),
        }
    }

    /// [`Self::prepare_index`] for a whole batch, spread across a thread
    /// pool. Extraction is the largest CPU cost of indexing and is
    /// independent per resource; SQLite's single writer cannot be
    /// parallelised, but this can, and it moves the extraction off the
    /// writer's critical path entirely.
    ///
    /// Items are `(resource_type, resource_id, resource)`; the result is in
    /// input order. Small batches are prepared inline — the pool's
    /// scheduling overhead is not worth paying for a handful of resources.
    pub(crate) fn prepare_index_batch(
        &self,
        tenant_id: &str,
        items: &[(&str, &str, &Value)],
    ) -> Vec<PreparedIndex> {
        use rayon::prelude::*;

        let _span = crate::perf::span(crate::perf::Phase::PrepareBatch);
        if items.len() < PARALLEL_PREPARE_MIN_BATCH {
            return items
                .iter()
                .map(|(rt, id, res)| self.prepare_index(tenant_id, rt, id, res))
                .collect();
        }
        index_prepare_pool().install(|| {
            items
                .par_iter()
                .map(|(rt, id, res)| self.prepare_index(tenant_id, rt, id, res))
                .collect()
        })
    }

    /// The statement half of indexing one resource: `search_index` rows
    /// eight per INSERT, the contained rows, then the full-text row. Returns
    /// the number of `search_index` rows written. Runs the minimal `_id` /
    /// `_lastUpdated` fallback when extraction failed, as
    /// [`Self::index_resource`] always has.
    pub(crate) fn write_prepared_index(
        &self,
        conn: &rusqlite::Connection,
        tenant_id: &str,
        resource_type: &str,
        resource_id: &str,
        resource: &Value,
        prepared: PreparedIndex,
    ) -> StorageResult<usize> {
        let mut count = 0;
        // The connection-free prepare step left `resource_key` as a placeholder
        // (see RESOURCE_KEY_PARAM_IX); resolve the owning resource's rowid here,
        // where we hold the connection, and patch every row before binding. The
        // resource has already been written by the time indexing runs.
        let resource_key: i64 = conn
            .prepare_cached(
                "SELECT rowid FROM resources WHERE tenant_id = ?1 AND resource_type = ?2 AND id = ?3",
            )
            .and_then(|mut s| {
                s.query_row(
                    rusqlite::params![tenant_id, resource_type, resource_id],
                    |r| r.get(0),
                )
            })
            .map_err(|e| {
                internal_error(format!(
                    "resolve resource_key for {resource_type}/{resource_id}: {e}"
                ))
            })?;
        let mut prepared = prepared;
        if let Ok(rows) = prepared.rows.as_mut() {
            for row in rows.iter_mut() {
                row[SqliteSearchIndexWriter::RESOURCE_KEY_PARAM_IX] = SqlValue::Int(resource_key);
            }
        }
        for row in prepared.contained_rows.iter_mut() {
            row[SqliteSearchIndexWriter::RESOURCE_KEY_PARAM_IX] = SqlValue::Int(resource_key);
        }
        match prepared.rows {
            Ok(rows) => {
                // One multi-row INSERT carries the resource's whole index: a
                // single-row INSERT stepped once per row spends a measurable
                // share of its time entering and leaving the statement, and
                // every resource writes ~10-30 rows (eight at a time left up
                // to seven single-row steps behind). The rows, their order
                // and the B-tree work are unchanged; only the per-statement
                // overhead is amortized.
                let _span = crate::perf::span(crate::perf::Phase::IndexInsert);
                for chunk in rows.chunks(SqliteSearchIndexWriter::MAX_ROWS_PER_INSERT) {
                    let refs: Vec<&dyn ToSql> = chunk
                        .iter()
                        .flatten()
                        .map(|p| self.sql_value_to_ref(p))
                        .collect();
                    conn.prepare_cached(SqliteSearchIndexWriter::insert_sql_rows(chunk.len()))
                        .and_then(|mut s| s.execute(refs.as_slice()))
                        .map_err(|e| internal_error(format!("multi-row index insert: {e}")))?;
                    count += chunk.len();
                }
                for row in &prepared.contained_rows {
                    let refs: Vec<&dyn ToSql> =
                        row.iter().map(|p| self.sql_value_to_ref(p)).collect();
                    conn.prepare_cached(SqliteSearchIndexWriter::insert_contained_sql())
                        .and_then(|mut s| s.execute(refs.as_slice()))
                        .map_err(|e| {
                            internal_error(format!(
                                "Failed to insert contained search index entry: {}",
                                e
                            ))
                        })?;
                    count += 1;
                }
                crate::perf::add_rows(crate::perf::Phase::IndexInsert, count as u64);
                tracing::debug!(
                    "Dynamically indexed {} values for {}/{}",
                    count,
                    resource_type,
                    resource_id
                );
            }
            Err(e) => {
                tracing::warn!(
                    "Dynamic extraction failed for {}/{}: {}. Using minimal fallback (_id, _lastUpdated only).",
                    resource_type,
                    resource_id,
                    e
                );
                // Fall back to minimal extraction (just _id and _lastUpdated)
                self.index_minimal_fallback(conn, tenant_id, resource_type, resource_id, resource)?;
            }
        }

        if prepared.incomplete {
            mark_search_index_dirty_sqlite(conn, tenant_id, resource_type, None)?;
        }

        // Index FTS content for _text and _content searches
        if let Some(content) = prepared.fts {
            let _span = crate::perf::span(crate::perf::Phase::Fts);
            self.index_fts_content(conn, tenant_id, resource_type, resource_id, content)?;
        }

        Ok(count)
    }

    /// Writes the full-text row for `_text` / `_content` searches, if FTS5 is
    /// available, and records the rowid FTS5 assigned.
    fn index_fts_content(
        &self,
        conn: &rusqlite::Connection,
        tenant_id: &str,
        resource_type: &str,
        resource_id: &str,
        content: super::search::fts::SearchableContent,
    ) -> StorageResult<()> {
        if !fts_table_exists(conn)? {
            // FTS5 not available - skip silently
            return Ok(());
        }

        // Insert into FTS table
        conn.prepare_cached(
            "INSERT INTO resource_fts (resource_id, resource_type, tenant_id, narrative_text, full_content)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .map_err(|e| internal_error(format!("Failed to prepare FTS insert: {}", e)))?
        .execute(params![
            resource_id,
            resource_type,
            tenant_id,
            content.narrative,
            content.full_content
        ])
        .map_err(|e| internal_error(format!("Failed to insert FTS content: {}", e)))?;

        // Remember which rowid FTS5 assigned. `resource_fts`'s plain columns
        // are UNINDEXED, so deleting by (tenant, type, id) can only scan the
        // whole table; deleting by rowid is a b-tree lookup (#967).
        //
        // A plain INSERT first, `OR REPLACE` only if the row collides. The
        // conflict-resolving form is not free on a connection that has FTS5
        // tables in the transaction: `INSERT OR REPLACE` into an indexed table
        // opens a statement journal, and the statement savepoint that implies
        // makes every FTS5 table written so far in the transaction flush its
        // pending terms to a new segment — once per resource instead of once
        // per batch, which was a quarter of an inline-indexed bulk ingest
        // (#947). The key carries the fresh FTS rowid, so the fallback is for
        // completeness; the rows written are the same either way.
        let fts_rowid = conn.last_insert_rowid();
        let inserted = conn
            .prepare_cached(
                "INSERT INTO resource_fts_map
                (tenant_id, resource_type, resource_id, fts_rowid)
             VALUES (?1, ?2, ?3, ?4)",
            )
            .map_err(|e| internal_error(format!("Failed to prepare FTS map insert: {}", e)))?
            .execute(params![tenant_id, resource_type, resource_id, fts_rowid]);
        match inserted {
            Ok(_) => {}
            Err(e) if is_constraint_violation(&e) => {
                conn.prepare_cached(
                    "INSERT OR REPLACE INTO resource_fts_map
                (tenant_id, resource_type, resource_id, fts_rowid)
             VALUES (?1, ?2, ?3, ?4)",
                )
                .map_err(|e| internal_error(format!("Failed to prepare FTS map insert: {}", e)))?
                .execute(params![tenant_id, resource_type, resource_id, fts_rowid])
                .map_err(|e| internal_error(format!("Failed to record FTS rowid: {}", e)))?;
            }
            Err(e) => return Err(internal_error(format!("Failed to record FTS rowid: {}", e))),
        }

        Ok(())
    }

    /// Removes one resource's `resource_fts` row(s) through the rowid mapping,
    /// and the mapping itself.
    ///
    /// Falls back to the scanning delete when the resource has no mapping. That
    /// is the self-heal for a row written before schema v23 by a build that
    /// never recorded its rowid and that the migration's backfill somehow
    /// missed: correct, slow, and it maps itself on the next write. After a
    /// v23 migration it should never fire.
    fn delete_fts_rows_for(
        &self,
        conn: &rusqlite::Connection,
        tenant_id: &str,
        resource_type: &str,
        resource_id: &str,
    ) -> StorageResult<()> {
        if !fts_table_exists(conn)? {
            return Ok(());
        }

        let rowids: Vec<i64> = {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT fts_rowid FROM resource_fts_map
                     WHERE tenant_id = ?1 AND resource_type = ?2 AND resource_id = ?3",
                )
                .map_err(|e| internal_error(format!("prepare FTS map lookup: {e}")))?;
            let rows = stmt
                .query_map(params![tenant_id, resource_type, resource_id], |row| {
                    row.get(0)
                })
                .map_err(|e| internal_error(format!("query FTS map: {e}")))?;
            rows.filter_map(|r| r.ok()).collect()
        };

        if rowids.is_empty() {
            tracing::debug!(
                resource_type,
                resource_id,
                "no FTS rowid mapping; falling back to the scanning delete"
            );
            let _ = conn.execute(
                "DELETE FROM resource_fts WHERE tenant_id = ?1 AND resource_type = ?2 AND resource_id = ?3",
                params![tenant_id, resource_type, resource_id],
            );
            return Ok(());
        }

        for rowid in rowids {
            conn.prepare_cached("DELETE FROM resource_fts WHERE rowid = ?1")
                .map_err(|e| internal_error(format!("prepare FTS delete: {e}")))?
                .execute(params![rowid])
                .map_err(|e| internal_error(format!("delete FTS row: {e}")))?;
        }
        conn.prepare_cached(
            "DELETE FROM resource_fts_map
             WHERE tenant_id = ?1 AND resource_type = ?2 AND resource_id = ?3",
        )
        .map_err(|e| internal_error(format!("prepare FTS map delete: {e}")))?
        .execute(params![tenant_id, resource_type, resource_id])
        .map_err(|e| internal_error(format!("delete FTS mapping: {e}")))?;

        Ok(())
    }

    /// Normalizes a date string for SQLite comparisons.
    ///
    /// Ensures dates have a time component for consistent range comparisons.
    fn normalize_date_for_sqlite(value: &str) -> String {
        if value.contains('T') {
            value.to_string()
        } else if value.len() == 10 {
            // YYYY-MM-DD -> YYYY-MM-DDTHH:MM:SS
            format!("{}T00:00:00", value)
        } else if value.len() == 7 {
            // YYYY-MM -> YYYY-MM-01T00:00:00
            format!("{}-01T00:00:00", value)
        } else if value.len() == 4 {
            // YYYY -> YYYY-01-01T00:00:00
            format!("{}-01-01T00:00:00", value)
        } else {
            value.to_string()
        }
    }

    /// Converts a SqlValue to a rusqlite-compatible reference.
    fn sql_value_to_ref<'a>(&'a self, value: &'a super::search::writer::SqlValue) -> &'a dyn ToSql {
        use super::search::writer::SqlValue;
        match value {
            SqlValue::String(s) => s,
            SqlValue::OptString(opt) => opt,
            SqlValue::Int(i) => i,
            SqlValue::OptInt(opt) => opt,
            SqlValue::Float(f) => f,
            SqlValue::Null => &rusqlite::types::Null,
        }
    }

    /// Delete search index entries for a resource.
    /// Removes a resource's search entries, returning how many `search_index`
    /// rows were deleted.
    pub(crate) fn delete_search_index(
        &self,
        conn: &rusqlite::Connection,
        tenant_id: &str,
        resource_type: &str,
        resource_id: &str,
    ) -> StorageResult<u64> {
        // When search is offloaded to a secondary backend, skip local index cleanup
        if self.is_search_offloaded() {
            return Ok(0);
        }

        // Delete from main search index by resource_key. The `tenant_id` and
        // `resource_type` equality prefix is load-bearing, not redundant with
        // the subquery: `idx_search_composite` leads with
        // `(tenant_id, resource_type, resource_key, …)`, so a predicate on
        // `resource_key` alone cannot use it and SQLite falls back to a full
        // scan of `search_index` — O(rows) per delete, which is O(rows) per
        // resource UPDATE and per re-indexed resource (#1197). With the prefix
        // the delete is a covering seek. Every caller runs while the `resources`
        // row still exists (update, re-index, soft-delete), so the subquery
        // resolves; the purge path removes `resources` first and deletes by
        // `resource_id` inline instead.
        let deleted = conn
            .prepare_cached(
                "DELETE FROM search_index
                  WHERE tenant_id = ?1 AND resource_type = ?2
                    AND resource_key = (
                     SELECT rowid FROM resources
                      WHERE tenant_id = ?1 AND resource_type = ?2 AND id = ?3
                 )",
            )
            .map_err(|e| internal_error(format!("Failed to prepare search index delete: {}", e)))?
            .execute(params![tenant_id, resource_type, resource_id])
            .map_err(|e| internal_error(format!("Failed to delete search index: {}", e)))?;

        // Delete from FTS by rowid. `resource_fts` is an FTS5 virtual table
        // whose plain columns are UNINDEXED, so a WHERE on them scans the
        // entire table — once per resource, which made every re-index
        // quadratic in corpus size (#967: 0.2 entries/s against 6M FTS
        // documents). FTS5 does index rowid, and `resource_fts_map` records
        // the one it assigned. #949's `deleted > 0` guard still stands in
        // front: a resource with no search_index rows was never FTS-indexed,
        // so there is nothing to look up.
        if deleted > 0 {
            self.delete_fts_rows_for(conn, tenant_id, resource_type, resource_id)?;
        }

        Ok(deleted as u64)
    }

    /// [`Self::delete_search_index`] with the owning rowid already known —
    /// one covering seek on `idx_search_composite`, no `resources`
    /// subquery. The reindex page write resolves a whole page's keys in one
    /// statement and deletes through here; the FTS cleanup is the same.
    pub(crate) fn delete_search_index_by_key(
        &self,
        conn: &rusqlite::Connection,
        tenant_id: &str,
        resource_type: &str,
        resource_id: &str,
        resource_key: i64,
    ) -> StorageResult<u64> {
        if self.is_search_offloaded() {
            return Ok(0);
        }
        let deleted = conn
            .prepare_cached(
                "DELETE FROM search_index
                  WHERE tenant_id = ?1 AND resource_type = ?2 AND resource_key = ?3",
            )
            .map_err(|e| internal_error(format!("Failed to prepare search index delete: {}", e)))?
            .execute(params![tenant_id, resource_type, resource_key])
            .map_err(|e| internal_error(format!("Failed to delete search index: {}", e)))?;
        if deleted > 0 {
            self.delete_fts_rows_for(conn, tenant_id, resource_type, resource_id)?;
        }
        Ok(deleted as u64)
    }

    /// Index minimal fallback search parameters.
    ///
    /// This only indexes `_id` and `_lastUpdated` - the essential Resource-level
    /// parameters that should always work. Used when dynamic extraction fails
    /// and spec files are not available.
    fn index_minimal_fallback(
        &self,
        conn: &rusqlite::Connection,
        tenant_id: &str,
        resource_type: &str,
        resource_id: &str,
        resource: &Value,
    ) -> StorageResult<()> {
        // _id - always available from resource.id
        if let Some(id) = resource.get("id").and_then(|v| v.as_str()) {
            self.insert_token_index(conn, tenant_id, resource_type, resource_id, "_id", None, id)?;
        }

        // _lastUpdated - from resource.meta.lastUpdated
        if let Some(last_updated) = resource
            .get("meta")
            .and_then(|m| m.get("lastUpdated"))
            .and_then(|v| v.as_str())
        {
            self.insert_date_index(
                conn,
                tenant_id,
                resource_type,
                resource_id,
                "_lastUpdated",
                last_updated,
            )?;
        }

        Ok(())
    }

    /// Insert a token index entry.
    #[allow(clippy::too_many_arguments)]
    fn insert_token_index(
        &self,
        conn: &rusqlite::Connection,
        tenant_id: &str,
        resource_type: &str,
        resource_id: &str,
        param_name: &str,
        system: Option<&str>,
        code: &str,
    ) -> StorageResult<()> {
        conn.execute(
            "INSERT INTO search_index (tenant_id, resource_type, resource_id, resource_key, param_name, value_token_system, value_token_code)
             VALUES (?1, ?2, ?3, (SELECT rowid FROM resources WHERE tenant_id = ?1 AND resource_type = ?2 AND id = ?3), ?4, ?5, ?6)",
            params![tenant_id, resource_type, resource_id, param_name, system, code],
        )
        .map_err(|e| internal_error(format!("Failed to insert token index: {}", e)))?;
        Ok(())
    }

    /// Insert a date index entry.
    fn insert_date_index(
        &self,
        conn: &rusqlite::Connection,
        tenant_id: &str,
        resource_type: &str,
        resource_id: &str,
        param_name: &str,
        value: &str,
    ) -> StorageResult<()> {
        // Normalize date format: ensure we have at least YYYY-MM-DDTHH:MM:SS
        // This enables proper range comparisons in SQLite
        let normalized = if value.contains('T') {
            value.to_string()
        } else if value.len() == 10 {
            // YYYY-MM-DD -> YYYY-MM-DDTHH:MM:SS
            format!("{}T00:00:00", value)
        } else if value.len() == 7 {
            // YYYY-MM -> YYYY-MM-01T00:00:00
            format!("{}-01T00:00:00", value)
        } else if value.len() == 4 {
            // YYYY -> YYYY-01-01T00:00:00
            format!("{}-01-01T00:00:00", value)
        } else {
            value.to_string()
        };

        // The end of the value's range (#1391), read from the text as written.
        let indexed = crate::search::converters::IndexValue::date(value);
        let end = super::search::writer::stored_date_end(&indexed);
        let start = super::search::writer::stored_date_start_text(&indexed);

        conn.execute(
            "INSERT INTO search_index (tenant_id, resource_type, resource_id, resource_key, param_name, value_date, value_date_end, value_date_start)
             VALUES (?1, ?2, ?3, (SELECT rowid FROM resources WHERE tenant_id = ?1 AND resource_type = ?2 AND id = ?3), ?4, ?5, ?6, ?7)",
            params![tenant_id, resource_type, resource_id, param_name, normalized, end, start],
        )
        .map_err(|e| internal_error(format!("Failed to insert date index: {}", e)))?;
        Ok(())
    }
}

#[async_trait]
impl VersionedStorage for SqliteBackend {
    async fn vread(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        version_id: &str,
    ) -> StorageResult<Option<StoredResource>> {
        let tenant = tenant.clone();
        let resource_type = resource_type.to_string();
        let id = id.to_string();
        let version_id = version_id.to_string();
        self.run_read(move |conn| {
            let (tenant, resource_type, id, version_id) = (
                &tenant,
                resource_type.as_str(),
                id.as_str(),
                version_id.as_str(),
            );
            let tenant_id = tenant.tenant_id().as_str();

            let result = conn.query_row(
                "SELECT data, last_updated, is_deleted, fhir_version
             FROM resource_history
             WHERE tenant_id = ?1 AND resource_type = ?2 AND id = ?3 AND version_id = ?4",
                params![tenant_id, resource_type, id, version_id],
                |row| {
                    let data: Vec<u8> = row.get(0)?;
                    let last_updated: String = row.get(1)?;
                    let is_deleted: i32 = row.get(2)?;
                    let fhir_version: String = row.get(3)?;
                    Ok((data, last_updated, is_deleted, fhir_version))
                },
            );

            match result {
                Ok((data, last_updated, is_deleted, fhir_version_str)) => {
                    let json_data: serde_json::Value =
                        serde_json::from_slice(&data).map_err(|e| {
                            serialization_error(format!("Failed to deserialize resource: {}", e))
                        })?;

                    let last_updated = chrono::DateTime::parse_from_rfc3339(&last_updated)
                        .map_err(|e| {
                            internal_error(format!("Failed to parse last_updated: {}", e))
                        })?
                        .with_timezone(&Utc);

                    // For deleted versions, use last_updated as deleted_at
                    let deleted_at = if is_deleted != 0 {
                        Some(last_updated)
                    } else {
                        None
                    };

                    let fhir_version = FhirVersion::from_storage(&fhir_version_str)
                        .unwrap_or_else(helios_fhir::FhirVersion::default_enabled);

                    Ok(Some(StoredResource::from_storage(
                        resource_type,
                        id,
                        version_id,
                        tenant.tenant_id().clone(),
                        json_data,
                        last_updated,
                        last_updated,
                        deleted_at,
                        fhir_version,
                    )))
                }
                Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                Err(e) => Err(internal_error(format!("Failed to read version: {}", e))),
            }
        })
        .await
    }

    async fn update_with_match(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        expected_version: &str,
        resource: Value,
    ) -> StorageResult<StoredResource> {
        // Read current resource
        let current = self.read(tenant, resource_type, id).await?.ok_or_else(|| {
            StorageError::Resource(ResourceError::NotFound {
                resource_type: resource_type.to_string(),
                id: id.to_string(),
            })
        })?;

        // Check version match. `expected_version` is the client's `If-Match`
        // field value, which is a LIST and is satisfied when any listed tag
        // matches (issue #311); it may also arrive in any ETag spelling
        // (`W/"1"`, `"1"`, `1`). All four backends share this comparison.
        if !if_match_field_satisfied(expected_version, current.version_id()) {
            return Err(StorageError::Concurrency(
                ConcurrencyError::VersionConflict {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                    expected_version: normalize_etag(expected_version).to_string(),
                    actual_version: current.version_id().to_string(),
                },
            ));
        }

        // Perform update
        self.update(tenant, &current, resource).await
    }

    async fn delete_with_match(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        expected_version: &str,
    ) -> StorageResult<()> {
        let conn = self.get_connection()?;
        let tenant_id = tenant.tenant_id().as_str();

        // Check version match
        let current_version: Result<String, _> = conn.query_row(
            "SELECT version_id FROM resources
             WHERE tenant_id = ?1 AND resource_type = ?2 AND id = ?3 AND is_deleted = 0",
            params![tenant_id, resource_type, id],
            |row| row.get(0),
        );

        let current_version = match current_version {
            Ok(v) => v,
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                return Err(StorageError::Resource(ResourceError::NotFound {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                }));
            }
            Err(e) => {
                return Err(internal_error(format!(
                    "Failed to get current version: {}",
                    e
                )));
            }
        };

        // List-aware `If-Match` comparison, shared with every other backend.
        // This previously compared the raw current version against a normalized
        // expected value, which happened to work only because stored values are
        // always bare.
        if !if_match_field_satisfied(expected_version, &current_version) {
            return Err(StorageError::Concurrency(
                ConcurrencyError::VersionConflict {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                    expected_version: normalize_etag(expected_version).to_string(),
                    actual_version: current_version,
                },
            ));
        }
        drop(conn);

        // Delete exactly the version the precondition was evaluated against.
        // A plain `delete` here was check-then-act: a writer landing after the
        // read above was deleted along with the version the client named
        // (#1404).
        self.delete_versioned(tenant, resource_type, id, &current_version)
            .await
    }

    async fn list_versions(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
    ) -> StorageResult<Vec<String>> {
        let tenant = tenant.clone();
        let resource_type = resource_type.to_string();
        let id = id.to_string();
        self.run_read(move |conn| {
            let (tenant, resource_type, id) = (&tenant, resource_type.as_str(), id.as_str());
            let tenant_id = tenant.tenant_id().as_str();

            let mut stmt = conn
                .prepare(
                    "SELECT version_id FROM resource_history
                 WHERE tenant_id = ?1 AND resource_type = ?2 AND id = ?3
                 ORDER BY CAST(version_id AS INTEGER) ASC",
                )
                .map_err(|e| internal_error(format!("Failed to prepare query: {}", e)))?;

            let versions = stmt
                .query_map(params![tenant_id, resource_type, id], |row| row.get(0))
                .map_err(|e| internal_error(format!("Failed to list versions: {}", e)))?
                .filter_map(|r| r.ok())
                .collect();

            Ok(versions)
        })
        .await
    }
}

#[async_trait]
impl InstanceHistoryProvider for SqliteBackend {
    async fn history_instance(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        params: &HistoryParams,
    ) -> StorageResult<HistoryPage> {
        let tenant = tenant.clone();
        let resource_type = resource_type.to_string();
        let id = id.to_string();
        let params = params.clone();
        self.run_read(move |conn| {
            let (tenant, resource_type, id, params) =
                (&tenant, resource_type.as_str(), id.as_str(), &params);
            let tenant_id = tenant.tenant_id().as_str();

            // Build the query with filters
            let mut sql = String::from(
                "SELECT version_id, data, last_updated, is_deleted, fhir_version
             FROM resource_history
             WHERE tenant_id = ?1 AND resource_type = ?2 AND id = ?3",
            );

            // Apply deleted filter
            if !params.include_deleted {
                sql.push_str(" AND is_deleted = 0");
            }

            // Apply since filter
            if let Some(since) = &params.since {
                sql.push_str(&format!(" AND last_updated >= '{}'", since.to_rfc3339()));
            }

            // Apply before filter
            if let Some(before) = &params.before {
                sql.push_str(&format!(" AND last_updated < '{}'", before.to_rfc3339()));
            }

            // Apply cursor filter if present. The cursor is exactly `[version]`,
            // written for this instance (its `resource_id` is the id); any other
            // cursor is a bad request, never "no cursor" (#2402).
            if let Some(cursor) = params.pagination.cursor_value() {
                let [CursorValue::String(version_str)] = cursor.sort_values() else {
                    return Err(invalid_cursor(cursor));
                };
                if cursor.resource_id() != id {
                    return Err(invalid_cursor(cursor));
                }
                let version = version_str
                    .parse::<i64>()
                    .map_err(|_| invalid_cursor(cursor))?;
                // For reverse chronological order, get versions less than cursor
                sql.push_str(&format!(" AND CAST(version_id AS INTEGER) < {version}"));
            }

            // Order by version descending (newest first) and limit
            sql.push_str(" ORDER BY CAST(version_id AS INTEGER) DESC");
            sql.push_str(&format!(" LIMIT {}", params.pagination.count + 1)); // +1 to detect if there are more

            let mut stmt = conn
                .prepare(&sql)
                .or_query_error("Failed to prepare history query")?;

            let rows = stmt
                .query_map(params![tenant_id, resource_type, id], |row| {
                    let version_id: String = row.get(0)?;
                    let data: Vec<u8> = row.get(1)?;
                    let last_updated: String = row.get(2)?;
                    let is_deleted: i32 = row.get(3)?;
                    let fhir_version: String = row.get(4)?;
                    Ok((version_id, data, last_updated, is_deleted, fhir_version))
                })
                .or_query_error("Failed to query history")?;

            let mut entries = Vec::new();
            let mut last_version: Option<String> = None;

            for row in rows {
                let (version_id, data, last_updated_str, is_deleted, fhir_version_str) =
                    row.or_query_error("Failed to read history row")?;

                // Stop if we've collected enough items (we fetched count+1 to detect more)
                if entries.len() >= params.pagination.count as usize {
                    break;
                }

                let json_data: serde_json::Value = serde_json::from_slice(&data).map_err(|e| {
                    serialization_error(format!("Failed to deserialize resource: {}", e))
                })?;

                let last_updated = chrono::DateTime::parse_from_rfc3339(&last_updated_str)
                    .map_err(|e| internal_error(format!("Failed to parse last_updated: {}", e)))?
                    .with_timezone(&Utc);

                let deleted_at = if is_deleted != 0 {
                    Some(last_updated)
                } else {
                    None
                };

                let fhir_version = FhirVersion::from_storage(&fhir_version_str)
                    .unwrap_or_else(helios_fhir::FhirVersion::default_enabled);

                let resource = StoredResource::from_storage(
                    resource_type,
                    id,
                    &version_id,
                    tenant.tenant_id().clone(),
                    json_data,
                    last_updated,
                    last_updated,
                    deleted_at,
                    fhir_version,
                );

                // Determine the method based on version and deletion status
                let method = if is_deleted != 0 {
                    HistoryMethod::Delete
                } else if version_id == "1" {
                    HistoryMethod::Post
                } else {
                    HistoryMethod::Put
                };

                last_version = Some(version_id);

                entries.push(HistoryEntry {
                    resource,
                    method,
                    timestamp: last_updated,
                });
            }

            // Determine if there are more results
            let has_more = stmt
                .query_map(params![tenant_id, resource_type, id], |_| Ok(()))
                .map_err(|e| internal_error(format!("Failed to check for more results: {}", e)))?
                .count()
                > params.pagination.count as usize;

            // Build page info
            let page_info = if let (true, Some(version)) = (has_more, last_version) {
                let cursor = PageCursor::new(vec![CursorValue::String(version)], id.to_string());
                PageInfo::with_next(cursor)
            } else {
                PageInfo::end()
            };

            Ok(Page::new(entries, page_info))
        })
        .await
    }

    async fn history_instance_count(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
    ) -> StorageResult<u64> {
        let tenant = tenant.clone();
        let resource_type = resource_type.to_string();
        let id = id.to_string();
        self.run_read(move |conn| {
            let (tenant, resource_type, id) = (&tenant, resource_type.as_str(), id.as_str());
            let tenant_id = tenant.tenant_id().as_str();

            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM resource_history
                 WHERE tenant_id = ?1 AND resource_type = ?2 AND id = ?3",
                    params![tenant_id, resource_type, id],
                    |row| row.get(0),
                )
                .or_query_error("Failed to count history")?;

            Ok(count as u64)
        })
        .await
    }

    /// Deletes all history for a specific resource instance.
    ///
    /// This is a FHIR v6.0.0 Trial Use feature. After this operation:
    /// - All historical versions are removed from resource_history
    /// - The current version in the resources table is preserved
    /// - The resource continues to be accessible via normal read operations
    ///
    /// # Returns
    ///
    /// The number of history entries deleted.
    async fn delete_instance_history(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
    ) -> StorageResult<u64> {
        let conn = self.get_connection()?;
        let tenant_id = tenant.tenant_id().as_str();

        // First, verify the resource exists
        let exists: bool = conn
            .query_row(
                "SELECT 1 FROM resources WHERE tenant_id = ?1 AND resource_type = ?2 AND id = ?3",
                params![tenant_id, resource_type, id],
                |_| Ok(true),
            )
            .unwrap_or(false);

        if !exists {
            return Err(StorageError::Resource(ResourceError::NotFound {
                resource_type: resource_type.to_string(),
                id: id.to_string(),
            }));
        }

        // Get the current version from resources table (to preserve it)
        let current_version: String = conn
            .query_row(
                "SELECT version_id FROM resources
                 WHERE tenant_id = ?1 AND resource_type = ?2 AND id = ?3",
                params![tenant_id, resource_type, id],
                |row| row.get(0),
            )
            .map_err(|e| internal_error(format!("Failed to get current version: {}", e)))?;

        // Delete all history entries EXCEPT the current version
        // This preserves the current version in history as well
        let deleted = conn
            .execute(
                "DELETE FROM resource_history
                 WHERE tenant_id = ?1 AND resource_type = ?2 AND id = ?3 AND version_id != ?4",
                params![tenant_id, resource_type, id, current_version],
            )
            .or_query_error("Failed to delete history")?;

        Ok(deleted as u64)
    }

    /// Deletes a specific version from a resource's history.
    ///
    /// This is a FHIR v6.0.0 Trial Use feature. Restrictions:
    /// - Cannot delete the current version (use regular delete instead)
    /// - The version must exist in the history
    async fn delete_version(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        version_id: &str,
    ) -> StorageResult<()> {
        let conn = self.get_connection()?;
        let tenant_id = tenant.tenant_id().as_str();

        // First, get the current version to ensure we're not deleting it
        let current_version: Result<String, _> = conn.query_row(
            "SELECT version_id FROM resources
             WHERE tenant_id = ?1 AND resource_type = ?2 AND id = ?3",
            params![tenant_id, resource_type, id],
            |row| row.get(0),
        );

        let current_version = match current_version {
            Ok(v) => v,
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                return Err(StorageError::Resource(ResourceError::NotFound {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                }));
            }
            Err(e) => {
                return Err(internal_error(format!(
                    "Failed to get current version: {}",
                    e
                )));
            }
        };

        // Prevent deletion of the current version
        if version_id == current_version {
            return Err(StorageError::Validation(
                crate::error::ValidationError::InvalidResource {
                    message: format!(
                        "Cannot delete current version {} of {}/{}. Use DELETE on the resource instead.",
                        version_id, resource_type, id
                    ),
                    details: vec![],
                },
            ));
        }

        // Check if the version exists in history
        let version_exists: bool = conn
            .query_row(
                "SELECT 1 FROM resource_history
                 WHERE tenant_id = ?1 AND resource_type = ?2 AND id = ?3 AND version_id = ?4",
                params![tenant_id, resource_type, id, version_id],
                |_| Ok(true),
            )
            .unwrap_or(false);

        if !version_exists {
            return Err(StorageError::Resource(ResourceError::VersionNotFound {
                resource_type: resource_type.to_string(),
                id: id.to_string(),
                version_id: version_id.to_string(),
            }));
        }

        // Delete the specific version
        conn.execute(
            "DELETE FROM resource_history
             WHERE tenant_id = ?1 AND resource_type = ?2 AND id = ?3 AND version_id = ?4",
            params![tenant_id, resource_type, id, version_id],
        )
        .map_err(|e| internal_error(format!("Failed to delete version: {}", e)))?;

        Ok(())
    }
}

/// The boundary instant of a type/system history or `modified_since` cursor,
/// as the text it is compared against (#2402).
///
/// SQLite stores `last_updated` as TEXT from `DateTime<Utc>::to_rfc3339()`
/// (`+00:00`, and 0, 3, 6 or 9 fractional digits) and compares it as text, so a
/// cursor timestamp only orders correctly in that exact form. Re-formatting the
/// parsed value gives exactly that text: a stored value round-trips unchanged
/// (nanoseconds kept), and a client's `+01:00`, `Z` or padded-fraction form of
/// the same instant compares at the right place. Cursors are unkeyed base64
/// JSON any client can craft, so a value that does not parse is a bad request
/// (400), not a server fault (#1120).
fn cursor_timestamp(cursor: &PageCursor, value: &str) -> StorageResult<String> {
    chrono::DateTime::parse_from_rfc3339(value)
        .map(|t| t.with_timezone(&Utc).to_rfc3339())
        .map_err(|_| invalid_cursor(cursor))
}

#[async_trait]
impl TypeHistoryProvider for SqliteBackend {
    async fn history_type(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        params: &HistoryParams,
    ) -> StorageResult<HistoryPage> {
        let tenant = tenant.clone();
        let resource_type = resource_type.to_string();
        let params = params.clone();
        self.run_read(move |conn| {
            let (tenant, resource_type, params) = (&tenant, resource_type.as_str(), &params);
            let tenant_id = tenant.tenant_id().as_str();

            // Build the query with filters
            let mut sql = String::from(
                "SELECT id, version_id, data, last_updated, is_deleted, fhir_version,
                        CAST(version_id AS INTEGER)
                 FROM resource_history
                 WHERE tenant_id = ?1 AND resource_type = ?2",
            );

            // Apply deleted filter
            if !params.include_deleted {
                sql.push_str(" AND is_deleted = 0");
            }

            // Apply since filter
            if let Some(since) = &params.since {
                sql.push_str(&format!(" AND last_updated >= '{}'", since.to_rfc3339()));
            }

            // Apply before filter
            if let Some(before) = &params.before {
                sql.push_str(&format!(" AND last_updated < '{}'", before.to_rfc3339()));
            }

            // Apply cursor filter if present. The cursor is the full ORDER BY key,
            // (last_updated, id, version), all descending; any other shape is a bad
            // request, never "no cursor" (#2402).
            if let Some(cursor) = params.pagination.cursor_value() {
                let [
                    CursorValue::String(timestamp),
                    CursorValue::String(cursor_id),
                    CursorValue::Number(cursor_version),
                ] = cursor.sort_values()
                else {
                    return Err(invalid_cursor(cursor));
                };
                // Another type's history cursor has this shape too, and would skip
                // versions of this one.
                if cursor.resource_id() != resource_type {
                    return Err(invalid_cursor(cursor));
                }
                // For reverse chronological order, get entries older than cursor
                sql.push_str(&format!(
                    " AND (last_updated < {ts} OR (last_updated = {ts} AND (id < {id} OR (id = {id} AND CAST(version_id AS INTEGER) < {v}))))",
                    ts = sql_string_literal(&cursor_timestamp(cursor, timestamp)?),
                    id = sql_string_literal(cursor_id),
                    v = cursor_version,
                ));
            }

            // Order by last_updated descending (newest first), then by id and version
            sql.push_str(" ORDER BY last_updated DESC, id DESC, CAST(version_id AS INTEGER) DESC");
            sql.push_str(&format!(" LIMIT {}", params.pagination.count + 1)); // +1 to detect if there are more

            let mut stmt = conn
                .prepare(&sql)
                .or_query_error("Failed to prepare type history query")?;

            let rows = stmt
                .query_map(params![tenant_id, resource_type], |row| {
                    let id: String = row.get(0)?;
                    let version_id: String = row.get(1)?;
                    let data: Vec<u8> = row.get(2)?;
                    let last_updated: String = row.get(3)?;
                    let is_deleted: i32 = row.get(4)?;
                    let fhir_version: String = row.get(5)?;
                    let version_key: i64 = row.get(6)?;
                    Ok((
                        id,
                        version_id,
                        data,
                        last_updated,
                        is_deleted,
                        fhir_version,
                        version_key,
                    ))
                })
                .or_query_error("Failed to query type history")?;

            let mut entries = Vec::new();
            let mut last_entry: Option<(String, String, i64)> = None; // (last_updated, id, version)

            for row in rows {
                let (id, version_id, data, last_updated_str, is_deleted, fhir_version_str, version_key) =
                    row.or_query_error("Failed to read type history row")?;

                // Stop if we've collected enough items (we fetched count+1 to detect more)
                if entries.len() >= params.pagination.count as usize {
                    break;
                }

                let json_data: serde_json::Value = serde_json::from_slice(&data).map_err(|e| {
                    serialization_error(format!("Failed to deserialize resource: {}", e))
                })?;

                let last_updated = chrono::DateTime::parse_from_rfc3339(&last_updated_str)
                    .map_err(|e| internal_error(format!("Failed to parse last_updated: {}", e)))?
                    .with_timezone(&Utc);

                let deleted_at = if is_deleted != 0 {
                    Some(last_updated)
                } else {
                    None
                };

                let fhir_version = FhirVersion::from_storage(&fhir_version_str)
                    .unwrap_or_else(helios_fhir::FhirVersion::default_enabled);

                let resource = StoredResource::from_storage(
                    resource_type,
                    &id,
                    &version_id,
                    tenant.tenant_id().clone(),
                    json_data,
                    last_updated,
                    last_updated,
                    deleted_at,
                    fhir_version,
                );

                // Determine the method based on version and deletion status
                let method = if is_deleted != 0 {
                    HistoryMethod::Delete
                } else if version_id == "1" {
                    HistoryMethod::Post
                } else {
                    HistoryMethod::Put
                };

                last_entry = Some((last_updated_str.clone(), id, version_key));

                entries.push(HistoryEntry {
                    resource,
                    method,
                    timestamp: last_updated,
                });
            }

            // Check if there are more results by seeing if we got more than count
            let _total_fetched = entries.len();
            let has_more = {
                // Re-run query to check if there are more
                let check_sql = sql.replace(
                    &format!(" LIMIT {}", params.pagination.count + 1),
                    &format!(" LIMIT {}", params.pagination.count + 2),
                );
                let mut check_stmt = conn
                    .prepare(&check_sql)
                    .map_err(|e| internal_error(format!("Failed to prepare check query: {}", e)))?;
                let check_count = check_stmt
                    .query_map(params![tenant_id, resource_type], |_| Ok(()))
                    .map_err(|e| internal_error(format!("Failed to check for more results: {}", e)))?
                    .count();
                check_count > params.pagination.count as usize
            };

            // Build page info
            let page_info = if let (true, Some((timestamp, id, version))) = (has_more, last_entry) {
                let cursor = PageCursor::new(
                    vec![
                        CursorValue::String(timestamp),
                        CursorValue::String(id),
                        CursorValue::Number(version),
                    ],
                    resource_type.to_string(),
                );
                PageInfo::with_next(cursor)
            } else {
                PageInfo::end()
            };

            Ok(Page::new(entries, page_info))
        })
        .await
    }

    async fn history_type_count(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
    ) -> StorageResult<u64> {
        let tenant = tenant.clone();
        let resource_type = resource_type.to_string();
        self.run_read(move |conn| {
            let (tenant, resource_type) = (&tenant, resource_type.as_str());
            let tenant_id = tenant.tenant_id().as_str();

            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM resource_history
                 WHERE tenant_id = ?1 AND resource_type = ?2",
                    params![tenant_id, resource_type],
                    |row| row.get(0),
                )
                .map_err(|e| internal_error(format!("Failed to count type history: {}", e)))?;

            Ok(count as u64)
        })
        .await
    }
}

#[async_trait]
impl SystemHistoryProvider for SqliteBackend {
    async fn history_system(
        &self,
        tenant: &TenantContext,
        params: &HistoryParams,
    ) -> StorageResult<HistoryPage> {
        let tenant = tenant.clone();
        let params = params.clone();
        self.run_read(move |conn| {
            let (tenant, params) = (&tenant, &params);
            let tenant_id = tenant.tenant_id().as_str();

            // Build the query with filters
            let mut sql = String::from(
                "SELECT resource_type, id, version_id, data, last_updated, is_deleted, fhir_version,
                        CAST(version_id AS INTEGER)
                 FROM resource_history
                 WHERE tenant_id = ?1",
            );

            // Apply deleted filter
            if !params.include_deleted {
                sql.push_str(" AND is_deleted = 0");
            }

            // Apply since filter
            if let Some(since) = &params.since {
                sql.push_str(&format!(" AND last_updated >= '{}'", since.to_rfc3339()));
            }

            // Apply before filter
            if let Some(before) = &params.before {
                sql.push_str(&format!(" AND last_updated < '{}'", before.to_rfc3339()));
            }

            // Apply cursor filter if present. The cursor is the full ORDER BY key,
            // (last_updated, resource_type, id, version), all descending; any other
            // shape is a bad request, never "no cursor" (#2402).
            if let Some(cursor) = params.pagination.cursor_value() {
                let [
                    CursorValue::String(timestamp),
                    CursorValue::String(cursor_type),
                    CursorValue::String(cursor_id),
                    CursorValue::Number(cursor_version),
                ] = cursor.sort_values()
                else {
                    return Err(invalid_cursor(cursor));
                };
                if cursor.resource_id() != "system" {
                    return Err(invalid_cursor(cursor));
                }
                // For reverse chronological order, get entries older than cursor
                sql.push_str(&format!(
                    " AND (last_updated < {ts} OR (last_updated = {ts} AND (resource_type < {rt} OR (resource_type = {rt} AND (id < {id} OR (id = {id} AND CAST(version_id AS INTEGER) < {v}))))))",
                    ts = sql_string_literal(&cursor_timestamp(cursor, timestamp)?),
                    rt = sql_string_literal(cursor_type),
                    id = sql_string_literal(cursor_id),
                    v = cursor_version,
                ));
            }

            // Order by last_updated descending (newest first), then by resource_type, id and version
            sql.push_str(" ORDER BY last_updated DESC, resource_type DESC, id DESC, CAST(version_id AS INTEGER) DESC");
            sql.push_str(&format!(" LIMIT {}", params.pagination.count + 1)); // +1 to detect if there are more

            let mut stmt = conn
                .prepare(&sql)
                .or_query_error("Failed to prepare system history query")?;

            let rows = stmt
                .query_map(params![tenant_id], |row| {
                    let resource_type: String = row.get(0)?;
                    let id: String = row.get(1)?;
                    let version_id: String = row.get(2)?;
                    let data: Vec<u8> = row.get(3)?;
                    let last_updated: String = row.get(4)?;
                    let is_deleted: i32 = row.get(5)?;
                    let fhir_version: String = row.get(6)?;
                    let version_key: i64 = row.get(7)?;
                    Ok((
                        resource_type,
                        id,
                        version_id,
                        data,
                        last_updated,
                        is_deleted,
                        fhir_version,
                        version_key,
                    ))
                })
                .or_query_error("Failed to query system history")?;

            let mut entries = Vec::new();
            // (last_updated, resource_type, id, version)
            let mut last_entry: Option<(String, String, String, i64)> = None;

            for row in rows {
                let (
                    resource_type,
                    id,
                    version_id,
                    data,
                    last_updated_str,
                    is_deleted,
                    fhir_version_str,
                    version_key,
                ) = row.or_query_error("Failed to read system history row")?;

                // Stop if we've collected enough items (we fetched count+1 to detect more)
                if entries.len() >= params.pagination.count as usize {
                    break;
                }

                let json_data: serde_json::Value = serde_json::from_slice(&data).map_err(|e| {
                    serialization_error(format!("Failed to deserialize resource: {}", e))
                })?;

                let last_updated = chrono::DateTime::parse_from_rfc3339(&last_updated_str)
                    .map_err(|e| internal_error(format!("Failed to parse last_updated: {}", e)))?
                    .with_timezone(&Utc);

                let deleted_at = if is_deleted != 0 {
                    Some(last_updated)
                } else {
                    None
                };

                let fhir_version = FhirVersion::from_storage(&fhir_version_str)
                    .unwrap_or_else(helios_fhir::FhirVersion::default_enabled);

                let resource = StoredResource::from_storage(
                    &resource_type,
                    &id,
                    &version_id,
                    tenant.tenant_id().clone(),
                    json_data,
                    last_updated,
                    last_updated,
                    deleted_at,
                    fhir_version,
                );

                // Determine the method based on version and deletion status
                let method = if is_deleted != 0 {
                    HistoryMethod::Delete
                } else if version_id == "1" {
                    HistoryMethod::Post
                } else {
                    HistoryMethod::Put
                };

                last_entry = Some((last_updated_str.clone(), resource_type, id, version_key));

                entries.push(HistoryEntry {
                    resource,
                    method,
                    timestamp: last_updated,
                });
            }

            // Check if there are more results
            let has_more = {
                let check_sql = sql.replace(
                    &format!(" LIMIT {}", params.pagination.count + 1),
                    &format!(" LIMIT {}", params.pagination.count + 2),
                );
                let mut check_stmt = conn
                    .prepare(&check_sql)
                    .map_err(|e| internal_error(format!("Failed to prepare check query: {}", e)))?;
                let check_count = check_stmt
                    .query_map(params![tenant_id], |_| Ok(()))
                    .map_err(|e| internal_error(format!("Failed to check for more results: {}", e)))?
                    .count();
                check_count > params.pagination.count as usize
            };

            // Build page info
            let page_info =
                if let (true, Some((timestamp, resource_type, id, version))) = (has_more, last_entry) {
                    let cursor = PageCursor::new(
                        vec![
                            CursorValue::String(timestamp),
                            CursorValue::String(resource_type),
                            CursorValue::String(id),
                            CursorValue::Number(version),
                        ],
                        "system".to_string(),
                    );
                    PageInfo::with_next(cursor)
                } else {
                    PageInfo::end()
                };

            Ok(Page::new(entries, page_info))
        })
        .await
    }

    async fn history_system_count(&self, tenant: &TenantContext) -> StorageResult<u64> {
        let tenant = tenant.clone();
        self.run_read(move |conn| {
            let tenant = &tenant;
            let tenant_id = tenant.tenant_id().as_str();

            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM resource_history WHERE tenant_id = ?1",
                    params![tenant_id],
                    |row| row.get(0),
                )
                .or_query_error("Failed to count system history")?;

            Ok(count as u64)
        })
        .await
    }
}

#[async_trait]
impl PurgableStorage for SqliteBackend {
    async fn purge(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
    ) -> StorageResult<()> {
        let conn = self.get_connection()?;
        let tenant_id = tenant.tenant_id().as_str();
        // Same erasure steps as `purge_tenant_data`: zero what the deletes
        // free, here and in the FTS5 segments, then fold the WAL back (#3821).
        let _secure_delete =
            super::wal::SecureDeleteGuard::enable(&conn).or_query_error("purge secure delete")?;

        // One transaction for the whole purge. Previously these were four
        // independent autocommit statements, so a failure (or a crash) partway
        // through left the resource deleted but its full text still in
        // `resource_fts` — the exact orphan state this method now exists to
        // prevent — and the caller could not tell a partial purge from a failed
        // one, because a retry hits the not-found guard below and reports
        // `NotFound` while the residue remains. IMMEDIATE for the same
        // read-then-write / WAL reason as `purge_tenant_data`.
        let tx =
            rusqlite::Transaction::new_unchecked(&conn, rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| internal_error(format!("purge begin: {e}")))?;

        // Check if resource exists (in any state)
        let exists: bool = tx
            .query_row(
                "SELECT 1 FROM resources WHERE tenant_id = ?1 AND resource_type = ?2 AND id = ?3",
                params![tenant_id, resource_type, id],
                |_| Ok(true),
            )
            .unwrap_or(false);

        if !exists {
            // Also check history in case it was already purged from main table
            let history_exists: bool = tx
                .query_row(
                    "SELECT 1 FROM resource_history WHERE tenant_id = ?1 AND resource_type = ?2 AND id = ?3",
                    params![tenant_id, resource_type, id],
                    |_| Ok(true),
                )
                .unwrap_or(false);

            if !history_exists {
                return Err(StorageError::Resource(ResourceError::NotFound {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                }));
            }
        }

        if resource_type == "SearchParameter" {
            let sp_bytes: Option<Vec<u8>> = tx
                .query_row(
                    "SELECT data FROM resources WHERE tenant_id = ?1 AND resource_type = ?2 AND id = ?3",
                    params![tenant_id, resource_type, id],
                    |row| row.get(0),
                )
                .ok();
            match sp_bytes.and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok()) {
                Some(sp_val) => mark_search_parameter_dirty_sqlite(&tx, tenant_id, &[&sp_val])?,
                None => mark_search_index_dirty_sqlite(&tx, tenant_id, "*", None)?,
            }
        }

        let fts_secure_delete = enable_fts_secure_delete(&tx)?;

        // Delete from resources table
        tx.execute(
            "DELETE FROM resources WHERE tenant_id = ?1 AND resource_type = ?2 AND id = ?3",
            params![tenant_id, resource_type, id],
        )
        .or_query_error("Failed to purge resource")?;

        // Delete from history table
        tx.execute(
            "DELETE FROM resource_history WHERE tenant_id = ?1 AND resource_type = ?2 AND id = ?3",
            params![tenant_id, resource_type, id],
        )
        .or_query_error("Failed to purge resource history")?;

        // Delete from search index
        tx.execute(
            "DELETE FROM search_index WHERE tenant_id = ?1 AND resource_type = ?2 AND resource_id = ?3",
            params![tenant_id, resource_type, id],
        )
        .or_query_error("Failed to purge search index")?;

        // Delete the full-text rows: no cascade reaches an FTS5 virtual table.
        // See `purge_tenant_data` for why this is strict and ungated.
        purge_fts_rows(
            &tx,
            "DELETE FROM resource_fts WHERE tenant_id = ?1 AND resource_type = ?2 AND resource_id = ?3",
            params![tenant_id, resource_type, id],
        )?;
        tx.execute(
            "DELETE FROM resource_fts_map
             WHERE tenant_id = ?1 AND resource_type = ?2 AND resource_id = ?3",
            params![tenant_id, resource_type, id],
        )
        .or_query_error("purge FTS mapping")?;

        // The Bulk Submit change log keeps this resource's pre-update body
        // (#2279); erase the content but keep the change row so the
        // submission's own bookkeeping stays coherent.
        tx.execute(
            "UPDATE bulk_submission_changes SET previous_content = NULL
             WHERE tenant_id = ?1 AND resource_type = ?2 AND resource_id = ?3",
            params![tenant_id, resource_type, id],
        )
        .or_query_error("purge bulk change content")?;
        tx.execute(
            "DELETE FROM secondary_sync_failures
             WHERE tenant_id = ?1 AND resource_type = ?2 AND resource_id = ?3",
            params![tenant_id, resource_type, id],
        )
        .or_query_error("purge sync failures")?;

        restore_fts_secure_delete(&tx, &fts_secure_delete)?;
        tx.commit()
            .map_err(|e| internal_error(format!("purge commit: {e}")))?;
        if self.wal_path().is_some() {
            super::wal::checkpoint_after_purge(&conn, tenant_id, self.purge_truncate_owed());
        }

        Ok(())
    }

    async fn purge_all(&self, tenant: &TenantContext, resource_type: &str) -> StorageResult<u64> {
        let conn = self.get_connection()?;
        let tenant_id = tenant.tenant_id().as_str();
        let _secure_delete = super::wal::SecureDeleteGuard::enable(&conn)
            .or_query_error("purge_all secure delete")?;

        // Single transaction — see `purge` for the rationale.
        let tx =
            rusqlite::Transaction::new_unchecked(&conn, rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| internal_error(format!("purge_all begin: {e}")))?;
        let fts_secure_delete = enable_fts_secure_delete(&tx)?;

        // Count how many we're about to delete
        let count: i64 = tx
            .query_row(
                "SELECT COUNT(DISTINCT id) FROM resources WHERE tenant_id = ?1 AND resource_type = ?2",
                params![tenant_id, resource_type],
                |row| row.get(0),
            )
            .unwrap_or(0);

        // Delete from resources table
        tx.execute(
            "DELETE FROM resources WHERE tenant_id = ?1 AND resource_type = ?2",
            params![tenant_id, resource_type],
        )
        .or_query_error("Failed to purge resources")?;

        // Delete from history table
        tx.execute(
            "DELETE FROM resource_history WHERE tenant_id = ?1 AND resource_type = ?2",
            params![tenant_id, resource_type],
        )
        .or_query_error("Failed to purge resource history")?;

        // Delete from search index
        tx.execute(
            "DELETE FROM search_index WHERE tenant_id = ?1 AND resource_type = ?2",
            params![tenant_id, resource_type],
        )
        .or_query_error("Failed to purge search index")?;
        // Resources stored again under this type would be behind the cursor of
        // an interrupted rebuild (#4342).
        delete_reindex_checkpoint(&tx, tenant_id)?;

        // Delete the full-text rows: no cascade reaches an FTS5 virtual table.
        // See `purge_tenant_data` for why this is strict and ungated.
        purge_fts_rows(
            &tx,
            "DELETE FROM resource_fts WHERE tenant_id = ?1 AND resource_type = ?2",
            params![tenant_id, resource_type],
        )?;
        tx.execute(
            "DELETE FROM resource_fts_map WHERE tenant_id = ?1 AND resource_type = ?2",
            params![tenant_id, resource_type],
        )
        .or_query_error("purge FTS mapping")?;

        // See `purge`: erase retained pre-update bodies and sync failures (#2279).
        tx.execute(
            "UPDATE bulk_submission_changes SET previous_content = NULL
             WHERE tenant_id = ?1 AND resource_type = ?2",
            params![tenant_id, resource_type],
        )
        .or_query_error("purge bulk change content")?;
        tx.execute(
            "DELETE FROM secondary_sync_failures
             WHERE tenant_id = ?1 AND resource_type = ?2",
            params![tenant_id, resource_type],
        )
        .or_query_error("purge sync failures")?;

        if resource_type == "SearchParameter" {
            mark_search_index_dirty_sqlite(&tx, tenant_id, "*", None)?;
        }

        restore_fts_secure_delete(&tx, &fts_secure_delete)?;
        tx.commit()
            .map_err(|e| internal_error(format!("purge_all commit: {e}")))?;
        if self.wal_path().is_some() {
            super::wal::checkpoint_after_purge(&conn, tenant_id, self.purge_truncate_owed());
        }

        Ok(count as u64)
    }
}

#[async_trait]
impl DifferentialHistoryProvider for SqliteBackend {
    async fn modified_since(
        &self,
        tenant: &TenantContext,
        resource_type: Option<&str>,
        since: chrono::DateTime<Utc>,
        pagination: &Pagination,
    ) -> StorageResult<Page<StoredResource>> {
        let tenant = tenant.clone();
        let resource_type = resource_type.map(str::to_string);
        let pagination = pagination.clone();
        self.run_read(move |conn| {
            let (tenant, resource_type, pagination) =
                (&tenant, resource_type.as_deref(), &pagination);
            let tenant_id = tenant.tenant_id().as_str();
            let since_str = since.to_rfc3339();

            // Build query for current versions of resources modified since timestamp
            let mut sql = String::from(
                "SELECT resource_type, id, version_id, data, last_updated, fhir_version
                 FROM resources
                 WHERE tenant_id = ?1 AND last_updated > ?2 AND is_deleted = 0",
            );

            // Filter by resource type if specified
            if let Some(rt) = resource_type {
                sql.push_str(&format!(" AND resource_type = {}", sql_string_literal(rt)));
            }

            // Apply cursor filter if present. The cursor is the full ORDER BY key,
            // (last_updated, resource_type, id), all ascending, with or without a
            // type filter; any other shape is a bad request, never "no cursor"
            // (#2402).
            if let Some(cursor) = pagination.cursor_value() {
                let [
                    CursorValue::String(timestamp),
                    CursorValue::String(cursor_type),
                    CursorValue::String(cursor_id),
                ] = cursor.sort_values()
                else {
                    return Err(invalid_cursor(cursor));
                };
                if cursor.resource_id() != "modified_since" {
                    return Err(invalid_cursor(cursor));
                }
                sql.push_str(&format!(
                    " AND (last_updated > {ts} OR (last_updated = {ts} AND (resource_type > {rt} OR (resource_type = {rt} AND id > {id}))))",
                    ts = sql_string_literal(&cursor_timestamp(cursor, timestamp)?),
                    rt = sql_string_literal(cursor_type),
                    id = sql_string_literal(cursor_id),
                ));
            }

            // Order by last_updated ascending (oldest first for sync), then by
            // resource_type and id: ids are only unique within a type
            sql.push_str(" ORDER BY last_updated ASC, resource_type ASC, id ASC");
            sql.push_str(&format!(" LIMIT {}", pagination.count + 1));

            let mut stmt = conn.prepare(&sql).map_err(|e| {
                internal_error(format!("Failed to prepare modified_since query: {}", e))
            })?;

            let rows = stmt
                .query_map(params![tenant_id, since_str], |row| {
                    let resource_type: String = row.get(0)?;
                    let id: String = row.get(1)?;
                    let version_id: String = row.get(2)?;
                    let data: Vec<u8> = row.get(3)?;
                    let last_updated: String = row.get(4)?;
                    let fhir_version: String = row.get(5)?;
                    Ok((
                        resource_type,
                        id,
                        version_id,
                        data,
                        last_updated,
                        fhir_version,
                    ))
                })
                .map_err(|e| internal_error(format!("Failed to query modified resources: {}", e)))?;

            let mut resources = Vec::new();
            let mut last_entry: Option<(String, String, String)> = None; // (last_updated, type, id)

            for row in rows {
                let (resource_type, id, version_id, data, last_updated_str, fhir_version_str) =
                    row.map_err(|e| internal_error(format!("Failed to read row: {}", e)))?;

                // Stop if we've collected enough items
                if resources.len() >= pagination.count as usize {
                    break;
                }

                let json_data: serde_json::Value = serde_json::from_slice(&data).map_err(|e| {
                    serialization_error(format!("Failed to deserialize resource: {}", e))
                })?;

                let last_updated = chrono::DateTime::parse_from_rfc3339(&last_updated_str)
                    .map_err(|e| internal_error(format!("Failed to parse last_updated: {}", e)))?
                    .with_timezone(&Utc);

                let fhir_version = FhirVersion::from_storage(&fhir_version_str)
                    .unwrap_or_else(helios_fhir::FhirVersion::default_enabled);

                let resource = StoredResource::from_storage(
                    &resource_type,
                    &id,
                    &version_id,
                    tenant.tenant_id().clone(),
                    json_data,
                    last_updated,
                    last_updated,
                    None,
                    fhir_version,
                );

                last_entry = Some((last_updated_str, resource_type, id));
                resources.push(resource);
            }

            // Check if there are more results
            let has_more = {
                let check_sql = sql.replace(
                    &format!(" LIMIT {}", pagination.count + 1),
                    &format!(" LIMIT {}", pagination.count + 2),
                );
                let mut check_stmt = conn
                    .prepare(&check_sql)
                    .map_err(|e| internal_error(format!("Failed to prepare check query: {}", e)))?;
                let check_count = check_stmt
                    .query_map(params![tenant_id, since_str], |_| Ok(()))
                    .map_err(|e| internal_error(format!("Failed to check for more results: {}", e)))?
                    .count();
                check_count > pagination.count as usize
            };

            // Build page info
            let page_info = if let (true, Some((timestamp, resource_type, id))) = (has_more, last_entry)
            {
                let cursor = PageCursor::new(
                    vec![
                        CursorValue::String(timestamp),
                        CursorValue::String(resource_type),
                        CursorValue::String(id),
                    ],
                    "modified_since".to_string(),
                );
                PageInfo::with_next(cursor)
            } else {
                PageInfo::end()
            };

            Ok(Page::new(resources, page_info))
        })
        .await
    }
}

/// Why conditional criteria cannot be resolved inside a transaction when
/// search is offloaded to a secondary backend (#511, #859).
const OFFLOADED_CONDITIONAL_REFUSAL: &str = "conditional criteria cannot be resolved inside a \
     transaction when search is offloaded to a secondary backend; submit the entry in a batch \
     Bundle instead";

#[async_trait]
impl ConditionalStorage for SqliteBackend {
    fn supports_conditional(&self, interaction: crate::core::ConditionalInteraction) -> bool {
        // One declaration: the capability list the contract test pins (#1384).
        crate::core::Backend::supports(self, interaction.capability())
    }

    async fn conditional_create(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        resource: Value,
        search_params: &str,
        fhir_version: FhirVersion,
    ) -> StorageResult<ConditionalCreateResult> {
        // Find matching resources based on search parameters
        let matches = self
            .find_matching_resources(tenant, resource_type, search_params)
            .await?;

        match matches.len() {
            0 => {
                // No match - create the resource
                let created = self
                    .create(tenant, resource_type, resource, fhir_version)
                    .await?;
                Ok(ConditionalCreateResult::Created(created))
            }
            1 => {
                // Exactly one match - return the existing resource
                Ok(ConditionalCreateResult::Exists(
                    matches.into_iter().next().unwrap(),
                ))
            }
            n => {
                // Multiple matches - error condition
                Ok(ConditionalCreateResult::MultipleMatches(n))
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn conditional_update(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        resource: Value,
        search_params: &str,
        upsert: bool,
        fhir_version: FhirVersion,
        if_match: &crate::core::EntityTagPrecondition,
    ) -> StorageResult<ConditionalUpdateResult> {
        // Find matching resources based on search parameters
        let matches = self
            .find_matching_resources(tenant, resource_type, search_params)
            .await?;

        match matches.len() {
            0 => {
                // `If-Match` names a version; nothing matched, so nothing
                // can carry it and the create below must not run (#1381).
                crate::core::conditional_if_match_gate(if_match, resource_type, None)?;
                if upsert {
                    // No match, but upsert is true - create new resource
                    let created = self
                        .create(tenant, resource_type, resource, fhir_version)
                        .await?;
                    Ok(ConditionalUpdateResult::Created(created))
                } else {
                    // No match and no upsert
                    Ok(ConditionalUpdateResult::NoMatch)
                }
            }
            1 => {
                // Exactly one match - update it (preserves existing FHIR version).
                // `update` compares-and-swaps on `existing`'s version, the one
                // `If-Match` is evaluated against here.
                let existing = matches.into_iter().next().unwrap();
                crate::core::conditional_if_match_gate(if_match, resource_type, Some(&existing))?;
                let updated = self.update(tenant, &existing, resource).await?;
                Ok(ConditionalUpdateResult::Updated(updated))
            }
            n => {
                // Multiple matches - error condition
                Ok(ConditionalUpdateResult::MultipleMatches(n))
            }
        }
    }

    async fn conditional_delete(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        search_params: &str,
        if_match: &crate::core::EntityTagPrecondition,
    ) -> StorageResult<ConditionalDeleteResult> {
        // Find matching resources based on search parameters
        let matches = self
            .find_matching_resources(tenant, resource_type, search_params)
            .await?;

        match matches.len() {
            0 => {
                // No match. A supplied `If-Match` fails against it, as it
                // does on `DELETE [type]/[id]` for a missing resource.
                crate::core::conditional_if_match_gate(if_match, resource_type, None)?;
                Ok(ConditionalDeleteResult::NoMatch)
            }
            1 => {
                // Exactly one match - delete it
                let existing = matches.into_iter().next().unwrap();
                crate::core::conditional_if_match_gate(if_match, resource_type, Some(&existing))?;
                crate::core::delete_under_precondition(self, tenant, if_match, &existing).await?;
                Ok(ConditionalDeleteResult::Deleted(existing))
            }
            n => {
                // Multiple matches - error condition
                Ok(ConditionalDeleteResult::MultipleMatches(n))
            }
        }
    }

    /// The criteria resolver the provided
    /// [`ConditionalStorage::conditional_patch`] is written in terms of: this
    /// backend has no patch code of its own (#1406).
    async fn resolve_conditional_matches(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        search_params: &str,
    ) -> StorageResult<Vec<StoredResource>> {
        self.find_matching_resources(tenant, resource_type, search_params)
            .await
    }
}

impl SqliteBackend {
    /// Find resources matching the given search parameters.
    ///
    /// Uses the SearchProvider implementation to leverage the pre-computed search index,
    /// ensuring consistent search behavior with the main search API.
    async fn find_matching_resources(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        search_params_str: &str,
    ) -> StorageResult<Vec<StoredResource>> {
        let Some(query) = self.conditional_query(tenant, resource_type, search_params_str)? else {
            return Ok(Vec::new());
        };

        // Use the SearchProvider implementation which uses the search index
        let result = <Self as SearchProvider>::search(self, tenant, &query).await?;

        Ok(result.resources.items)
    }

    /// Resolves conditional criteria on the transaction's own connection, so
    /// the match set includes what earlier entries of the same bundle wrote
    /// (#511). The pooled-connection twin above cannot see those rows under
    /// `BEGIN IMMEDIATE`.
    ///
    /// The string form `ifNoneExist` carries is parsed here and handed to the
    /// typed [`ConditionalTransaction::find_matching`], so both criteria
    /// forms run one search body (#859).
    async fn find_matching_resources_in_tx(
        &self,
        tenant: &TenantContext,
        tx: &mut crate::backends::sqlite::transaction::SqliteTransaction,
        resource_type: &str,
        search_params_str: &str,
    ) -> StorageResult<Vec<StoredResource>> {
        use crate::core::ConditionalTransaction;

        let Some(query) = self.conditional_query(tenant, resource_type, search_params_str)? else {
            return Ok(Vec::new());
        };
        tx.find_matching(resource_type, &query.parameters).await
    }

    /// Builds the search a conditional interaction's criteria describe, or
    /// `None` when the criteria are empty — matching everything would be the
    /// literal reading, but no conditional interaction means that.
    ///
    /// The parsing is [`crate::search::build_conditional_query`], shared by
    /// every backend so criteria mean what they mean as a direct search
    /// (#1312).
    fn conditional_query(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        search_params_str: &str,
    ) -> StorageResult<Option<SearchQuery>> {
        let registry_arc = self.tenant_registry(tenant.tenant_id().as_str());
        let registry = registry_arc.read();
        crate::search::build_conditional_query(
            &registry,
            resource_type,
            search_params_str,
            crate::search::ResourceTypeScope::version(self.config().fhir_version),
        )
    }
}

#[async_trait]
impl BundleProvider for SqliteBackend {
    /// SQLite provides real ACID transactions; `SqliteBackend` also implements
    /// [`TransactionProvider`](crate::core::TransactionProvider), and
    /// `process_transaction` runs inside one, so a failure unwinds completely.
    fn supports_atomic_transactions(&self) -> bool {
        true
    }

    /// With search offloaded to a secondary backend the local index is empty
    /// for every row, so an in-transaction search would always find nothing
    /// and every conditional write would create the duplicate its criteria
    /// exist to prevent.
    fn supports_conditional_in_transaction(&self) -> bool {
        !self.is_search_offloaded()
    }

    async fn process_transaction_with_patch_validator(
        &self,
        tenant: &TenantContext,
        entries: Vec<BundleEntry>,
        fhir_version: helios_fhir::FhirVersion,
        validator: Option<&dyn PatchCandidateValidator>,
    ) -> Result<BundleResult, TransactionError> {
        use crate::core::transaction::{Transaction, TransactionOptions, TransactionProvider};

        let mut entries = entries;

        // Start a transaction
        let mut tx = self
            .begin_transaction(tenant, TransactionOptions::new().fhir_version(fhir_version))
            .await
            // A busy database ends the bundle as `Transient` (a retryable 503,
            // #1636), keeping the begin path's error text once.
            .map_err(crate::backends::sqlite::transaction::bundle_begin_error)?;

        let mut results = Vec::with_capacity(entries.len());
        let mut error_info: Option<(usize, String)> = None;
        let mut patch_error: Option<TransactionError> = None;

        // URL-borne conditional entries (`PUT/DELETE [type]?[criteria]`)
        // resolve against the transaction's starting view before any entry is
        // written, and an overlap between resolved identities and the other
        // entries fails the bundle (R4 §3.1.0.11.2; #859). A match with a
        // `fullUrl` is known now, so `urn:uuid` references to it resolve
        // regardless of entry order.
        let targets = match crate::core::resolve_conditional_targets(
            &mut tx,
            &entries,
            (!self.supports_conditional_in_transaction()).then_some(OFFLOADED_CONDITIONAL_REFUSAL),
        )
        .await
        {
            Ok(targets) => targets,
            Err(e) => {
                let _ = Box::new(tx).rollback().await;
                return Err(e);
            }
        };
        // Whether any entry in this transaction writes a SearchParameter that
        // affects this tenant's cached overlay (#787: transaction-bundle writes
        // never invalidated the registry, so a SearchParameter POSTed inside a
        // Bundle — e.g. by Inferno's US Core setup — never took effect until
        // the TTL cache refresh). Mirrors the non-transactional create/update/
        // delete checks below (create is conditional via `create_affects_overlay`;
        // update/delete are unconditional).
        let mut search_param_overlay_changed = false;

        let references = match crate::core::transaction::pin_forward_references(
            &mut entries,
            &targets,
            &mut SqliteBundleMatches {
                backend: self,
                tenant,
                tx: &mut tx,
            },
        )
        .await
        {
            Ok(references) => references,
            Err((index, error)) => {
                let _ = Box::new(tx).rollback().await;
                return Err(TransactionError::BundleError {
                    index,
                    message: error.to_string(),
                });
            }
        };
        let mut bundle_state = BundleTransactionState::new(references);

        // Process each entry within the transaction
        for (idx, entry) in entries.iter_mut().enumerate() {
            let used_references = entry
                .resource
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
                .process_bundle_entry_tx(
                    tenant,
                    &mut tx,
                    entry,
                    fhir_version,
                    validator,
                    targets.get(&idx),
                )
                .await;

            match result {
                Ok(entry_result) => {
                    // Check for error status codes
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

                    // A delete that found nothing to delete is a `204` like a
                    // real one, but changed nothing (#2523).
                    if !search_param_overlay_changed
                        && entry_result.effect != crate::core::BundleEntryEffect::NotFound
                    {
                        search_param_overlay_changed =
                            match entry_result.status {
                                // Created (POST, or PUT-as-create): only overlay-affecting
                                // creates need to invalidate (see `create_affects_overlay`).
                                201 => entry_result
                                    .resource
                                    .as_ref()
                                    .filter(|r| {
                                        r.get("resourceType").and_then(|v| v.as_str())
                                            == Some("SearchParameter")
                                    })
                                    .is_some_and(|r| {
                                        self.tenant_registries().create_affects_overlay(r)
                                    }),
                                // Updated (PUT/PATCH): unconditional, like the
                                // non-transactional update path.
                                200 => {
                                    entry_result.resource.as_ref().and_then(|r| {
                                        r.get("resourceType").and_then(|v| v.as_str())
                                    }) == Some("SearchParameter")
                                }
                                // Deleted: the emptied result carries no resource, so
                                // take the type from the entry's URL instead.
                                204 => crate::core::conditional_resource_type(entry)
                                    .map(|resource_type| resource_type == "SearchParameter")
                                    .or_else(|| {
                                        self.parse_url(&entry.url).ok().map(|(resource_type, _)| {
                                            resource_type == "SearchParameter"
                                        })
                                    })
                                    .unwrap_or(false),
                                _ => false,
                            };
                    }

                    if let Err(message) =
                        bundle_state.record(entry, &entry_result, delete_target, used_references)
                    {
                        error_info = Some((idx, message));
                        break;
                    }

                    results.push(entry_result);
                }
                Err(e) => {
                    error_info = Some((idx, format!("Entry processing failed: {}", e)));
                    break;
                }
            }
        }

        // Handle error or commit
        if let Some((index, message)) = error_info {
            let _ = Box::new(tx).rollback().await;
            return Err(patch_error.unwrap_or(TransactionError::BundleError { index, message }));
        }

        // Commit the transaction
        Box::new(tx)
            .commit()
            .await
            .map_err(|e| TransactionError::RolledBack {
                reason: format!("Commit failed: {}", e),
            })?;

        // A committed SearchParameter write in this transaction changes this
        // tenant's cached overlay — drop it so the next access rebuilds from
        // storage (#787).
        if search_param_overlay_changed {
            self.tenant_registries()
                .invalidate(tenant.tenant_id().as_str());
        }

        Ok(BundleResult {
            bundle_type: BundleType::Transaction,
            entries: results,
        })
    }
}

impl SqliteBackend {
    /// Process a single bundle entry within a transaction.
    ///
    /// `target` is the pre-pass resolution of a URL-borne conditional entry
    /// (#859): its `PUT` updates the match or creates, its `DELETE` deletes
    /// the match or is a no-op `204`, without re-resolving the criteria.
    async fn process_bundle_entry_tx(
        &self,
        tenant: &TenantContext,
        tx: &mut crate::backends::sqlite::transaction::SqliteTransaction,
        entry: &BundleEntry,
        bundle_version: helios_fhir::FhirVersion,
        validator: Option<&dyn PatchCandidateValidator>,
        target: Option<&crate::core::ConditionalTarget>,
    ) -> StorageResult<BundleEntryResult> {
        use crate::core::transaction::Transaction;

        match entry.method {
            BundleMethod::Get => {
                // Parse resource type and ID from URL
                let (resource_type, id) = self.parse_url(&entry.url)?;
                match tx.read(&resource_type, &id).await? {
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
                // Create new resource
                let resource = entry.resource.clone().ok_or_else(|| {
                    StorageError::Validation(crate::error::ValidationError::MissingRequiredField {
                        field: "resource".to_string(),
                    })
                })?;

                let resource_type = resource
                    .get("resourceType")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .ok_or_else(|| {
                        StorageError::Validation(
                            crate::error::ValidationError::MissingRequiredField {
                                field: "resourceType".to_string(),
                            },
                        )
                    })?;

                if let Some(criteria) = entry.if_none_exist.as_deref() {
                    // With search offloaded to a secondary backend the local
                    // index is empty for every row, so an in-transaction
                    // search would always find nothing and this arm would
                    // create the duplicate `ifNoneExist` exists to prevent.
                    // Refuse the entry instead; the bundle rolls back (#511).
                    if self.is_search_offloaded() {
                        return Ok(crate::core::not_supported_entry(
                            OFFLOADED_CONDITIONAL_REFUSAL,
                        ));
                    }
                    let matches = self
                        .find_matching_resources_in_tx(tenant, tx, &resource_type, criteria)
                        .await?;
                    if let Some(gated) = crate::core::bundle_if_none_exist_gate(matches) {
                        return Ok(gated);
                    }
                }

                let created = tx.create(&resource_type, resource).await?;
                Ok(BundleEntryResult::created(created))
            }
            BundleMethod::Put => {
                // Update or create resource
                let resource = entry.resource.clone().ok_or_else(|| {
                    StorageError::Validation(crate::error::ValidationError::MissingRequiredField {
                        field: "resource".to_string(),
                    })
                })?;

                if let Some(target) = target {
                    return Ok(match &target.resolved {
                        Some(existing) => crate::core::conditional_update_entry(
                            tx.update(existing, resource).await?,
                        ),
                        // Nothing matched, so this would create: refused
                        // when the entry may only update (#3611).
                        None if entry.update_only => {
                            crate::core::update_create_refused_entry(&entry.url)
                        }
                        None => BundleEntryResult::created(
                            tx.create(&target.resource_type, resource).await?,
                        ),
                    });
                }

                let (resource_type, id) = self.parse_url(&entry.url)?;

                // Check if resource exists
                let existing = tx.read(&resource_type, &id).await?;

                // `ifMatch` is a list and is satisfied when any listed tag
                // matches; this used to compare the whole field value against
                // `existing.etag()` as one raw string, so a multi-valued header
                // could never match and `*` was unsupported (issue #311). An
                // absent resource now also fails a supplied `ifMatch` instead of
                // silently creating.
                if let Some(failure) = bundle_if_match_gate(
                    entry.if_match.as_deref(),
                    existing.as_ref().map(|r| r.version_id()),
                ) {
                    return Ok(failure);
                }

                match existing {
                    Some(existing) => {
                        let updated = tx.update(&existing, resource).await?;
                        Ok(BundleEntryResult::updated(updated))
                    }
                    // No current resource, so this would create or restore:
                    // refused when the entry may only update (#3611).
                    None if entry.update_only => Ok(crate::core::update_create_refused_entry(
                        &format!("{resource_type}/{id}"),
                    )),
                    None => {
                        let mut resource_with_id = resource;
                        resource_with_id["id"] = serde_json::json!(id);
                        // A deleted id is restored, as the same PUT outside a
                        // Bundle is; only an id never stored creates (#2145).
                        if let Some(deleted) = tx
                            .read_including_deleted(&resource_type, &id)
                            .await?
                            .filter(|r| r.is_deleted())
                        {
                            let restored = tx.restore(&deleted, resource_with_id).await?;
                            return Ok(BundleEntryResult::created(restored));
                        }
                        let created = tx.create(&resource_type, resource_with_id).await?;
                        Ok(BundleEntryResult::created(created))
                    }
                }
            }
            BundleMethod::Delete => {
                if let Some(target) = target {
                    return Ok(match &target.resolved {
                        Some(existing) => {
                            tx.delete(&target.resource_type, existing.id()).await?;
                            crate::core::conditional_delete_entry(existing)
                        }
                        None => BundleEntryResult::delete_not_found(),
                    });
                }

                let (resource_type, id) = self.parse_url(&entry.url)?;

                // Honor `ifMatch` on DELETE — it was previously ignored here, so
                // a client asking to delete only the version it had reviewed
                // could destroy a concurrent amendment with no 412. The read is
                // skipped entirely when no precondition was supplied.
                if entry.if_match.is_some() {
                    let existing = tx.read(&resource_type, &id).await?;
                    if let Some(failure) = bundle_if_match_gate(
                        entry.if_match.as_deref(),
                        existing.as_ref().map(|r| r.version_id()),
                    ) {
                        return Ok(failure);
                    }
                }

                // Nothing to delete — never there, or already deleted — is a
                // `204` no-op (#2523), the entry MongoDB and a conditional no-match
                // already answer, not a failure of the whole Bundle. The
                // transaction's `delete` returns `NotFound` from its existence
                // check, before it writes anything. With `ifMatch` the gate above
                // has already answered an absent resource.
                match tx.delete(&resource_type, &id).await {
                    Ok(()) => Ok(BundleEntryResult::deleted()),
                    Err(StorageError::Resource(ResourceError::NotFound { .. })) => {
                        Ok(BundleEntryResult::delete_not_found())
                    }
                    Err(e) => Err(e),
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
                        let existing = tx.read(&resource_type, &id).await?;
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
                let candidate = match prepare_bundle_patch(
                    tenant,
                    &resource_type,
                    &existing,
                    entry.resource.as_ref(),
                    bundle_version,
                    validator,
                )
                .await
                {
                    Ok(candidate) => candidate,
                    Err(failure) => return Ok(*failure),
                };
                patch_update_result(tx.update(&existing, candidate).await)
            }
        }
    }

    /// Parse a FHIR URL into resource type and ID.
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

/// The open transaction's conditional search, lent to reference pinning.
struct SqliteBundleMatches<'a> {
    backend: &'a SqliteBackend,
    tenant: &'a TenantContext,
    tx: &'a mut crate::backends::sqlite::transaction::SqliteTransaction,
}

#[async_trait]
impl crate::core::transaction::BundleMatchSource for SqliteBundleMatches<'_> {
    async fn find_matches(
        &mut self,
        resource_type: &str,
        criteria: &str,
    ) -> StorageResult<Option<Vec<StoredResource>>> {
        // With search offloaded the local index is empty, so a match here
        // would be meaningless; the POST arm refuses the entry (#511).
        if self.backend.is_search_offloaded() {
            return Ok(None);
        }
        self.backend
            .find_matching_resources_in_tx(self.tenant, self.tx, resource_type, criteria)
            .await
            .map(Some)
    }
}

// ReindexSource: SQLite is a primary, so it is where resources are read from.
#[async_trait]
impl ReindexSource for SqliteBackend {
    fn with_updated_since(
        self: std::sync::Arc<Self>,
        since: chrono::DateTime<Utc>,
    ) -> StorageResult<std::sync::Arc<dyn ReindexSource>> {
        Ok(std::sync::Arc::new(SinceSqliteReindexSource {
            backend: self,
            since: reindex_since_text(since),
        }))
    }

    fn with_id_range(
        self: std::sync::Arc<Self>,
        range: ReindexIdRange,
    ) -> StorageResult<std::sync::Arc<dyn ReindexSource>> {
        Ok(std::sync::Arc::new(RangedSqliteReindexSource {
            backend: self,
            range,
        }))
    }

    async fn list_resource_types(&self, tenant: &TenantContext) -> StorageResult<Vec<String>> {
        let tenant = tenant.clone();
        self.run_read(move |conn| {
            let tenant = &tenant;
            let tenant_id = tenant.tenant_id().as_str().to_string();

            let mut stmt = conn
                .prepare(
                    "SELECT DISTINCT resource_type FROM resources WHERE tenant_id = ?1 AND is_deleted = 0",
                )
                .map_err(|e| internal_error(format!("Failed to prepare statement: {}", e)))?;

            let types: Vec<String> = stmt
                .query_map([&tenant_id], |row| row.get(0))
                .map_err(|e| internal_error(format!("Failed to query resource types: {}", e)))?
                .filter_map(|r| r.ok())
                .collect();

            Ok(types)
        })
        .await
    }

    async fn count_resources(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
    ) -> StorageResult<u64> {
        self.count(tenant, Some(resource_type)).await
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

    /// Pages by resource count and, when `max_bytes` is set, by the bytes of
    /// stored JSON the page carries: a page of ~108 KB `Provenance` resources
    /// ends at the first one that crosses the cap instead of holding ~108 MB
    /// before a single document is written (#1125). At least one resource is
    /// always returned, so the page loop advances even on a resource larger
    /// than the cap.
    async fn fetch_resources_page_capped(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        cursor: Option<&str>,
        limit: u32,
        max_bytes: u64,
    ) -> StorageResult<ResourcePage> {
        let conn = self.get_connection()?;
        fetch_reindex_page_on(&conn, tenant, resource_type, cursor, limit, max_bytes, None)
    }

    /// Whether the driver may read the page at `cursor` while the page
    /// before it is being written: always. The keyset cursor
    /// `(last_updated, id)` reads `resources` only, which a page write never
    /// touches, so the read cannot observe anything the in-flight write
    /// changes (the argument #1403 made for MongoDB); it runs on its own
    /// pooled connection under WAL, concurrent with the writer's `BEGIN
    /// IMMEDIATE`.
    fn may_prefetch_page(&self, _cursor: &str) -> bool {
        true
    }

    /// Split points over the primary key's id order (see
    /// [`crate::search::reindex_split`]): a few bounded reads, and a count
    /// only when the ids are not UUIDs.
    async fn id_range_boundaries(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        streams: usize,
        min_per_stream: u64,
    ) -> StorageResult<Vec<String>> {
        let tenant_id = tenant.tenant_id().as_str().to_string();
        let resource_type_owned = resource_type.to_string();
        crate::search::reindex_split::split_boundaries(
            streams,
            min_per_stream,
            |offset, limit, descending| {
                let tenant_id = tenant_id.clone();
                let resource_type = resource_type_owned.clone();
                async move {
                    self.run_blocking(move |conn| {
                        let sql = format!(
                            "SELECT id FROM resources \
                             WHERE tenant_id = ?1 AND resource_type = ?2 AND is_deleted = 0 \
                             ORDER BY id {} LIMIT ?3 OFFSET ?4",
                            if descending { "DESC" } else { "ASC" }
                        );
                        let mut stmt = conn.prepare(&sql).map_err(|e| {
                            internal_error(format!("Failed to prepare statement: {}", e))
                        })?;
                        let ids = stmt
                            .query_map(
                                params![tenant_id, resource_type, limit as i64, offset as i64],
                                |row| row.get::<_, String>(0),
                            )
                            .map_err(|e| internal_error(format!("Failed to read ids: {}", e)))?
                            .collect::<Result<Vec<String>, _>>()
                            .map_err(|e| internal_error(format!("Failed to read ids: {}", e)))?;
                        Ok(ids)
                    })
                    .await
                }
            },
            || self.count(tenant, Some(resource_type)),
        )
        .await
    }

    /// The page the serial fetch would return, read on a blocking thread:
    /// the driver polls an ahead fetch concurrently with the write in
    /// flight, so a synchronous read on the runtime worker would stall that
    /// write instead of overlapping it.
    async fn fetch_resources_page_ahead(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        cursor: &str,
        limit: u32,
        max_bytes: u64,
    ) -> StorageResult<Option<ResourcePage>> {
        let tenant = tenant.clone();
        let resource_type = resource_type.to_string();
        let cursor = cursor.to_string();
        self.run_blocking(move |conn| {
            fetch_reindex_page_on(
                conn,
                &tenant,
                &resource_type,
                Some(&cursor),
                limit,
                max_bytes,
                None,
            )
        })
        .await
        .map(Some)
    }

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

        let conn = self.get_connection()?;
        let tenant_id = tenant.tenant_id().as_str();
        let mut found = Vec::with_capacity(unique.len());
        for batch in unique.chunks(FETCH_BY_IDS_BATCH) {
            let placeholders = (0..batch.len())
                .map(|k| format!("?{}", k + 3))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT id, version_id, data, last_updated, fhir_version FROM resources \
                 WHERE tenant_id = ?1 AND resource_type = ?2 AND is_deleted = 0 \
                 AND id IN ({placeholders})"
            );
            let mut params: Vec<&dyn ToSql> = Vec::with_capacity(batch.len() + 2);
            params.push(&tenant_id);
            params.push(&resource_type);
            for id in batch {
                params.push(id);
            }
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| internal_error(format!("Failed to prepare statement: {}", e)))?;
            let rows = stmt
                .query_map(params.as_slice(), RawReindexRow::read)
                .map_err(|e| internal_error(format!("Failed to query resources: {}", e)))?;
            for row in rows {
                let row =
                    row.map_err(|e| internal_error(format!("Failed to read resource row: {}", e)))?;
                match row.decode(tenant, resource_type) {
                    Ok(resource) => found.push(resource),
                    // The contract has no channel for these: the scan that
                    // first met the row already reported it as skipped.
                    Err(skip) => tracing::warn!(
                        tenant = %tenant.tenant_id(),
                        resource_type,
                        resource_id = %skip.resource_id,
                        reason = %skip.reason,
                        "reindex source: stored resource row cannot be decoded; skipping it"
                    ),
                }
            }
        }
        Ok(found)
    }
}

impl SqliteBackend {
    /// Live resources of `resource_type` with an id in `range` (#1767),
    /// counted over the primary key's id bound.
    fn count_reindex_range(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        range: &ReindexIdRange,
    ) -> StorageResult<u64> {
        let conn = self.get_connection()?;
        let tenant_id = tenant.tenant_id().as_str();
        let mut params: Vec<&dyn ToSql> = vec![&tenant_id, &resource_type];
        let bounds = reindex_id_range_sql(range, None, &mut params);
        let count: i64 = conn
            .query_row(
                &reindex_id_range_count_sql(&bounds),
                params.as_slice(),
                |row| row.get(0),
            )
            .map_err(|e| internal_error(format!("Failed to count resources: {}", e)))?;
        Ok(count as u64)
    }

    /// One page of an id-range view (#1767). It walks the primary key
    /// `(tenant_id, resource_type, id)` in id order with the last id read as
    /// the cursor, so the range and the cursor are both bounds of that index
    /// and each page reads only its own rows. The unranged walk's
    /// `(last_updated, id)` order would leave the range a filter over the
    /// whole type.
    ///
    /// Ids never change, so a resource updated during the run cannot move
    /// behind the cursor. One created behind it is indexed by its own write,
    /// or, when ingest defers indexing, by the deferred rebuild that ingest
    /// schedules for its types.
    fn fetch_reindex_id_range_page(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        after_id: Option<&str>,
        limit: u32,
        max_bytes: u64,
        range: &ReindexIdRange,
    ) -> StorageResult<ResourcePage> {
        let conn = self.get_connection()?;
        fetch_reindex_id_range_page_on(
            &conn,
            tenant,
            resource_type,
            after_id,
            limit,
            max_bytes,
            range,
        )
    }

    /// One page of the `(last_updated, id)` walk — the whole type, or, with
    /// `since`, only rows stored at or after it (#945 L3). `since` is the
    /// stored text form of the floor ([`reindex_since_text`]), so the
    /// `last_updated >= ?` bound compares like for like and seeks
    /// `idx_resources_reindex (tenant_id, resource_type, last_updated, id)`
    /// instead of filtering the type; every page carries it, the first and
    /// each continuation alike. Without `since` the statements are exactly
    /// the unscoped walk's.
    fn fetch_reindex_since_page(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        cursor: Option<&str>,
        limit: u32,
        max_bytes: u64,
        since: Option<&str>,
    ) -> StorageResult<ResourcePage> {
        let conn = self.get_connection()?;
        fetch_reindex_page_on(
            &conn,
            tenant,
            resource_type,
            cursor,
            limit,
            max_bytes,
            since,
        )
    }

    /// Live resources of `resource_type` stored at or after `since` (the
    /// stored text form of the floor, #945 L3): an index range on
    /// `idx_resources_reindex`, not the full-type count.
    async fn count_reindex_since(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        since: &str,
    ) -> StorageResult<u64> {
        let tenant_id = tenant.tenant_id().as_str().to_string();
        let resource_type = resource_type.to_string();
        let since = since.to_string();
        self.run_blocking(move |conn| {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM resources \
                     WHERE tenant_id = ?1 AND resource_type = ?2 AND is_deleted = 0 \
                       AND last_updated >= ?3",
                    params![tenant_id, resource_type, since],
                    |row| row.get(0),
                )
                .or_query_error("Failed to count resources")?;
            Ok(count as u64)
        })
        .await
    }
}

/// The stored text form of a `last_updated` floor (#945 L3): the column
/// holds `Utc::now().to_rfc3339()`, whose fixed-width date-time prefix and
/// `+00:00` suffix make lexicographic order chronological order, so the
/// floor is formatted the same way and compared as text, like the keyset
/// cursor and `count_by_day`'s range.
fn reindex_since_text(since: chrono::DateTime<Utc>) -> String {
    since.to_rfc3339()
}

/// A time-scoped view of a [`SqliteBackend`] (#945 L3): its count and pages
/// read only rows whose `last_updated` is at or after `since`, in the
/// unranged walk's own `(last_updated, id)` order with its own cursor, so a
/// page of the view is the unranged page with one more index bound.
struct SinceSqliteReindexSource {
    backend: std::sync::Arc<SqliteBackend>,
    /// The floor as stored text; see [`reindex_since_text`].
    since: String,
}

#[async_trait]
impl ReindexSource for SinceSqliteReindexSource {
    async fn list_resource_types(&self, tenant: &TenantContext) -> StorageResult<Vec<String>> {
        self.backend.list_resource_types(tenant).await
    }

    async fn count_resources(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
    ) -> StorageResult<u64> {
        self.backend
            .count_reindex_since(tenant, resource_type, &self.since)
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
        self.backend.fetch_reindex_since_page(
            tenant,
            resource_type,
            cursor,
            limit,
            max_bytes,
            Some(&self.since),
        )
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

/// One id-range page on `conn` (#1767), shared by the serial fetch and the
/// ahead fetch of an id-range view (#1250).
fn fetch_reindex_id_range_page_on(
    conn: &rusqlite::Connection,
    tenant: &TenantContext,
    resource_type: &str,
    after_id: Option<&str>,
    limit: u32,
    max_bytes: u64,
    range: &ReindexIdRange,
) -> StorageResult<ResourcePage> {
    let tenant_id = tenant.tenant_id().as_str();
    let limit_param = i64::from(limit);
    let mut params: Vec<&dyn ToSql> = vec![&tenant_id, &resource_type];
    let bounds = reindex_id_range_sql(range, after_id.as_ref(), &mut params);
    params.push(&limit_param);
    let mut stmt = conn
        .prepare(&reindex_id_range_page_sql(&bounds, params.len()))
        .map_err(|e| internal_error(format!("Failed to prepare statement: {}", e)))?;
    let rows = stmt
        .query_map(params.as_slice(), RawReindexRow::read)
        .map_err(|e| internal_error(format!("Failed to query resources: {}", e)))?;
    collect_reindex_page(rows, tenant, resource_type, limit, max_bytes, "id", |row| {
        row.id.clone()
    })
}

/// Appends the `id` bounds of an id-range page or count to a statement whose
/// parameters so far are `params` (#1767): `id >= start`, `id < end` and,
/// for a continuation page, `id > after_id`. `id` compares with SQLite's
/// default `BINARY` collation, byte by byte, as [`ReindexIdRange`] does.
fn reindex_id_range_sql<'a>(
    range: &'a ReindexIdRange,
    after_id: Option<&'a &'a str>,
    params: &mut Vec<&'a dyn ToSql>,
) -> String {
    let mut sql = String::new();
    for (op, value) in [(">=", range.start.as_ref()), ("<", range.end.as_ref())] {
        if let Some(value) = value {
            params.push(value);
            sql.push_str(&format!(" AND id {op} ?{}", params.len()));
        }
    }
    if let Some(after_id) = after_id {
        params.push(after_id);
        sql.push_str(&format!(" AND id > ?{}", params.len()));
    }
    sql
}

/// The id-range count over `bounds` from [`reindex_id_range_sql`].
fn reindex_id_range_count_sql(bounds: &str) -> String {
    format!(
        "SELECT COUNT(*) FROM resources \
         WHERE tenant_id = ?1 AND resource_type = ?2 AND is_deleted = 0{bounds}"
    )
}

/// The id-range page over `bounds` from [`reindex_id_range_sql`], with the
/// page size bound to `?{limit_param}`.
fn reindex_id_range_page_sql(bounds: &str, limit_param: usize) -> String {
    format!(
        "SELECT id, version_id, data, last_updated, fhir_version FROM resources \
         WHERE tenant_id = ?1 AND resource_type = ?2 AND is_deleted = 0{bounds} \
         ORDER BY id ASC LIMIT ?{limit_param}"
    )
}

/// One page of the `(last_updated, id)` walk on `conn` from `cursor`
/// (`"last_updated|id"`), bounded by `limit` resources and, when `max_bytes`
/// is set, by bytes of stored JSON (#1125). With `since`, only rows stored
/// at or after it (#945 L3): the stored text form of the floor
/// ([`reindex_since_text`]), so the `last_updated >= ?` bound compares like
/// for like and seeks `idx_resources_reindex (tenant_id, resource_type,
/// last_updated, id)` instead of filtering the type. Without `since` the
/// statements are exactly the unscoped walk's. The serial fetch and the
/// ahead fetch share it and differ only in the thread they read on (#1250).
fn fetch_reindex_page_on(
    conn: &rusqlite::Connection,
    tenant: &TenantContext,
    resource_type: &str,
    cursor: Option<&str>,
    limit: u32,
    max_bytes: u64,
    since: Option<&str>,
) -> StorageResult<ResourcePage> {
    let tenant_id = tenant.tenant_id().as_str().to_string();

    // Parse cursor if provided (format: "last_updated|id")
    // Split on the last `|`: an id cannot contain one, but the stored
    // `last_updated` text of a corrupted row can.
    let (cursor_ts, cursor_id) = match cursor.and_then(|c| c.rsplit_once('|')) {
        Some((ts, id)) => (Some(ts.to_string()), Some(id.to_string())),
        None => (None, None),
    };

    // Build query based on whether we have a cursor
    let (mut sql, mut params): (String, Vec<Box<dyn ToSql>>) =
        if let (Some(ts), Some(id)) = (&cursor_ts, &cursor_id) {
            (
                "SELECT id, version_id, data, last_updated, fhir_version FROM resources \
             WHERE tenant_id = ?1 AND resource_type = ?2 AND is_deleted = 0 \
             AND (last_updated > ?3 OR (last_updated = ?3 AND id > ?4))"
                    .to_string(),
                vec![
                    Box::new(tenant_id.clone()) as Box<dyn ToSql>,
                    Box::new(resource_type.to_string()),
                    Box::new(ts.clone()),
                    Box::new(id.clone()),
                ],
            )
        } else {
            (
                "SELECT id, version_id, data, last_updated, fhir_version FROM resources \
             WHERE tenant_id = ?1 AND resource_type = ?2 AND is_deleted = 0"
                    .to_string(),
                vec![
                    Box::new(tenant_id.clone()) as Box<dyn ToSql>,
                    Box::new(resource_type.to_string()),
                ],
            )
        };
    if let Some(since) = since {
        params.push(Box::new(since.to_string()));
        sql.push_str(&format!(" AND last_updated >= ?{}", params.len()));
    }
    params.push(Box::new(limit as i64));
    sql.push_str(&format!(
        " ORDER BY last_updated ASC, id ASC LIMIT ?{}",
        params.len()
    ));

    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| internal_error(format!("Failed to prepare statement: {}", e)))?;

    let param_refs: Vec<&dyn ToSql> = params.iter().map(|p| p.as_ref()).collect();

    let rows = stmt
        .query_map(param_refs.as_slice(), RawReindexRow::read)
        .map_err(|e| internal_error(format!("Failed to query resources: {}", e)))?;

    // The cursor uses the stored text so the keyset comparison in the
    // SQL above sees exactly what it compares against (#1125).
    collect_reindex_page(
        rows,
        tenant,
        resource_type,
        limit,
        max_bytes,
        "id and lastUpdated",
        |row| match (&row.last_updated, &row.id) {
            (Some(last_updated), Some(id)) => Some(format!("{last_updated}|{id}")),
            _ => None,
        },
    )
}

/// Builds one reindex page from the rows of a page query, for both the
/// unranged walk and an id-range view. `cursor_of` gives the continuation
/// cursor of a row (`cursor_key` names it in the error for a full page with
/// none), and the page's cursor is that of the last row scanned.
fn collect_reindex_page(
    rows: impl Iterator<Item = rusqlite::Result<RawReindexRow>>,
    tenant: &TenantContext,
    resource_type: &str,
    limit: u32,
    max_bytes: u64,
    cursor_key: &str,
    cursor_of: impl Fn(&RawReindexRow) -> Option<String>,
) -> StorageResult<ResourcePage> {
    let mut resources = Vec::with_capacity(limit as usize);
    let mut skipped = Vec::new();
    let mut scanned = 0usize;
    let mut last_scanned: Option<String> = None;
    let mut bytes = 0u64;
    let mut capped = false;
    for row in rows {
        // A step error is the database failing, not one row being bad:
        // surface it rather than guess where the next page starts.
        let row = row.map_err(|e| internal_error(format!("Failed to read resource row: {}", e)))?;
        scanned += 1;
        // The cursor follows every row the query returned, decodable or not.
        if let Some(cursor) = cursor_of(&row) {
            last_scanned = Some(cursor);
        }
        let row_bytes = row.data.as_ref().map_or(0, |data| data.len() as u64);
        match row.decode(tenant, resource_type) {
            Ok(resource) => resources.push(resource),
            Err(skip) => {
                tracing::warn!(
                    tenant = %tenant.tenant_id(),
                    resource_type,
                    resource_id = %skip.resource_id,
                    reason = %skip.reason,
                    "reindex source: stored resource row cannot be decoded; skipping it"
                );
                skipped.push(skip);
            }
        }
        // Counted after the row is taken, so a page always carries at
        // least one resource however large it is.
        bytes = bytes.saturating_add(row_bytes);
        if max_bytes > 0 && bytes >= max_bytes && scanned < limit as usize {
            capped = true;
            break;
        }
    }

    // A full page, or one the byte cap ended early, means there may be
    // more rows, however many of them decoded: deciding on
    // `resources.len()` let one unreadable row end the pagination of its
    // whole type silently.
    let next_cursor = if limit > 0 && (capped || scanned == limit as usize) {
        Some(last_scanned.ok_or_else(|| {
            internal_error(format!(
                "Cannot page {resource_type}: no row in a full page has a readable {cursor_key}"
            ))
        })?)
    } else {
        None
    };

    Ok(ResourcePage {
        resources,
        next_cursor,
        skipped,
    })
}

/// An id-range view of a [`SqliteBackend`] (#1767): its count and pages read
/// only ids in `range`, walking the primary key rather than the unranged
/// `(last_updated, id)` order. Its cursor is the last id read.
///
/// SQLite has one writer, so ranged jobs started together mostly queue on
/// the write lock rather than run in parallel. Ranges here split a large
/// rebuild into slices that can be resumed or retried one at a time.
struct RangedSqliteReindexSource {
    backend: std::sync::Arc<SqliteBackend>,
    range: ReindexIdRange,
}

#[async_trait]
impl ReindexSource for RangedSqliteReindexSource {
    /// The ranged walk reads `resources` by primary key, which a page write
    /// never touches: the next page may always be read while this one is
    /// written (see [`SqliteBackend::may_prefetch_page`]).
    fn may_prefetch_page(&self, _cursor: &str) -> bool {
        true
    }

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
        self.backend.fetch_reindex_id_range_page(
            tenant,
            resource_type,
            cursor,
            limit,
            max_bytes,
            &self.range,
        )
    }

    /// The id-range page on a blocking thread, as the unranged ahead fetch
    /// reads its page.
    async fn fetch_resources_page_ahead(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        cursor: &str,
        limit: u32,
        max_bytes: u64,
    ) -> StorageResult<Option<ResourcePage>> {
        let tenant = tenant.clone();
        let resource_type = resource_type.to_string();
        let cursor = cursor.to_string();
        let range = self.range.clone();
        self.backend
            .run_blocking(move |conn| {
                fetch_reindex_id_range_page_on(
                    conn,
                    &tenant,
                    &resource_type,
                    Some(&cursor),
                    limit,
                    max_bytes,
                    &range,
                )
            })
            .await
            .map(Some)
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

/// Ids bound per `IN (...)` query in [`SqliteBackend::fetch_resources_by_ids`],
/// far below SQLite's bound-parameter limit.
const FETCH_BY_IDS_BATCH: usize = 500;

/// One `resources` row as the reindex source reads it, before decoding.
///
/// Every column is read leniently so a bad value becomes a
/// [`SkippedResource`] for that row instead of an error that ends the query
/// (or, as before #1125, a row that silently vanished).
struct RawReindexRow {
    id: Option<String>,
    version_id: Option<String>,
    data: Option<Vec<u8>>,
    last_updated: Option<String>,
    fhir_version: Option<String>,
}

impl RawReindexRow {
    /// Column order: `id, version_id, data, last_updated, fhir_version`.
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: column_text(row, 0),
            version_id: column_text(row, 1),
            data: match row.get_ref(2)? {
                rusqlite::types::ValueRef::Blob(bytes) | rusqlite::types::ValueRef::Text(bytes) => {
                    Some(bytes.to_vec())
                }
                _ => None,
            },
            last_updated: column_text(row, 3),
            fhir_version: column_text(row, 4),
        })
    }

    fn decode(
        self,
        tenant: &TenantContext,
        resource_type: &str,
    ) -> Result<StoredResource, SkippedResource> {
        let resource_id = self.id.unwrap_or_default();
        let skip = |reason: String| SkippedResource {
            resource_id: resource_id.clone(),
            reason,
        };
        if resource_id.is_empty() {
            return Err(skip("row has no readable id".to_string()));
        }
        let version_id = self
            .version_id
            .ok_or_else(|| skip("row has no readable versionId".to_string()))?;
        let data = self
            .data
            .ok_or_else(|| skip("row has no resource content".to_string()))?;
        let content: Value = serde_json::from_slice(&data)
            .map_err(|e| skip(format!("resource content is not valid JSON: {e}")))?;
        let last_updated = self
            .last_updated
            .ok_or_else(|| skip("row has no readable lastUpdated".to_string()))?;
        let last_modified = chrono::DateTime::parse_from_rfc3339(&last_updated)
            .map_err(|e| {
                skip(format!(
                    "lastUpdated {last_updated:?} is not a timestamp: {e}"
                ))
            })?
            .with_timezone(&Utc);
        let fhir_version = self
            .fhir_version
            .as_deref()
            .and_then(FhirVersion::from_storage)
            .unwrap_or_else(helios_fhir::FhirVersion::default_enabled);
        Ok(StoredResource::from_storage(
            resource_type.to_string(),
            resource_id.clone(),
            version_id,
            tenant.tenant_id().clone(),
            content,
            last_modified, // created_at (use last_modified as approximation)
            last_modified,
            None, // not deleted
            fhir_version,
        ))
    }
}

/// A column as text whatever its storage class, or `None` for NULL or an
/// out-of-range index.
fn column_text(row: &rusqlite::Row<'_>, index: usize) -> Option<String> {
    use rusqlite::types::ValueRef;
    match row.get_ref(index).ok()? {
        ValueRef::Null => None,
        ValueRef::Integer(v) => Some(v.to_string()),
        ValueRef::Real(v) => Some(v.to_string()),
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            Some(String::from_utf8_lossy(bytes).into_owned())
        }
    }
}

// ReindexTarget: SQLite keeps search entries in its own `search_index`
// table, so it is also a writer and can reindex itself standalone.
impl SqliteBackend {
    /// Writes one resource's search entries — dynamic extraction, contained
    /// resources, and the FTS row — on the caller's connection, so a batched
    /// reindex can put a whole page inside one transaction.
    fn write_search_entries_on(
        &self,
        conn: &rusqlite::Connection,
        tenant: &TenantContext,
        resource: &StoredResource,
    ) -> StorageResult<usize> {
        // Nothing reads this index when search is offloaded, and the matching
        // delete (`delete_search_index`) is already a no-op there, so writing
        // would only accumulate dead rows on every rebuild (#1125).
        if self.is_search_offloaded() {
            return Ok(0);
        }
        let resource_type = resource.resource_type();
        let resource_id = resource.id();
        let content = resource.content();

        // The same two halves the CRUD path uses. Every caller deletes the
        // resource's search entries (FTS row included) immediately before
        // this — without that, `$reindex` was a *destructive* operation for
        // `_text`/`_content`: the delete dropped the FTS row and nothing put
        // it back. `index_fts_content` is a bare INSERT with no
        // delete-first, so if that ordering ever changes this must become
        // delete-then-insert.
        let tenant_id = tenant.tenant_id().as_str();
        let prepared = self.prepare_index(tenant_id, resource_type, resource_id, content);
        self.write_prepared_index(
            conn,
            tenant_id,
            resource_type,
            resource_id,
            content,
            prepared,
        )
    }

    /// Writes one reindex page on the calling thread: extraction across the
    /// pool before any lock is taken (it needs no connection, and a
    /// foreground writer can slip in while it runs), then
    /// [`Self::write_reindex_page_fast`] on one pooled connection and,
    /// should that fail, a rollback and the row-by-row
    /// [`Self::write_reindex_page_rows`] on the same connection, which
    /// attributes a failure to the resource that caused it.
    fn write_reindex_page(
        &self,
        tenant_id: &str,
        resources: &[StoredResource],
    ) -> Vec<StorageResult<usize>> {
        let items: Vec<(&str, &str, &Value)> = resources
            .iter()
            .map(|r| (r.resource_type(), r.id(), r.content()))
            .collect();
        let prepared = self.prepare_index_batch(tenant_id, &items);
        let conn = match self.get_connection() {
            Ok(conn) => conn,
            // No connection says nothing about the resources: retryable, or the
            // rebuild would leave them unindexed for good (#4342).
            Err(e) => {
                let message = e.to_string();
                return resources
                    .iter()
                    .map(|_| {
                        Err(StorageError::Backend(BackendError::Unavailable {
                            backend_name: "sqlite".to_string(),
                            message: message.clone(),
                        }))
                    })
                    .collect();
            }
        };
        // A `BEGIN` that waits out `busy_timeout` behind another writer has
        // written nothing; the page comes back retryable
        // ([`reindex_page_errors`]) instead of falling to the row-by-row
        // path. Each attempt waits its own `busy_timeout`; a page given up on is
        // written only when the run ends, and stops its stream's checkpoint.
        let mut attempt = 1;
        while let Err(e) = conn.execute("BEGIN IMMEDIATE", []) {
            if attempt == REINDEX_BEGIN_ATTEMPTS || !crate::error::is_sqlite_busy_or_locked(&e) {
                return reindex_page_errors("Failed to begin reindex batch", &e, resources.len());
            }
            tracing::warn!(
                attempt,
                max_attempts = REINDEX_BEGIN_ATTEMPTS,
                "reindex page: another writer holds the database; waiting again"
            );
            attempt += 1;
        }
        match self.write_reindex_page_fast(&conn, tenant_id, resources, prepared) {
            Ok(results) => results,
            Err(e) => {
                let _ = conn.execute("ROLLBACK", []);
                tracing::warn!(
                    resource_type = resources[0].resource_type(),
                    resources = resources.len(),
                    error = %e,
                    "reindex page: set-based write failed, rewriting the page row by row"
                );
                let prepared = self.prepare_index_batch(tenant_id, &items);
                self.write_reindex_page_rows(&conn, tenant_id, resources, prepared)
            }
        }
    }

    /// The row-by-row page write every page took before the set-based one,
    /// kept as its fallback: `BEGIN IMMEDIATE`, each resource's stale
    /// entries deleted and fresh ones written in turn, `COMMIT`.
    fn write_reindex_page_rows(
        &self,
        conn: &rusqlite::Connection,
        tenant_id: &str,
        resources: &[StoredResource],
        prepared: Vec<PreparedIndex>,
    ) -> Vec<StorageResult<usize>> {
        if let Err(e) = conn.execute("BEGIN IMMEDIATE", []) {
            return reindex_page_errors("Failed to begin reindex batch", &e, resources.len());
        }
        let page_span = crate::perf::span(crate::perf::Phase::ReindexPage);
        let mut results: Vec<StorageResult<usize>> = Vec::with_capacity(resources.len());
        for (resource, prepared) in resources.iter().zip(prepared) {
            let outcome = {
                let _span = crate::perf::span(crate::perf::Phase::IndexDelete);
                self.delete_search_index(conn, tenant_id, resource.resource_type(), resource.id())
            }
            .and_then(|_| {
                self.write_prepared_index(
                    conn,
                    tenant_id,
                    resource.resource_type(),
                    resource.id(),
                    resource.content(),
                    prepared,
                )
            });
            results.push(outcome);
        }
        let commit_span = crate::perf::span(crate::perf::Phase::Commit);
        let committed = conn.execute("COMMIT", []);
        drop(commit_span);
        drop(page_span);
        if let Err(e) = committed {
            let _ = conn.execute("ROLLBACK", []);
            return reindex_page_errors("Failed to commit reindex batch", &e, resources.len());
        }
        results
    }

    /// The set-based page write: one `IMMEDIATE` transaction in which what
    /// every resource of the page shares is done once per page rather than
    /// once per resource.
    ///
    /// 1. One statement resolves the page's `resource_key`s
    ///    (`resources.rowid`), and one range probe on `idx_search_composite`
    ///    says whether any of them is indexed at all. On a deferred
    ///    bulk-submit load none is, and the per-resource DELETE — two seeks
    ///    and a `resources` subquery each — is skipped; otherwise each
    ///    indexed resource's rows go by key, FTS cleanup included, with the
    ///    triggers on.
    /// 2. Foreign-key and trigger enforcement are switched off on this
    ///    connection for the rest of the page ([`DbConfigRestore`] switches
    ///    them back on before it returns to the pool): the key map *is* the
    ///    parent-existence check, and the `search_index_fts_insert`
    ///    trigger's work is step 5.
    /// 3. The page's `search_index` rows are sorted in value-index key order
    ///    ([`cmp_index_rows`]) and written eight per statement, so each
    ///    index receives an ordered run instead of a random descent per row.
    /// 4. The `resource_fts` documents are written after the rows, with a
    ///    plain `resource_fts_map` insert: the map's primary key includes
    ///    `fts_rowid`, so the per-resource path's `OR REPLACE` never
    ///    replaced anything there, but it does open the statement journal
    ///    that makes FTS5 flush a segment per statement; without it the
    ///    page's documents are flushed once, at COMMIT.
    /// 5. One `INSERT INTO search_index_fts … SELECT` over the rows above a
    ///    rowid watermark replaces the ~6-7 trigger firings per resource —
    ///    one statement and one FTS5 segment per page.
    ///
    /// The row set and the FTS postings are identical to the row-by-row
    /// path's (checked by hashing every `search_index` row and the FTS
    /// vocabulary of a 1.29 M-row rebuild). The result has one slot per
    /// resource; a resource that vanished between fetch and write is that
    /// slot's error, as before. Any other failure is returned whole, the
    /// transaction still open, for the caller to roll back. The caller has
    /// already run `BEGIN IMMEDIATE` on `conn`.
    fn write_reindex_page_fast(
        &self,
        conn: &rusqlite::Connection,
        tenant_id: &str,
        resources: &[StoredResource],
        prepared: Vec<PreparedIndex>,
    ) -> StorageResult<Vec<StorageResult<usize>>> {
        use rusqlite::OptionalExtension;
        use rusqlite::config::DbConfig;

        let resource_type = resources[0].resource_type();
        if resources.iter().any(|r| r.resource_type() != resource_type) {
            return Err(internal_error(
                "reindex page mixes resource types".to_string(),
            ));
        }
        let _page_span = crate::perf::span(crate::perf::Phase::ReindexPage);

        // 1. The page's keys, and whether any of them is indexed.
        let mut superseded: std::collections::HashSet<String> = std::collections::HashSet::new();
        let (keys, page_has_rows) = {
            let _span = crate::perf::span(crate::perf::Phase::IndexDelete);
            let ids: Vec<&str> = resources.iter().map(|r| r.id()).collect();
            let ids_json = serde_json::to_string(&ids)
                .map_err(|e| internal_error(format!("encode page ids: {e}")))?;
            let mut keys: std::collections::HashMap<String, i64> =
                std::collections::HashMap::with_capacity(ids.len());
            let fetched_versions: std::collections::HashMap<&str, &str> =
                resources.iter().map(|r| (r.id(), r.version_id())).collect();
            let (mut min_key, mut max_key) = (i64::MAX, i64::MIN);
            let mut stmt = conn
                .prepare_cached(
                    "SELECT id, rowid, version_id, is_deleted FROM resources \
                     WHERE tenant_id = ?1 AND resource_type = ?2 \
                       AND id IN (SELECT value FROM json_each(?3))",
                )
                .map_err(|e| internal_error(format!("prepare page key lookup: {e}")))?;
            let rows = stmt
                .query_map(params![tenant_id, resource_type, ids_json], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)? != 0,
                    ))
                })
                .map_err(|e| internal_error(format!("page key lookup: {e}")))?;
            for row in rows {
                let (id, key, version_id, is_deleted) =
                    row.map_err(|e| internal_error(format!("page key row: {e}")))?;
                // Changed since the page was read: a foreground update
                // indexed the newer version inline, and a delete removed the
                // rows. Writing this page's rows would replace the newer
                // index or index a deleted resource, so the resource is left
                // as it is (counted `Ok(0)` below).
                if is_deleted || fetched_versions.get(id.as_str()) != Some(&version_id.as_str()) {
                    superseded.insert(id);
                    continue;
                }
                min_key = min_key.min(key);
                max_key = max_key.max(key);
                keys.insert(id, key);
            }
            let has_rows = !keys.is_empty()
                && conn
                    .prepare_cached(
                        "SELECT 1 FROM search_index \
                         WHERE tenant_id = ?1 AND resource_type = ?2 \
                           AND resource_key BETWEEN ?3 AND ?4 LIMIT 1",
                    )
                    .and_then(|mut s| {
                        s.query_row(params![tenant_id, resource_type, min_key, max_key], |_| {
                            Ok(())
                        })
                        .optional()
                    })
                    .map_err(|e| internal_error(format!("page index probe: {e}")))?
                    .is_some();
            (keys, has_rows)
        };

        // Stale entries of the resources that are indexed: by key, with the
        // triggers on so `search_index_fts` drops their postings.
        if page_has_rows {
            let _span = crate::perf::span(crate::perf::Phase::IndexDelete);
            for resource in resources {
                if let Some(key) = keys.get(resource.id()) {
                    self.delete_search_index_by_key(
                        conn,
                        tenant_id,
                        resource_type,
                        resource.id(),
                        *key,
                    )?;
                }
            }
        }

        // 2. Checks the page does not need, off until the guards drop.
        let fk_off = DbConfigRestore::switch_off(conn, DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY)?;
        let triggers_off =
            DbConfigRestore::switch_off(conn, DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER)?;
        let watermark: i64 = conn
            .prepare_cached("SELECT COALESCE(MAX(rowid), 0) FROM search_index")
            .and_then(|mut s| s.query_row([], |r| r.get(0)))
            .map_err(|e| internal_error(format!("search_index rowid watermark: {e}")))?;

        // 3. The rows, keyed and gathered. Contained rows (rare, and three
        //    columns wider) and the fallback rows of a failed extraction are
        //    written in place.
        let mut results: Vec<StorageResult<usize>> = Vec::with_capacity(resources.len());
        let mut page_rows: Vec<Vec<SqlValue>> = Vec::with_capacity(resources.len() * 16);
        let mut fts_docs: Vec<(&str, super::search::fts::SearchableContent)> =
            Vec::with_capacity(resources.len());
        let mut any_incomplete = false;
        for (resource, prepared) in resources.iter().zip(prepared) {
            if superseded.contains(resource.id()) {
                results.push(Ok(0));
                continue;
            }
            if prepared.incomplete {
                any_incomplete = true;
            }
            let Some(&key) = keys.get(resource.id()) else {
                results.push(Err(internal_error(format!(
                    "resource {resource_type}/{} vanished before indexing",
                    resource.id()
                ))));
                continue;
            };
            let mut count = 0usize;
            match prepared.rows {
                Ok(mut rows) => {
                    for row in rows.iter_mut() {
                        row[SqliteSearchIndexWriter::RESOURCE_KEY_PARAM_IX] = SqlValue::Int(key);
                    }
                    count += rows.len();
                    page_rows.extend(rows);
                }
                Err(e) => {
                    tracing::warn!(
                        "Dynamic extraction failed for {}/{}: {}. Using minimal fallback (_id, _lastUpdated only).",
                        resource_type,
                        resource.id(),
                        e
                    );
                    self.index_minimal_fallback(
                        conn,
                        tenant_id,
                        resource_type,
                        resource.id(),
                        resource.content(),
                    )?;
                }
            }
            for mut row in prepared.contained_rows {
                row[SqliteSearchIndexWriter::RESOURCE_KEY_PARAM_IX] = SqlValue::Int(key);
                let refs: Vec<&dyn ToSql> = row.iter().map(|v| self.sql_value_to_ref(v)).collect();
                conn.prepare_cached(SqliteSearchIndexWriter::insert_contained_sql())
                    .and_then(|mut s| s.execute(refs.as_slice()))
                    .map_err(|e| {
                        internal_error(format!(
                            "Failed to insert contained search index entry: {e}"
                        ))
                    })?;
                count += 1;
            }
            if let Some(content) = prepared.fts {
                fts_docs.push((resource.id(), content));
            }
            results.push(Ok(count));
        }

        // 4. Sorted into value-index key order, eight rows per statement.
        {
            let _span = crate::perf::span(crate::perf::Phase::IndexInsert);
            page_rows.sort_unstable_by(|a, b| cmp_index_rows(a, b));
            let (chunks, remainder) = page_rows.as_chunks::<8>();
            for chunk in chunks {
                let refs: Vec<&dyn ToSql> = chunk
                    .iter()
                    .flatten()
                    .map(|v| self.sql_value_to_ref(v))
                    .collect();
                conn.prepare_cached(SqliteSearchIndexWriter::insert_sql_rows8())
                    .and_then(|mut s| s.execute(refs.as_slice()))
                    .map_err(|e| internal_error(format!("multi-row index insert: {e}")))?;
            }
            for row in remainder {
                let refs: Vec<&dyn ToSql> = row.iter().map(|v| self.sql_value_to_ref(v)).collect();
                conn.prepare_cached(SqliteSearchIndexWriter::insert_sql())
                    .and_then(|mut s| s.execute(refs.as_slice()))
                    .map_err(|e| internal_error(format!("index insert: {e}")))?;
            }
            crate::perf::add_rows(crate::perf::Phase::IndexInsert, page_rows.len() as u64);
        }

        // 5. Full-text documents, after the rows.
        if !fts_docs.is_empty() && fts_table_exists(conn)? {
            let _span = crate::perf::span(crate::perf::Phase::Fts);
            for (resource_id, content) in fts_docs {
                conn.prepare_cached(
                    "INSERT INTO resource_fts (resource_id, resource_type, tenant_id, narrative_text, full_content)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                )
                .map_err(|e| internal_error(format!("Failed to prepare FTS insert: {e}")))?
                .execute(params![
                    resource_id,
                    resource_type,
                    tenant_id,
                    content.narrative,
                    content.full_content
                ])
                .map_err(|e| internal_error(format!("Failed to insert FTS content: {e}")))?;
                conn.prepare_cached(
                    "INSERT INTO resource_fts_map
                        (tenant_id, resource_type, resource_id, fts_rowid)
                     VALUES (?1, ?2, ?3, ?4)",
                )
                .map_err(|e| internal_error(format!("Failed to prepare FTS map insert: {e}")))?
                .execute(params![
                    tenant_id,
                    resource_type,
                    resource_id,
                    conn.last_insert_rowid()
                ])
                .map_err(|e| internal_error(format!("Failed to record FTS rowid: {e}")))?;
            }
        }

        // 6. `search_index_fts` for every row the page wrote: the insert
        //    trigger's statement, once, over the rows above the watermark.
        if search_index_fts_exists(conn)? {
            let _span = crate::perf::span(crate::perf::Phase::Fts);
            conn.prepare_cached(
                "INSERT INTO search_index_fts(rowid, text_content) \
                 SELECT rowid, COALESCE(value_string, '') || ' ' || COALESCE(value_token_display, '') \
                 FROM search_index WHERE rowid > ?1 \
                   AND (value_string IS NOT NULL OR value_token_display IS NOT NULL)",
            )
            .and_then(|mut s| s.execute(params![watermark]))
            .map_err(|e| internal_error(format!("search_index_fts page insert: {e}")))?;
        }

        if any_incomplete {
            mark_search_index_dirty_sqlite(conn, tenant_id, resource_type, None)?;
        }

        drop(triggers_off);
        drop(fk_off);
        let commit_span = crate::perf::span(crate::perf::Phase::Commit);
        conn.execute("COMMIT", [])
            .map_err(|e| internal_error(format!("Failed to commit reindex batch: {e}")))?;
        drop(commit_span);
        Ok(results)
    }
}

#[async_trait]
impl ReindexTarget for SqliteBackend {
    async fn delete_search_entries(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        resource_id: &str,
    ) -> StorageResult<u64> {
        let conn = self.get_connection()?;
        // Reuses the delete path the CRUD layer uses, so the FTS table is
        // cleaned up too and the `is_search_offloaded` guard is honored.
        self.delete_search_index(
            &conn,
            tenant.tenant_id().as_str(),
            resource_type,
            resource_id,
        )
    }

    /// Deletes the entries of several resources in one transaction, FTS rows
    /// included even when `search_index` holds none for the resource (the
    /// per-resource path only looks for FTS rows after finding index rows).
    /// Ids with no `resources` row (hard-deleted) are matched by `resource_id`
    /// in one statement per chunk: that scans, but only for orphans.
    async fn delete_search_entries_for_resources(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        resource_ids: &[String],
    ) -> StorageResult<u64> {
        if resource_ids.is_empty() || self.is_search_offloaded() {
            return Ok(0);
        }
        let conn = self.get_connection()?;
        let tenant_id = tenant.tenant_id().as_str();
        conn.execute("BEGIN IMMEDIATE", [])
            .or_query_error("Failed to begin search entry delete")?;
        let outcome = (|| -> StorageResult<u64> {
            let mut deleted = 0u64;
            let mut dangling: Vec<&str> = Vec::new();
            for id in resource_ids {
                deleted += self.delete_search_index(&conn, tenant_id, resource_type, id)?;
                self.delete_fts_rows_for(&conn, tenant_id, resource_type, id)?;
                let has_row: bool = conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM resources
                          WHERE tenant_id = ?1 AND resource_type = ?2 AND id = ?3)",
                        params![tenant_id, resource_type, id],
                        |row| row.get(0),
                    )
                    .or_query_error("Failed to look up resource row")?;
                if !has_row {
                    dangling.push(id);
                }
            }
            for chunk in dangling.chunks(500) {
                let placeholders = (3..3 + chunk.len())
                    .map(|i| format!("?{i}"))
                    .collect::<Vec<_>>()
                    .join(",");
                let mut values = vec![tenant_id, resource_type];
                values.extend(chunk.iter().copied());
                deleted += conn
                    .execute(
                        &format!(
                            "DELETE FROM search_index WHERE tenant_id = ?1 \
                             AND resource_type = ?2 AND resource_id IN ({placeholders})"
                        ),
                        rusqlite::params_from_iter(values.iter()),
                    )
                    .or_query_error("Failed to delete dangling search entries")?
                    as u64;
            }
            Ok(deleted)
        })();
        match outcome {
            Ok(deleted) => {
                conn.execute("COMMIT", [])
                    .or_query_error("Failed to commit search entry delete")?;
                Ok(deleted)
            }
            Err(e) => {
                let _ = conn.execute("ROLLBACK", []);
                Err(e)
            }
        }
    }

    /// Lists indexed resource ids in two phases behind one opaque cursor:
    /// `k:<resource_key>` walks `search_index` through the leading columns of
    /// `idx_search_composite` (contained rows share their container's key, so
    /// they surface the container id), then `f:<resource_id>` walks the ids
    /// that only have a full-text mapping. Ids can appear in both phases.
    async fn list_indexed_resource_ids_page(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        cursor: Option<&str>,
        limit: u32,
    ) -> StorageResult<(Vec<String>, Option<String>)> {
        if self.is_search_offloaded() || limit == 0 {
            return Ok((Vec::new(), None));
        }
        let conn = self.get_connection()?;
        let tenant_id = tenant.tenant_id().as_str();
        let limit = i64::from(limit);
        let mut ids: Vec<String> = Vec::new();

        let after_fts: String = match cursor {
            None => {
                let (page, last_key) =
                    list_index_ids_by_key(&conn, tenant_id, resource_type, i64::MIN, limit)?;
                ids = page;
                if let Some(key) = last_key.filter(|_| ids.len() as i64 >= limit) {
                    return Ok((ids, Some(format!("k:{key}"))));
                }
                String::new()
            }
            Some(c) if c.starts_with("k:") => {
                let key: i64 = c[2..]
                    .parse()
                    .map_err(|_| internal_error(format!("invalid listing cursor: {c}")))?;
                let (page, last_key) =
                    list_index_ids_by_key(&conn, tenant_id, resource_type, key, limit)?;
                ids = page;
                if let Some(key) = last_key.filter(|_| ids.len() as i64 >= limit) {
                    return Ok((ids, Some(format!("k:{key}"))));
                }
                String::new()
            }
            Some(c) if c.starts_with("f:") => c[2..].to_string(),
            Some(c) => return Err(internal_error(format!("invalid listing cursor: {c}"))),
        };

        if fts_table_exists(&conn)? {
            let room = limit - ids.len() as i64;
            let mut stmt = conn
                .prepare_cached(
                    "SELECT DISTINCT resource_id FROM resource_fts_map
                          WHERE tenant_id = ?1 AND resource_type = ?2 AND resource_id > ?3
                          ORDER BY resource_id LIMIT ?4",
                )
                .or_query_error("Failed to prepare FTS id listing")?;
            let rows = stmt
                .query_map(params![tenant_id, resource_type, after_fts, room], |row| {
                    row.get::<_, String>(0)
                })
                .or_query_error("Failed to list FTS ids")?;
            let page: Vec<String> = rows
                .collect::<Result<_, _>>()
                .or_query_error("Failed to read FTS ids")?;
            let full = page.len() as i64 >= room;
            let next = page.last().filter(|_| full).map(|id| format!("f:{id}"));
            ids.extend(page);
            return Ok((ids, next));
        }
        Ok((ids, None))
    }

    async fn write_search_entries(
        &self,
        tenant: &TenantContext,
        resource: &StoredResource,
    ) -> StorageResult<usize> {
        let conn = self.get_connection()?;
        self.write_search_entries_on(&conn, tenant, resource)
    }

    /// One stream: every page is an `IMMEDIATE` transaction on the one
    /// writer, so streams would only queue on the write lock. When a
    /// secondary owns search this writer no-ops, and must not cap the
    /// writer that does the work.
    fn max_streams(&self) -> usize {
        if self.is_search_offloaded() {
            usize::MAX
        } else {
            1
        }
    }

    /// The gap between pages exists for this writer's lock (#1185); an
    /// offloaded writer takes no lock.
    fn wants_page_yield(&self) -> bool {
        !self.is_search_offloaded()
    }

    /// Rebuilds a page of resources inside one IMMEDIATE transaction — the
    /// reindex-side counterpart of the #815 batch ingest. Per-resource
    /// autocommit made the fast-load rebuild (#903) run at ~50-100
    /// resources/s, giving back most of what the deferred ingest won.
    ///
    /// The page goes through [`Self::write_reindex_page_fast`] — one
    /// statement per page for what every resource of the page shares — and,
    /// should that fail, through the row-by-row path it replaced, so a
    /// failure is still attributed to the resource that caused it. All of it
    /// is blocking work (`rusqlite` plus the extraction pool), so on a
    /// multi-threaded runtime it runs under `block_in_place`: the worker is
    /// handed back to the runtime, and the driver's prefetch of the next
    /// page ([`ReindexSource::may_prefetch_page`]) overlaps with this write
    /// instead of queueing behind it on the same worker.
    async fn write_search_entries_page(
        &self,
        tenant: &TenantContext,
        resources: &[StoredResource],
    ) -> Vec<StorageResult<usize>> {
        // Same guard as `write_search_entries_on` and
        // `begin_bulk_index_rebuild`: when a secondary owns search, a
        // composite still wires this backend as a reindex writer, and the
        // page must neither extract, take the write lock, nor insert (#1125).
        if self.is_search_offloaded() {
            return resources.iter().map(|_| Ok(0)).collect();
        }
        if resources.is_empty() {
            return Vec::new();
        }
        let tenant_id = tenant.tenant_id().as_str();
        let write = || self.write_reindex_page(tenant_id, resources);
        match tokio::runtime::Handle::try_current() {
            Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(write)
            }
            _ => write(),
        }
    }

    /// Drops the large `search_index` value indexes for the duration of the
    /// run ([`super::schema::BULK_REBUILD_DROPPED_INDEXES`]; the small ones
    /// stay and are maintained inline) and builds them sorted at the end.
    /// Measured on a 72k-resource rebuild: 18.5s with every index maintained
    /// row by row, 10.7s without them plus the build at the end — and at
    /// 900k resources under a 3 GB memory cap each `CREATE INDEX` is one
    /// full scan of the table (8.3 s each, size-independent), which is why
    /// only the indexes worth a scan are dropped. Reference-counted across
    /// concurrent runs: the first one in drops, the last one out rebuilds.
    /// A process that dies inside the window is healed at the next startup
    /// by `schema::ensure_search_value_indexes`. The DROP and the CREATE
    /// run on a blocking thread: at scale the tail is minutes, and it must
    /// not hold a runtime worker for that long.
    async fn begin_bulk_index_rebuild(&self) -> StorageResult<()> {
        if self.is_search_offloaded() {
            return Ok(());
        }
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut active = BULK_INDEX_REBUILDS.lock();
            if *active == 0 {
                let conn = this.get_connection()?;
                let started = std::time::Instant::now();
                let dropped = super::schema::drop_bulk_rebuild_indexes(&conn)?;
                tracing::info!(
                    dropped,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "bulk index rebuild: large search_index value indexes dropped for the run"
                );
            }
            *active += 1;
            Ok(())
        })
        .await
        .map_err(|e| internal_error(format!("bulk index rebuild begin task failed: {e}")))?
    }

    async fn end_bulk_index_rebuild(&self) -> StorageResult<()> {
        if self.is_search_offloaded() {
            return Ok(());
        }
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut active = BULK_INDEX_REBUILDS.lock();
            *active = active.saturating_sub(1);
            if *active == 0 {
                let conn = this.get_connection()?;
                let started = std::time::Instant::now();
                let created = build_search_value_indexes(&conn)?;
                tracing::info!(
                    created,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "bulk index rebuild: search_index value indexes rebuilt"
                );
            }
            Ok(())
        })
        .await
        .map_err(|e| internal_error(format!("bulk index rebuild end task failed: {e}")))?
    }

    async fn restore_bulk_indexes(&self) -> StorageResult<()> {
        if self.is_search_offloaded() {
            return Ok(());
        }
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            let active = BULK_INDEX_REBUILDS.lock();
            // A run inside the window builds them when it leaves.
            if *active == 0 {
                build_search_value_indexes(&*this.get_connection()?)?;
            }
            Ok(())
        })
        .await
        .map_err(|e| internal_error(format!("bulk index restore task failed: {e}")))?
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
        // Offloaded: the writes above are no-ops, so clearing must be one too
        // or `$reindex` with `clearExisting` would be the only operation that
        // still touches this index.
        if self.is_search_offloaded() {
            return Ok(0);
        }
        let conn = self.get_connection()?;
        let tenant_id = tenant.tenant_id().as_str();
        let mut values = vec![tenant_id];
        let mut scope = "tenant_id = ?".to_string();
        if let Some(types) = resource_types {
            let placeholders = std::iter::repeat_n("?", types.len())
                .collect::<Vec<_>>()
                .join(",");
            scope.push_str(&format!(" AND resource_type IN ({placeholders})"));
            values.extend(types.iter().map(String::as_str));
        }

        // One transaction: a failure between the three deletes must not leave
        // `search_index` empty with FTS rows or mappings still behind (#2278).
        conn.execute("BEGIN IMMEDIATE", [])
            .or_query_error("Failed to begin clearing search index")?;
        let outcome = (|| -> StorageResult<u64> {
            let deleted = conn
                .execute(
                    &format!("DELETE FROM search_index WHERE {scope}"),
                    rusqlite::params_from_iter(values.iter()),
                )
                .or_query_error("Failed to clear search index")?;
            // An interrupted rebuild must not skip rows that are now gone
            // (#4342).
            delete_reindex_checkpoint(&conn, tenant_id)?;

            // Clear the full-text rows too, matching PostgreSQL. This is only
            // sound because `write_search_entries` above now repopulates them;
            // adding this delete on its own would have made
            // `$reindex --clear-existing` wipe `_text`/`_content` permanently.
            //
            // The returned count deliberately stays the `search_index` total —
            // callers and tests treat it as the number of index entries cleared.
            purge_fts_rows(
                &conn,
                &format!("DELETE FROM resource_fts WHERE {scope}"),
                rusqlite::params_from_iter(values.iter()),
            )?;
            // …and the rowid mapping that pointed at them (#967), or the
            // reindex would leave every resource mapped to a row that no
            // longer exists.
            conn.execute(
                &format!("DELETE FROM resource_fts_map WHERE {scope}"),
                rusqlite::params_from_iter(values.iter()),
            )
            .or_query_error("clear FTS mapping")?;
            match resource_types {
                Some(types) => {
                    for rt in types {
                        mark_search_index_dirty_sqlite(&conn, tenant_id, rt, None)?;
                    }
                }
                None => {
                    mark_search_index_dirty_sqlite(&conn, tenant_id, "*", None)?;
                }
            }
            Ok(deleted as u64)
        })();
        match outcome {
            Ok(deleted) => {
                conn.execute("COMMIT", [])
                    .or_query_error("Failed to commit clearing search index")?;
                Ok(deleted)
            }
            Err(e) => {
                let _ = conn.execute("ROLLBACK", []);
                Err(e)
            }
        }
    }

    async fn capture_dirty_index_snapshot(
        &self,
        tenant: &TenantContext,
        coverage: crate::search::ReindexCoverage<'_>,
        updated_since: Option<chrono::DateTime<Utc>>,
    ) -> Vec<i64> {
        if self.is_search_offloaded() {
            return Vec::new();
        }
        let Ok(conn) = self.get_connection() else {
            return Vec::new();
        };
        let tenant_id = tenant.tenant_id().as_str();
        let mut stmt = match conn.prepare(
            "SELECT id, resource_type, min_affected_at FROM search_index_dirty WHERE tenant_id = ?1",
        ) {
            Ok(s) => s,
            Err(error) => {
                tracing::warn!(
                    tenant = %tenant_id,
                    "Failed to prepare search_index_dirty snapshot query: {error}"
                );
                return Vec::new();
            }
        };
        let rows = match stmt.query_map(params![tenant_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        }) {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(
                    tenant = %tenant_id,
                    "Failed to query search_index_dirty snapshot: {error}"
                );
                return Vec::new();
            }
        };
        let mut ids = Vec::new();
        for row in rows {
            let Ok((id, rt, min_affected_str)) = row else {
                return Vec::new();
            };
            let type_matches = match coverage {
                crate::search::ReindexCoverage::Tenant => true,
                // A `'*'` row marks the whole tenant: only tenant coverage
                // reaches it, whatever the type list holds.
                crate::search::ReindexCoverage::Types(types) => {
                    rt != "*" && types.iter().any(|t| t == &rt)
                }
            };
            if !type_matches {
                continue;
            }
            let time_matches = match updated_since {
                None => true,
                Some(since) => min_affected_str
                    .as_deref()
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .is_some_and(|dt| dt.with_timezone(&Utc) >= since),
            };
            if time_matches {
                ids.push(id);
            }
        }
        ids
    }

    async fn clear_dirty_index_snapshot(&self, tenant: &TenantContext, ids: &[i64]) {
        if ids.is_empty() || self.is_search_offloaded() {
            return;
        }
        let Ok(conn) = self.get_connection() else {
            return;
        };
        let tenant_id = tenant.tenant_id().as_str();
        if let Err(error) = conn.execute("BEGIN IMMEDIATE", []) {
            tracing::warn!(
                tenant = %tenant_id,
                "Failed to begin search_index_dirty snapshot clear: {error}"
            );
            return;
        }
        let result = (|| -> rusqlite::Result<()> {
            let mut stmt = conn.prepare_cached(
                "DELETE FROM search_index_dirty WHERE tenant_id = ?1 AND id = ?2",
            )?;
            for &id in ids {
                stmt.execute(params![tenant_id, id])?;
            }
            Ok(())
        })();
        match result {
            Ok(()) => {
                if let Err(error) = conn.execute("COMMIT", []) {
                    let _ = conn.execute("ROLLBACK", []);
                    tracing::warn!(
                        tenant = %tenant_id,
                        "Failed to commit search_index_dirty snapshot clear: {error}"
                    );
                }
            }
            Err(error) => {
                let _ = conn.execute("ROLLBACK", []);
                tracing::warn!(
                    tenant = %tenant_id,
                    "Failed to delete search_index_dirty snapshot rows: {error}"
                );
            }
        }
    }
}

/// Appends a dirty marker to `search_index_dirty` inside the caller's active
/// transaction. Always performs an unconditional `INSERT` so the new marker ID
/// cannot be aliased to a snapshot captured by a concurrent `$reindex`.
pub(super) fn mark_search_index_dirty_sqlite(
    conn: &rusqlite::Connection,
    tenant_id: &str,
    resource_type: &str,
    min_affected_at: Option<chrono::DateTime<Utc>>,
) -> StorageResult<()> {
    let ts = min_affected_at.map(|dt| dt.to_rfc3339());
    conn.prepare_cached(
        "INSERT INTO search_index_dirty (tenant_id, resource_type, min_affected_at) \
         VALUES (?1, ?2, ?3)",
    )
    .and_then(|mut s| s.execute(params![tenant_id, resource_type, ts]))
    .map_err(|e| internal_error(format!("Failed to record search_index_dirty marker: {e}")))?;
    Ok(())
}

/// Records an unbounded dirty marker for an offloaded write without bloating
/// `search_index_dirty` across bulk offloaded loads. While `search_offloaded`
/// is enabled, local `$reindex` never clears `search_index_dirty`.
pub(super) fn mark_search_index_dirty_offloaded_sqlite(
    conn: &rusqlite::Connection,
    tenant_id: &str,
    resource_type: &str,
) -> StorageResult<()> {
    conn.prepare_cached(
        "INSERT INTO search_index_dirty (tenant_id, resource_type, min_affected_at) \
         SELECT ?1, ?2, NULL \
         WHERE NOT EXISTS ( \
             SELECT 1 FROM search_index_dirty \
             WHERE tenant_id = ?1 AND resource_type = ?2 AND min_affected_at IS NULL \
         )",
    )
    .and_then(|mut s| s.execute(params![tenant_id, resource_type]))
    .map_err(|e| {
        internal_error(format!(
            "Failed to record offloaded search_index_dirty marker: {e}"
        ))
    })?;
    Ok(())
}

/// Marks every `base` resource type affected by one or more `SearchParameter`
/// definitions (before and/or after a mutation) as dirty until a full `$reindex`.
pub(super) fn mark_search_parameter_dirty_sqlite(
    conn: &rusqlite::Connection,
    tenant_id: &str,
    resources: &[&Value],
) -> StorageResult<()> {
    let mut dirty_types: Vec<String> = Vec::new();
    for resource in resources {
        for base in crate::search::search_parameter_dirty_types(resource) {
            if base == "*" {
                return mark_search_index_dirty_sqlite(conn, tenant_id, "*", None);
            }
            if !dirty_types.iter().any(|existing| existing == &base) {
                dirty_types.push(base);
            }
        }
    }
    for rt in dirty_types {
        mark_search_index_dirty_sqlite(conn, tenant_id, &rt, None)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::history::HistoryParams;
    use crate::tenant::{TenantId, TenantPermissions};
    use crate::types::{SearchParamType, SearchParameter, SearchValue};
    use serde_json::json;
    use std::path::PathBuf;

    use crate::backends::sqlite::SqliteBackendConfig;

    fn create_test_backend() -> SqliteBackend {
        create_test_backend_with(SqliteBackendConfig::default())
    }

    /// An in-memory backend with `config`, its `data_dir` set to the workspace
    /// root `data` directory so the spec SearchParameters load.
    fn create_test_backend_with(config: SqliteBackendConfig) -> SqliteBackend {
        let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .map(|p| p.join("data"))
            .unwrap_or_else(|| PathBuf::from("data"));

        let config = SqliteBackendConfig {
            data_dir: Some(data_dir),
            ..config
        };
        let backend = SqliteBackend::with_config(":memory:", config).unwrap();
        backend.init_schema().unwrap();
        backend
    }

    fn create_test_tenant() -> TenantContext {
        TenantContext::new(
            TenantId::new("test-tenant"),
            TenantPermissions::full_access(),
        )
    }

    /// Patients with a string name, a token with a display text and a
    /// reference, so a page of them exercises the string, token, reference
    /// and both full-text indexes.
    async fn create_patients(backend: &SqliteBackend, tenant: &TenantContext, n: usize) {
        for i in 0..n {
            backend
                .create(
                    tenant,
                    "Patient",
                    json!({
                        "resourceType": "Patient",
                        "id": format!("p{i}"),
                        "name": [{"family": "Rebuildsmith", "given": ["Ann"]}],
                        "gender": "female",
                        "communication": [{"language": {"coding": [{
                            "system": "urn:ietf:bcp:47",
                            "code": "eo",
                            "display": "Esperanto"
                        }]}}],
                        "managingOrganization": {"reference": "Organization/org-1"}
                    }),
                    FhirVersion::default(),
                )
                .await
                .unwrap();
        }
    }

    fn count(backend: &SqliteBackend, sql: &str) -> i64 {
        backend
            .get_connection()
            .unwrap()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    }

    fn search_index_rows(backend: &SqliteBackend) -> i64 {
        count(
            backend,
            "SELECT count(*) FROM search_index WHERE tenant_id = 'test-tenant'",
        )
    }

    /// Rows of `search_index_fts` matching `term`: what `:text-advanced`
    /// reads (rowids only — the external-content table cannot read its
    /// content back on this schema).
    fn text_advanced_hits(backend: &SqliteBackend, term: &str) -> i64 {
        count(
            backend,
            &format!(
                "SELECT count(*) FROM (SELECT rowid FROM search_index_fts WHERE search_index_fts MATCH '{term}')"
            ),
        )
    }

    /// Documents of `resource_fts` matching `term`: what `_text` reads.
    fn text_hits(backend: &SqliteBackend, term: &str) -> i64 {
        count(
            backend,
            &format!("SELECT count(*) FROM resource_fts WHERE resource_fts MATCH '{term}'"),
        )
    }

    async fn fetch_patient_page(backend: &SqliteBackend, tenant: &TenantContext) -> ResourcePage {
        backend
            .fetch_resources_page(tenant, "Patient", None, 100)
            .await
            .unwrap()
    }

    async fn clear_patient_index(backend: &SqliteBackend, tenant: &TenantContext) {
        backend
            .clear_search_index_for_types(tenant, Some(&["Patient".to_string()]))
            .await
            .unwrap();
    }

    /// The set-based page write ends in the same rows and full-text
    /// postings as the row-by-row indexing `create` did — on a page whose
    /// resources are already indexed (rows replaced, never duplicated) and
    /// on one whose type was never indexed (the deferred bulk-submit load) —
    /// and every index the page touched answers through the search path.
    #[tokio::test]
    async fn reindex_page_write_matches_inline_indexing_fresh_and_over_existing_rows() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        create_patients(&backend, &tenant, 3).await;
        let rows = search_index_rows(&backend);
        assert!(rows > 0);
        assert_eq!(text_advanced_hits(&backend, "Esperanto"), 3);
        assert_eq!(text_hits(&backend, "Rebuildsmith"), 3);
        let page = fetch_patient_page(&backend, &tenant).await;
        assert_eq!(page.resources.len(), 3);

        // Over existing rows: replaced, not duplicated.
        let results = backend
            .write_search_entries_page(&tenant, &page.resources)
            .await;
        assert!(results.iter().all(|r| r.is_ok()), "{results:?}");
        assert_eq!(search_index_rows(&backend), rows);
        assert_eq!(text_advanced_hits(&backend, "Esperanto"), 3);
        assert_eq!(text_hits(&backend, "Rebuildsmith"), 3);
        assert_eq!(count(&backend, "SELECT count(*) FROM resource_fts_map"), 3);

        // Fresh: the type's rows cleared, then written by the page.
        clear_patient_index(&backend, &tenant).await;
        assert_eq!(search_index_rows(&backend), 0);
        assert_eq!(text_advanced_hits(&backend, "Esperanto"), 0);
        assert_eq!(text_hits(&backend, "Rebuildsmith"), 0);
        let results = backend
            .write_search_entries_page(&tenant, &page.resources)
            .await;
        assert!(results.iter().all(|r| r.is_ok()), "{results:?}");
        assert_eq!(search_index_rows(&backend), rows);
        assert_eq!(text_advanced_hits(&backend, "Esperanto"), 3);
        assert_eq!(text_hits(&backend, "Rebuildsmith"), 3);
        assert_eq!(count(&backend, "SELECT count(*) FROM resource_fts_map"), 3);
        assert_eq!(
            count(
                &backend,
                "SELECT count(*) FROM pragma_foreign_key_check('search_index')"
            ),
            0
        );

        // Through the search path.
        let hits = |name: &str,
                    param_type: SearchParamType,
                    modifier: Option<crate::types::SearchModifier>,
                    value: &str| {
            SearchQuery::new("Patient").with_parameter(SearchParameter {
                name: name.to_string(),
                param_type,
                modifier,
                values: vec![SearchValue::eq(value)],
                chain: vec![],
                components: vec![],
            })
        };
        for query in [
            hits("family", SearchParamType::String, None, "Rebuildsmith"),
            hits(
                "language",
                SearchParamType::Token,
                Some(crate::types::SearchModifier::TextAdvanced),
                "Esperanto",
            ),
            hits("_content", SearchParamType::Special, None, "Rebuildsmith"),
            hits(
                "organization",
                SearchParamType::Reference,
                None,
                "Organization/org-1",
            ),
        ] {
            let found = backend.search(&tenant, &query).await.unwrap();
            assert_eq!(found.resources.items.len(), 3, "{query:?}");
        }
    }

    /// A resource deleted between the fetch and the write is that slot's
    /// error; the rest of the page is written and committed.
    #[tokio::test]
    async fn reindex_page_reports_a_vanished_resource_and_commits_the_rest() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        create_patients(&backend, &tenant, 3).await;
        let page = fetch_patient_page(&backend, &tenant).await;
        clear_patient_index(&backend, &tenant).await;
        backend
            .get_connection()
            .unwrap()
            .execute_batch(
                "PRAGMA foreign_keys = OFF; \
                 DELETE FROM resources WHERE resource_type = 'Patient' AND id = 'p1'; \
                 PRAGMA foreign_keys = ON;",
            )
            .unwrap();

        let results = backend
            .write_search_entries_page(&tenant, &page.resources)
            .await;
        assert_eq!(results.len(), 3);
        for (resource, result) in page.resources.iter().zip(&results) {
            if resource.id() == "p1" {
                let err = result.as_ref().unwrap_err().to_string();
                assert!(err.contains("vanished"), "{err}");
            } else {
                assert!(*result.as_ref().unwrap() > 0, "{result:?}");
            }
        }
        assert_eq!(
            count(
                &backend,
                "SELECT count(*) FROM search_index WHERE resource_id = 'p1'"
            ),
            0
        );
        assert_eq!(
            count(
                &backend,
                "SELECT count(DISTINCT resource_id) FROM search_index WHERE resource_type = 'Patient'"
            ),
            2
        );
        assert_eq!(text_hits(&backend, "Rebuildsmith"), 2);
    }

    /// The page write switches triggers and foreign keys off on its
    /// connection; the guard switches them back on — on the normal exit
    /// and on an unwind — and each flag does what it says while it is off.
    #[tokio::test]
    async fn db_config_guard_restores_triggers_and_foreign_keys() {
        use rusqlite::config::DbConfig;

        let backend = create_test_backend();
        let tenant = create_test_tenant();
        create_patients(&backend, &tenant, 1).await;
        let conn = backend.get_connection().unwrap();
        let fk = |conn: &rusqlite::Connection| -> i64 {
            conn.query_row("PRAGMA foreign_keys", [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(fk(&conn), 1);
        {
            let _guard =
                DbConfigRestore::switch_off(&conn, DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY).unwrap();
            assert_eq!(fk(&conn), 0);
        }
        assert_eq!(fk(&conn), 1);
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard =
                DbConfigRestore::switch_off(&conn, DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY).unwrap();
            assert_eq!(fk(&conn), 0);
            panic!("unwind with the guard alive");
        }));
        assert!(unwound.is_err());
        assert_eq!(fk(&conn), 1);
        // A connection configured without foreign keys is left without them.
        conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        {
            let _guard =
                DbConfigRestore::switch_off(&conn, DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY).unwrap();
        }
        assert_eq!(fk(&conn), 0);
        conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();
        assert_eq!(fk(&conn), 1);

        // Foreign keys enforced again: a row for a resource that does not
        // exist is refused.
        let key: i64 = conn
            .query_row(
                "SELECT rowid FROM resources WHERE resource_type = 'Patient' AND id = 'p0'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let insert = |conn: &rusqlite::Connection, id: &str, text: &str| {
            conn.execute(
                "INSERT INTO search_index (tenant_id, resource_type, resource_id, resource_key, param_name, value_string) \
                 VALUES ('test-tenant', 'Patient', ?1, ?2, 'probe', ?3)",
                params![id, key, text],
            )
        };
        assert!(insert(&conn, "no-such-patient", "Orphan").is_err());

        // Triggers off: the FTS trigger does not fire; on again: it does.
        {
            let _guard =
                DbConfigRestore::switch_off(&conn, DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER)
                    .unwrap();
            insert(&conn, "p0", "Triggerprobeoff").unwrap();
            // Removed with the triggers still off, so the external-content
            // table never sees a delete for a row it holds no postings of
            // (FTS5 reports that as a malformed image on the next delete).
            conn.execute(
                "DELETE FROM search_index WHERE value_string = 'Triggerprobeoff'",
                [],
            )
            .unwrap();
        }
        assert_eq!(text_advanced_hits(&backend, "Triggerprobeoff"), 0);
        insert(&conn, "p0", "Triggerprobeon").unwrap();
        assert_eq!(text_advanced_hits(&backend, "Triggerprobeon"), 1);

        // And after a real page write, through the pool.
        drop(conn);
        let page = fetch_patient_page(&backend, &tenant).await;
        let results = backend
            .write_search_entries_page(&tenant, &page.resources)
            .await;
        assert!(results.iter().all(|r| r.is_ok()), "{results:?}");
        let conn = backend.get_connection().unwrap();
        assert_eq!(fk(&conn), 1);
        assert!(insert(&conn, "no-such-patient", "Orphan").is_err());
        insert(&conn, "p0", "Triggerprobeafter").unwrap();
        assert_eq!(text_advanced_hits(&backend, "Triggerprobeafter"), 1);
    }

    /// The SQLite source lets the driver read the next page while this one
    /// is written, and a multi-page run through the driver completes with
    /// every resource indexed.
    #[tokio::test]
    async fn reindex_prefetches_pages_and_completes_a_multi_page_run() {
        use crate::search::{ReindexOperation, ReindexRequest};

        let backend = std::sync::Arc::new(create_test_backend());
        let tenant = create_test_tenant();
        create_patients(&backend, &tenant, 5).await;
        assert!(backend.may_prefetch_page("2026-01-01 00:00:00.000|p1"));
        let rows = search_index_rows(&backend);
        clear_patient_index(&backend, &tenant).await;
        assert_eq!(search_index_rows(&backend), 0);

        let op = ReindexOperation::new(backend.clone(), backend.tenant_registries().clone());
        let id = op
            .start(
                tenant.clone(),
                ReindexRequest::for_types(["Patient"]).with_batch_size(2),
                None,
            )
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            if op.get_progress(&id).await.unwrap().status.is_finished() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "reindex did not finish within 60s"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let progress = op.get_progress(&id).await.unwrap();
        assert!(progress.errors.is_empty(), "{:?}", progress.errors);
        assert_eq!(progress.processed_resources, 5);
        assert_eq!(search_index_rows(&backend), rows);
        assert_eq!(text_advanced_hits(&backend, "Esperanto"), 5);
        assert_eq!(text_hits(&backend, "Rebuildsmith"), 5);
    }

    /// `cmp_index_rows` is a total order (sorting must never panic) that
    /// groups a page's rows by parameter and then by the value each index
    /// leads with.
    #[test]
    fn index_row_order_is_total_and_keyed_by_param_then_value() {
        let row = |param: &str, string: Option<&str>, number: Option<f64>, key: i64| {
            let mut row = vec![SqlValue::Null; SqliteSearchIndexWriter::COLUMNS];
            row[3] = SqlValue::String(param.to_string());
            row[5] = SqlValue::OptString(string.map(str::to_string));
            row[11] = match number {
                Some(n) => SqlValue::Float(n),
                None => SqlValue::Null,
            };
            row[24] = SqlValue::Int(key);
            row
        };
        let mut rows = vec![
            row("name", Some("b"), None, 2),
            row("age", None, Some(2.0), 1),
            row("name", Some("a"), None, 9),
            row("age", None, Some(1.5), 7),
            row("name", Some("a"), None, 3),
            row("name", None, None, 1),
        ];
        rows.sort_unstable_by(|a, b| cmp_index_rows(a, b));
        let keys: Vec<i64> = rows
            .iter()
            .map(|r| match r[24] {
                SqlValue::Int(k) => k,
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(keys, vec![7, 1, 1, 3, 9, 2]);
        for a in &rows {
            for b in &rows {
                assert_eq!(cmp_index_rows(a, b), cmp_index_rows(b, a).reverse());
            }
        }
    }

    /// A create is one transaction: when the search index cannot be written,
    /// neither the resource nor its history row survives (a create used to
    /// auto-commit each statement and left a resource with no index). The same
    /// holds for the restore of a deleted resource.
    #[tokio::test]
    async fn create_and_restore_roll_back_when_indexing_fails() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        let patient =
            |id: &str| json!({"resourceType": "Patient", "id": id, "name": [{"family": "Smith"}]});

        backend
            .create(&tenant, "Patient", patient("gone"), FhirVersion::default())
            .await
            .unwrap();
        backend.delete(&tenant, "Patient", "gone").await.unwrap();
        let counts = |conn: &rusqlite::Connection, id: &str| -> (i64, i64, i64, String) {
            conn.query_row(
                "SELECT (SELECT count(*) FROM resources WHERE id = ?1), \
                        (SELECT count(*) FROM resource_history WHERE id = ?1), \
                        (SELECT count(*) FROM search_index WHERE resource_id = ?1), \
                        COALESCE((SELECT version_id || '/' || is_deleted FROM resources WHERE id = ?1), '-')",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap()
        };
        {
            let conn = backend.get_connection().unwrap();
            conn.execute_batch(
                "CREATE TRIGGER fail_index BEFORE INSERT ON search_index \
                 BEGIN SELECT RAISE(ABORT, 'index write failed'); END;",
            )
            .unwrap();
        }
        let created = backend
            .create(&tenant, "Patient", patient("new"), FhirVersion::default())
            .await;
        assert!(created.is_err());
        let restored = backend
            .create_or_update(
                &tenant,
                "Patient",
                "gone",
                patient("gone"),
                FhirVersion::default(),
            )
            .await;
        assert!(restored.is_err());
        let conn = backend.get_connection().unwrap();
        assert_eq!(counts(&conn, "new"), (0, 0, 0, "-".to_string()));
        // The deleted resource is still deleted, at version 2, with its history.
        assert_eq!(counts(&conn, "gone"), (1, 2, 0, "2/1".to_string()));

        conn.execute_batch("DROP TRIGGER fail_index").unwrap();
        drop(conn);
        backend
            .create(&tenant, "Patient", patient("new"), FhirVersion::default())
            .await
            .unwrap();
        backend
            .create_or_update(
                &tenant,
                "Patient",
                "gone",
                patient("gone"),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        let conn = backend.get_connection().unwrap();
        assert_eq!(counts(&conn, "new").0, 1);
        assert!(counts(&conn, "new").2 > 0);
        assert_eq!(counts(&conn, "gone").3, "3/0");
        assert!(counts(&conn, "gone").2 > 0);
    }

    /// A create commits once: the statements of one create are a single
    /// `BEGIN IMMEDIATE … COMMIT`, not one commit per statement.
    #[tokio::test]
    async fn create_commits_once() {
        thread_local! {
            static STMTS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        fn record(event: rusqlite::trace::TraceEvent<'_>) {
            if let rusqlite::trace::TraceEvent::Stmt(statement, _) = event
                && let Some(sql) = statement.expanded_sql()
            {
                STMTS.with(|s| s.borrow_mut().push(sql));
            }
        }
        // A pool of one connection, so the connection traced here is the one
        // `create` gets back. With the default pool it could be handed another
        // and trace nothing (#3668).
        let backend = create_test_backend_with(SqliteBackendConfig {
            max_connections: 1,
            min_connections: 1,
            ..Default::default()
        });
        let tenant = create_test_tenant();
        let mut conn = backend.get_connection().unwrap();
        conn.trace_v2(
            rusqlite::trace::TraceEventCodes::SQLITE_TRACE_STMT,
            Some(record),
        )
        .unwrap();
        drop(conn);
        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": "one", "name": [{"family": "Smith"}]}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        // FTS5 reports its own internal statements (`-- …`), some of them while
        // the COMMIT runs, and r2d2_sqlite's checkout health check is a bare
        // `SELECT 1;`; only the application's statements count here. The search
        // extraction runs before the transaction and may load the tenant's
        // stored SearchParameters on this connection; that read is not part of
        // the write either.
        let log: Vec<String> = STMTS
            .with(|s| s.borrow().clone())
            .into_iter()
            .filter(|s| {
                !s.starts_with("--")
                    && s != "SELECT 1;"
                    && !s.starts_with(
                        "SELECT data FROM resources WHERE resource_type = 'SearchParameter'",
                    )
            })
            .collect();
        let begins = log.iter().filter(|s| s.starts_with("BEGIN")).count();
        let commits = log.iter().filter(|s| s.starts_with("COMMIT")).count();
        assert!(!log.is_empty(), "no statements traced");
        assert_eq!((begins, commits), (1, 1), "{log:?}");
        assert!(
            log.first()
                .is_some_and(|s| s.starts_with("BEGIN IMMEDIATE")),
            "{log:?}"
        );
        assert!(
            log.last().is_some_and(|s| s.starts_with("COMMIT")),
            "{log:?}"
        );
    }

    /// A write hands its search extraction to the blocking pool and yields
    /// until it is done. The extraction is held on the base registry's lock,
    /// which it reads: the write is pending instead of blocking the thread
    /// that polls it, and completes with its index once the lock is released.
    #[tokio::test]
    async fn create_yields_while_its_search_values_are_extracted() {
        let dir = tempfile::tempdir().unwrap();
        let backend = one_connection_backend(&dir);
        let tenant = create_test_tenant();
        let mut create = std::pin::pin!(backend.create(
            &tenant,
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": "yielding",
                "name": [{"family": "Offworker"}]
            }),
            FhirVersion::default(),
        ));
        {
            let _extraction_held = backend.base_registry().write();
            let mut cx = std::task::Context::from_waker(futures::task::noop_waker_ref());
            assert!(
                create.as_mut().poll(&mut cx).is_pending(),
                "the write must not finish while its extraction is held"
            );
        }
        let created = create.await.unwrap();
        assert_eq!(created.id(), "yielding");
        assert!(search_index_rows(&backend) > 0);
    }

    /// On the in-memory database a write extracts its search values on the
    /// calling thread and finishes on the first poll.
    #[tokio::test]
    async fn an_in_memory_create_does_not_yield_for_its_extraction() {
        use futures::FutureExt;

        let backend = create_test_backend();
        let tenant = create_test_tenant();
        let created = backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": "inline", "name": [{"family": "Inline"}]}),
                FhirVersion::default(),
            )
            .now_or_never()
            .expect("the write finishes on the first poll")
            .unwrap();
        assert_eq!(created.id(), "inline");
        assert!(search_index_rows(&backend) > 0);
    }

    /// A write dropped while its extraction runs stores nothing.
    #[tokio::test]
    async fn create_dropped_during_extraction_stores_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let backend = one_connection_backend(&dir);
        let tenant = create_test_tenant();
        {
            let _extraction_held = backend.base_registry().write();
            let mut create = std::pin::pin!(backend.create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": "abandoned"}),
                FhirVersion::default(),
            ));
            let mut cx = std::task::Context::from_waker(futures::task::noop_waker_ref());
            assert!(create.as_mut().poll(&mut cx).is_pending());
        }
        assert!(
            backend
                .read(&tenant, "Patient", "abandoned")
                .await
                .unwrap()
                .is_none()
        );
    }

    /// #1078: SQLite's `count_all_types` / `count_deltas_by_bucket` are real
    /// aggregates, so it opts in to `supports_type_counts`.
    #[test]
    fn test_supports_type_counts() {
        let backend = SqliteBackend::in_memory().unwrap();
        assert!(backend.supports_type_counts());
    }

    fn other_tenant() -> TenantContext {
        TenantContext::new(
            TenantId::new("other-tenant"),
            TenantPermissions::full_access(),
        )
    }

    /// #1078: an empty tenant has no newest write, and zero recent writes only
    /// when a bound was asked for.
    #[tokio::test]
    async fn test_latest_write_marker_empty_tenant() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        let marker = backend
            .latest_write_marker(&tenant, None)
            .await
            .unwrap()
            .expect("SQLite provides a marker");
        assert_eq!(
            marker,
            crate::core::WriteMarker {
                latest: None,
                recent_writes: None
            }
        );

        let since = Utc::now() - chrono::Duration::hours(1);
        let marker = backend
            .latest_write_marker(&tenant, Some(since))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(marker.latest, None);
        assert_eq!(marker.recent_writes, Some(0));
    }

    /// #1078: every committed write of the tenant — create, update, delete —
    /// changes its marker; another tenant's writes do not.
    #[tokio::test]
    async fn test_latest_write_marker_changes_on_each_write_and_is_tenant_scoped() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        let since = Some(Utc::now() - chrono::Duration::hours(1));
        let marker = || async { backend.latest_write_marker(&tenant, since).await.unwrap() };

        let empty = marker().await;

        let created = backend
            .create(&tenant, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();
        let after_create = marker().await;
        assert_ne!(after_create, empty, "a create changes the marker");
        let after_create_marker = after_create.unwrap();
        assert_eq!(after_create_marker.latest, Some(created.last_modified()));
        assert_eq!(after_create_marker.recent_writes, Some(1));

        let updated = backend
            .update(&tenant, &created, json!({"active": true}))
            .await
            .unwrap();
        let after_update = marker().await;
        assert_ne!(after_update, after_create, "an update changes the marker");
        assert_eq!(after_update.unwrap().latest, Some(updated.last_modified()));

        backend
            .delete(&tenant, "Patient", created.id())
            .await
            .unwrap();
        let after_delete = marker().await;
        assert_ne!(after_delete, after_update, "a delete changes the marker");
        assert_eq!(after_delete.unwrap().recent_writes, Some(3));

        // Another tenant's writes leave this tenant's marker alone.
        let other = other_tenant();
        backend
            .create(&other, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();
        assert_eq!(marker().await, after_delete);
        let other_marker = backend
            .latest_write_marker(&other, since)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(other_marker.recent_writes, Some(1));
    }

    /// #1078: `recent_writes` counts only the tenant's history rows at or after
    /// the bound, and stops at the cap.
    #[tokio::test]
    async fn test_latest_write_marker_recent_writes_bound_and_cap() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        let start = Utc::now() - chrono::Duration::seconds(1);

        for _ in 0..3 {
            backend
                .create(&tenant, "Patient", json!({}), FhirVersion::default())
                .await
                .unwrap();
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let bound = Utc::now();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        for _ in 0..2 {
            backend
                .create(&tenant, "Observation", json!({}), FhirVersion::default())
                .await
                .unwrap();
        }

        let recent = |since, cap| {
            let backend = &backend;
            let tenant = &tenant;
            async move {
                backend
                    .latest_write_marker_capped(tenant, Some(since), cap)
                    .await
                    .unwrap()
                    .unwrap()
                    .recent_writes
            }
        };
        assert_eq!(recent(bound, WRITE_MARKER_RECENT_CAP).await, Some(2));
        assert_eq!(recent(start, WRITE_MARKER_RECENT_CAP).await, Some(5));
        assert_eq!(recent(start, 3).await, Some(3), "capped");
        assert_eq!(
            recent(Utc::now() + chrono::Duration::hours(1), 3).await,
            Some(0)
        );

        // The trait method uses the production cap.
        let marker = backend
            .latest_write_marker(&tenant, Some(start))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(marker.recent_writes, Some(5));
    }

    /// #1767: an id-range page and count search the primary key with the
    /// range and the cursor as bounds, and the page never sorts.
    #[test]
    fn reindex_id_range_queries_search_the_primary_key() {
        let backend = create_test_backend();
        let conn = backend.get_connection().unwrap();
        let plan = |sql: &str, binds: &[&dyn ToSql]| -> Vec<String> {
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            stmt.query_map(binds, |row| row.get::<_, String>(3))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        let range = ReindexIdRange {
            start: Some("4".to_string()),
            end: Some("8".to_string()),
        };
        let (tenant, resource_type, after, limit) = ("t", "Patient", "5", 100i64);

        let mut params: Vec<&dyn ToSql> = vec![&tenant, &resource_type];
        let bounds = reindex_id_range_sql(&range, Some(&after), &mut params);
        params.push(&limit);
        let page = plan(&reindex_id_range_page_sql(&bounds, params.len()), &params);

        let mut params: Vec<&dyn ToSql> = vec![&tenant, &resource_type];
        let bounds = reindex_id_range_sql(&range, None, &mut params);
        let count = plan(&reindex_id_range_count_sql(&bounds), &params);

        for (name, details) in [("page", page), ("count", count)] {
            assert!(
                details.iter().any(|d| d.starts_with(
                    "SEARCH resources USING INDEX sqlite_autoindex_resources_1 \
                     (tenant_id=? AND resource_type=? AND id>? AND id<?)"
                )),
                "{name}: expected a primary-key search bounded on id, got {details:?}"
            );
            assert!(
                !details.iter().any(|d| d.contains("TEMP B-TREE")),
                "{name}: must not sort, got {details:?}"
            );
        }
    }

    /// #1078: both marker probes are index searches on `idx_history_updated` —
    /// never a table or full-index scan, and the newest-row probe never sorts.
    #[test]
    fn test_latest_write_marker_query_plans_use_the_history_index() {
        let backend = create_test_backend();
        let conn = backend.get_connection().unwrap();
        let plan = |sql: &str, binds: &[&dyn ToSql]| -> Vec<String> {
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            stmt.query_map(binds, |row| row.get::<_, String>(3))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        let bound = Utc::now().to_rfc3339();

        for (name, details) in [
            ("latest", plan(LATEST_WRITE_SQL, &[&"t"])),
            (
                "recent",
                plan(RECENT_WRITES_SQL, &[&"t", &bound, &WRITE_MARKER_RECENT_CAP]),
            ),
        ] {
            assert!(
                details
                    .iter()
                    .any(|d| d.starts_with("SEARCH resource_history")
                        && d.contains("idx_history_updated")),
                "{name}: expected an idx_history_updated search, got {details:?}"
            );
            assert!(
                !details
                    .iter()
                    .any(|d| d.starts_with("SCAN resource_history")),
                "{name}: must not scan resource_history, got {details:?}"
            );
            assert!(
                !details.iter().any(|d| d.contains("TEMP B-TREE")),
                "{name}: must not sort, got {details:?}"
            );
        }
    }

    /// #2107: the dashboard's bucketed history counts read only the window,
    /// from `idx_history_updated` alone — never a table row per version, and
    /// never every version of a type through `idx_history_resource` (databases
    /// below schema v45 still have it).
    #[test]
    fn test_count_deltas_query_plans_are_covered_by_the_history_index() {
        let backend = create_test_backend();
        let conn = backend.get_connection().unwrap();
        let plan = |sql: &str, binds: &[&dyn ToSql]| -> Vec<String> {
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            stmt.query_map(binds, |row| row.get::<_, String>(3))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        let bound = Utc::now().to_rfc3339();
        let grouped = count_deltas_by_type_and_bucket_sql(3);

        for (name, details) in [
            (
                "per type",
                plan(
                    COUNT_DELTAS_BY_BUCKET_SQL,
                    &[&"t", &"Patient", &bound, &3600_i64],
                ),
            ),
            (
                "grouped",
                plan(
                    &grouped,
                    &[
                        &"t",
                        &bound,
                        &3600_i64,
                        &"Patient",
                        &"Observation",
                        &"Encounter",
                    ],
                ),
            ),
        ] {
            assert!(
                details.iter().any(|d| d.starts_with(
                    "SEARCH resource_history USING COVERING INDEX idx_history_updated \
                     (tenant_id=? AND last_updated>?)"
                )),
                "{name}: expected a covering idx_history_updated range, got {details:?}"
            );
        }
    }

    fn count_rows(backend: &SqliteBackend, table: &str, tenant: &TenantContext) -> i64 {
        let conn = backend.get_connection().unwrap();
        conn.query_row(
            &format!("SELECT COUNT(*) FROM {table} WHERE tenant_id = ?1"),
            params![tenant.tenant_id().as_str()],
            |row| row.get(0),
        )
        .unwrap()
    }

    /// A reindex page whose `BEGIN IMMEDIATE` waits out `busy_timeout` behind
    /// another writer has written nothing, so every resource on it must come
    /// back `Unavailable` — the reindex driver's transient verdict, which
    /// makes the automatic retry pick the page up again. Flattened into
    /// `Internal`, a production rebuild reported 283 resources as permanent
    /// "database is locked" failures and never retried them.
    #[tokio::test]
    async fn a_busy_reindex_page_is_retryable_not_a_fault() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("reindex-busy.db");
        let backend = SqliteBackend::with_config(
            &db_path,
            SqliteBackendConfig {
                max_connections: 2,
                busy_timeout_ms: 200,
                ..Default::default()
            },
        )
        .unwrap();
        backend.init_schema().unwrap();
        let tenant = create_test_tenant();
        for i in 1..=3 {
            backend
                .create(
                    &tenant,
                    "Provenance",
                    json!({
                        "resourceType": "Provenance",
                        "id": format!("prov{i}"),
                        "target": [{"reference": "Patient/p1"}],
                        "recorded": "2026-10-26T12:00:00Z",
                        "agent": [{"who": {"reference": "Practitioner/pr1"}}]
                    }),
                    FhirVersion::default(),
                )
                .await
                .unwrap();
        }
        let page = backend
            .fetch_resources_page(&tenant, "Provenance", None, 100)
            .await
            .unwrap();
        assert_eq!(page.resources.len(), 3);

        // A raw connection outside the pool stands in for the competing
        // writer: the contended lock is SQLite's file-level write lock.
        let writer = rusqlite::Connection::open(&db_path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE;").unwrap();
        let results = backend
            .write_search_entries_page(&tenant, &page.resources)
            .await;
        writer.execute_batch("ROLLBACK;").unwrap();

        assert_eq!(results.len(), 3, "one result per resource");
        for result in &results {
            match result {
                Err(StorageError::Backend(BackendError::Unavailable { message, .. })) => {
                    assert!(
                        message.contains("Failed to begin reindex batch"),
                        "the context must survive classification: {message}"
                    );
                }
                other => panic!("a busy page must stay retryable, got {other:?}"),
            }
        }

        // One that lets go within a few waits costs the page nothing.
        writer.execute_batch("BEGIN IMMEDIATE;").unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(500));
            writer.execute_batch("ROLLBACK;").unwrap();
        });
        let results = backend
            .write_search_entries_page(&tenant, &page.resources)
            .await;
        release.join().unwrap();
        assert!(results.iter().all(Result::is_ok), "{results:?}");

        // Once the lock is free the same page goes through.
        let results = backend
            .write_search_entries_page(&tenant, &page.resources)
            .await;
        assert!(
            results.iter().all(|r| matches!(r, Ok(n) if *n > 0)),
            "{results:?}"
        );
    }

    /// #1125: on `sqlite-es` the offloaded primary is still handed to the
    /// reindex as a writer. Its delete was already a no-op there, so an
    /// unguarded write added a full set of dead `search_index` and FTS rows on
    /// every rebuild. Every write-side entry point must now leave the index
    /// exactly as it found it — rows from before the offload included.
    #[tokio::test]
    async fn reindex_writes_are_no_ops_when_search_is_offloaded() {
        let mut backend = create_test_backend();
        let tenant = create_test_tenant();
        for i in 1..=3 {
            backend
                .create(
                    &tenant,
                    "Patient",
                    json!({
                        "resourceType": "Patient",
                        "id": format!("p{i}"),
                        "name": [{"family": "Offload", "given": ["Ann"]}]
                    }),
                    FhirVersion::default(),
                )
                .await
                .unwrap();
        }
        let index_rows = count_rows(&backend, "search_index", &tenant);
        let fts_rows = count_rows(&backend, "resource_fts", &tenant);
        assert!(index_rows > 0, "precondition: the resources were indexed");
        assert!(fts_rows > 0, "precondition: the FTS rows exist");

        backend.set_search_offloaded(true);
        let page = backend
            .fetch_resources_page(&tenant, "Patient", None, 100)
            .await
            .unwrap();
        assert_eq!(page.resources.len(), 3);

        for _ in 0..2 {
            let results = backend
                .write_search_entries_page(&tenant, &page.resources)
                .await;
            assert_eq!(results.len(), 3, "one result per resource");
            assert!(results.iter().all(|r| matches!(r, Ok(0))), "{results:?}");
        }
        for resource in &page.resources {
            assert_eq!(
                backend
                    .write_search_entries(&tenant, resource)
                    .await
                    .unwrap(),
                0
            );
        }
        assert_eq!(backend.clear_search_index(&tenant).await.unwrap(), 0);

        assert_eq!(
            count_rows(&backend, "search_index", &tenant),
            index_rows,
            "offloaded reindex writes must neither add nor clear search_index rows"
        );
        assert_eq!(
            count_rows(&backend, "resource_fts", &tenant),
            fts_rows,
            "offloaded reindex writes must neither add nor clear FTS rows"
        );
    }

    /// The next page is fetched while the current one is written, standalone
    /// and on `sqlite-es` alike (#1250): the keyset read touches only
    /// `resources`, which no page write changes, and runs on its own pooled
    /// connection under WAL.
    #[tokio::test]
    async fn may_prefetch_page_standalone_and_offloaded() {
        let cursor = "2024-01-01T00:00:00Z|p1";
        let mut backend = create_test_backend();
        assert!(backend.may_prefetch_page(cursor));
        backend.set_search_offloaded(true);
        assert!(backend.may_prefetch_page(cursor));

        let ranged = std::sync::Arc::new(backend)
            .with_id_range(ReindexIdRange {
                start: None,
                end: None,
            })
            .expect("SQLite supports id ranges");
        assert!(ranged.may_prefetch_page("p1"));
    }

    /// The ahead fetch is the serial fetch on a blocking thread (#1250): the
    /// same resources, in the same order, with the same cursor, for both the
    /// unranged walk and an id-range view.
    #[tokio::test]
    async fn fetch_ahead_returns_the_page_the_serial_fetch_would() {
        fn ids(page: &ResourcePage) -> Vec<String> {
            page.resources.iter().map(|r| r.id().to_string()).collect()
        }

        let mut backend = create_test_backend();
        backend.set_search_offloaded(true);
        let tenant = create_test_tenant();
        for i in 1..=5 {
            backend
                .create(
                    &tenant,
                    "Patient",
                    json!({"resourceType": "Patient", "id": format!("p{i}")}),
                    FhirVersion::default(),
                )
                .await
                .unwrap();
        }

        let first = backend
            .fetch_resources_page_capped(&tenant, "Patient", None, 2, 0)
            .await
            .unwrap();
        let cursor = first.next_cursor.clone().expect("three more resources");
        let serial = backend
            .fetch_resources_page_capped(&tenant, "Patient", Some(&cursor), 2, 0)
            .await
            .unwrap();
        let ahead = backend
            .fetch_resources_page_ahead(&tenant, "Patient", &cursor, 2, 0)
            .await
            .unwrap()
            .expect("SQLite never declines an ahead fetch");
        assert_eq!(ids(&ahead), ids(&serial));
        assert_eq!(ids(&ahead), ["p3", "p4"]);
        assert_eq!(ahead.next_cursor, serial.next_cursor);

        let ranged = std::sync::Arc::new(backend)
            .with_id_range(ReindexIdRange {
                start: Some("p2".to_string()),
                end: None,
            })
            .expect("SQLite supports id ranges");
        let first = ranged
            .fetch_resources_page_capped(&tenant, "Patient", None, 2, 0)
            .await
            .unwrap();
        let cursor = first
            .next_cursor
            .clone()
            .expect("two more resources in range");
        let serial = ranged
            .fetch_resources_page_capped(&tenant, "Patient", Some(&cursor), 2, 0)
            .await
            .unwrap();
        let ahead = ranged
            .fetch_resources_page_ahead(&tenant, "Patient", &cursor, 2, 0)
            .await
            .unwrap()
            .expect("SQLite never declines an ahead fetch");
        assert_eq!(ids(&ahead), ids(&serial));
        assert_eq!(ids(&ahead), ["p4", "p5"]);
        assert_eq!(ahead.next_cursor, serial.next_cursor);
    }

    /// #1125: a row whose content or timestamp does not parse used to vanish
    /// from its page, and because the cursor was only emitted for a page that
    /// *decoded* to `limit` resources, it also ended the pagination of its
    /// type. It is now reported and the scan carries on past it.
    #[tokio::test]
    async fn fetch_resources_page_reports_unparseable_rows_and_keeps_paginating() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        for i in 1..=5 {
            backend
                .create(
                    &tenant,
                    "Patient",
                    json!({"resourceType": "Patient", "id": format!("p{i}")}),
                    FhirVersion::default(),
                )
                .await
                .unwrap();
        }
        {
            let conn = backend.get_connection().unwrap();
            conn.execute(
                "UPDATE resources SET data = CAST('{not json' AS BLOB) \
                 WHERE tenant_id = ?1 AND resource_type = 'Patient' AND id = 'p1'",
                params![tenant.tenant_id().as_str()],
            )
            .unwrap();
            conn.execute(
                "UPDATE resources SET last_updated = 'not-a-date' \
                 WHERE tenant_id = ?1 AND resource_type = 'Patient' AND id = 'p2'",
                params![tenant.tenant_id().as_str()],
            )
            .unwrap();
        }

        let mut decoded = Vec::new();
        let mut skipped = Vec::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0;
        loop {
            let page = backend
                .fetch_resources_page(&tenant, "Patient", cursor.as_deref(), 2)
                .await
                .unwrap();
            pages += 1;
            assert!(pages <= 5, "pagination must terminate");
            decoded.extend(page.resources.iter().map(|r| r.id().to_string()));
            skipped.extend(page.skipped);
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }

        decoded.sort();
        assert_eq!(
            decoded,
            ["p3", "p4", "p5"],
            "every decodable resource after the bad rows must still be read"
        );
        skipped.sort_by(|a, b| a.resource_id.cmp(&b.resource_id));
        let skipped_ids: Vec<&str> = skipped.iter().map(|s| s.resource_id.as_str()).collect();
        assert_eq!(skipped_ids, ["p1", "p2"]);
        assert!(skipped[0].reason.contains("JSON"), "{}", skipped[0].reason);
        assert!(
            skipped[1].reason.contains("lastUpdated"),
            "{}",
            skipped[1].reason
        );
    }

    /// #1125: `HFS_REINDEX_BATCH_BYTES` bounds a reindex page by the bytes of
    /// stored JSON it carries as well as by its resource count, so a page of
    /// large resources is not one oversized read. Under a cap only one
    /// resource fits beneath, the scan must still walk the whole type — every
    /// resource once, no resource twice — and then stop.
    #[tokio::test]
    async fn fetch_resources_page_capped_pages_one_resource_at_a_time_under_a_byte_cap() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        for i in 1..=5 {
            backend
                .create(
                    &tenant,
                    "Patient",
                    json!({
                        "resourceType": "Patient",
                        "id": format!("p{i}"),
                        "name": [{"family": "Capped"}]
                    }),
                    FhirVersion::default(),
                )
                .await
                .unwrap();
        }
        // A cap the smallest stored row already reaches on its own: whichever
        // resource a page starts with ends it.
        let cap: u64 = {
            let conn = backend.get_connection().unwrap();
            conn.query_row(
                "SELECT MIN(LENGTH(data)) FROM resources \
                 WHERE tenant_id = ?1 AND resource_type = 'Patient' AND is_deleted = 0",
                params![tenant.tenant_id().as_str()],
                |row| row.get::<_, i64>(0),
            )
            .unwrap() as u64
        };
        assert!(cap > 0, "precondition: the rows have stored bytes");

        let mut seen = Vec::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0;
        loop {
            let page = backend
                .fetch_resources_page_capped(&tenant, "Patient", cursor.as_deref(), 100, cap)
                .await
                .unwrap();
            pages += 1;
            assert!(pages <= 10, "pagination must terminate");
            assert!(
                page.resources.len() <= 1,
                "the cap admits one resource per page, got {}",
                page.resources.len()
            );
            seen.extend(page.resources.iter().map(|r| r.id().to_string()));
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }

        seen.sort();
        assert_eq!(
            seen,
            ["p1", "p2", "p3", "p4", "p5"],
            "every resource is returned exactly once across the capped pages"
        );

        // `0` is the cap switched off: the same rows come back as one page.
        let whole = backend
            .fetch_resources_page_capped(&tenant, "Patient", None, 100, 0)
            .await
            .unwrap();
        assert_eq!(whole.resources.len(), 5);
        assert!(whole.next_cursor.is_none());
    }

    /// #1125: the bytes are counted *after* the row is taken, so a resource
    /// larger than the cap is still returned. A page that refused it would be
    /// empty, and the reindex loop would either stop early or ask for the same
    /// page forever.
    #[tokio::test]
    async fn fetch_resources_page_capped_returns_a_resource_larger_than_the_cap() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        backend
            .create(
                &tenant,
                "Patient",
                json!({
                    "resourceType": "Patient",
                    "id": "big",
                    "name": [{"family": "X".repeat(20_000)}]
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": "small"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        // Two bytes: below every row, the oversized one included.
        let mut seen = Vec::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0;
        loop {
            let page = backend
                .fetch_resources_page_capped(&tenant, "Patient", cursor.as_deref(), 100, 2)
                .await
                .unwrap();
            pages += 1;
            assert!(pages <= 4, "pagination must terminate");
            if seen.len() < 2 {
                assert_eq!(
                    page.resources.len(),
                    1,
                    "page {pages} is empty: a resource over the cap was refused"
                );
            }
            seen.extend(page.resources.iter().map(|r| r.id().to_string()));
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }

        seen.sort();
        assert_eq!(seen, ["big", "small"]);
    }

    /// The SQLite writer drops its value indexes on `begin` and has every one
    /// of them back on `end`, with the rows written meanwhile indexed — the
    /// rebuild wrote them into the table only, and the sorted build picked
    /// them up.
    #[tokio::test]
    async fn bulk_index_rebuild_restores_every_value_index_and_search_works() {
        use crate::search::{ReindexOperation, ReindexRequest};

        let backend = std::sync::Arc::new(create_test_backend());
        let tenant = create_test_tenant();
        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": "p1", "name": [{"family": "Rebuild"}]}),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        let index_names = |backend: &SqliteBackend| -> Vec<String> {
            let conn = backend.get_connection().unwrap();
            let mut stmt = conn
                .prepare(
                    "SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = 'search_index' ORDER BY name",
                )
                .unwrap();
            stmt.query_map([], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        let before = index_names(&backend);
        assert!(before.len() > 2);

        // Only the large value indexes leave; the small ones and
        // `idx_search_composite` are maintained throughout.
        let dropped = super::super::schema::BULK_REBUILD_DROPPED_INDEXES;
        let kept: Vec<String> = before
            .iter()
            .filter(|n| !dropped.contains(&n.as_str()))
            .cloned()
            .collect();
        assert_eq!(kept.len(), before.len() - dropped.len());
        assert!(kept.contains(&"idx_search_composite".to_string()));
        backend.begin_bulk_index_rebuild().await.unwrap();
        assert_eq!(index_names(&backend), kept);
        // Nested run: still dropped, and the outer end is the one that rebuilds.
        backend.begin_bulk_index_rebuild().await.unwrap();
        backend.end_bulk_index_rebuild().await.unwrap();
        assert_eq!(index_names(&backend), kept);
        // A run that only restores leaves them to the one inside the window.
        backend.restore_bulk_indexes().await.unwrap();
        assert_eq!(index_names(&backend), kept);
        backend.end_bulk_index_rebuild().await.unwrap();
        assert_eq!(index_names(&backend), before);
        // Once no run is inside, it builds what a failed end left out (#4342).
        super::super::schema::drop_bulk_rebuild_indexes(&backend.get_connection().unwrap())
            .unwrap();
        backend.restore_bulk_indexes().await.unwrap();
        assert_eq!(index_names(&backend), before);

        // The whole run, through the driver, on a database whose rows were
        // written without the indexes.
        let op = ReindexOperation::new(backend.clone(), backend.tenant_registries().clone());
        let id = op
            .start(
                tenant.clone(),
                ReindexRequest::for_types(["Patient"]).with_bulk_index_rebuild(true),
                None,
            )
            .await
            .unwrap();
        // The run does its SQLite work on blocking threads, so yielding the
        // async runtime is not enough to let it finish: wait on the clock.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            if op.get_progress(&id).await.unwrap().status.is_finished() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "reindex did not finish within 60s"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let progress = op.get_progress(&id).await.unwrap();
        assert!(progress.errors.is_empty(), "{:?}", progress.errors);
        assert_eq!(index_names(&backend), before);

        let query = SearchQuery::new("Patient").with_parameter(SearchParameter {
            name: "family".to_string(),
            param_type: SearchParamType::String,
            modifier: None,
            values: vec![SearchValue::eq("Rebuild")],
            chain: vec![],
            components: vec![],
        });
        let results = backend.search(&tenant, &query).await.unwrap();
        assert_eq!(results.resources.items.len(), 1);
    }

    #[tokio::test]
    async fn test_create_and_read() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        let resource = json!({
            "resourceType": "Patient",
            "name": [{"family": "Test", "given": ["User"]}]
        });

        // Create
        let created = backend
            .create(&tenant, "Patient", resource, FhirVersion::default())
            .await
            .unwrap();
        assert_eq!(created.resource_type(), "Patient");
        assert_eq!(created.version_id(), "1");

        // Read
        let read = backend
            .read(&tenant, "Patient", created.id())
            .await
            .unwrap();
        assert!(read.is_some());
        let read = read.unwrap();
        assert_eq!(read.version_id(), "1");
    }

    #[tokio::test]
    async fn test_create_with_id() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        let resource = json!({
            "resourceType": "Patient",
            "id": "patient-123",
            "name": [{"family": "Test"}]
        });

        let created = backend
            .create(&tenant, "Patient", resource, FhirVersion::default())
            .await
            .unwrap();
        assert_eq!(created.id(), "patient-123");
    }

    #[tokio::test]
    async fn test_create_duplicate_fails() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        let resource = json!({"id": "patient-1"});
        backend
            .create(&tenant, "Patient", resource.clone(), FhirVersion::default())
            .await
            .unwrap();

        let result = backend
            .create(&tenant, "Patient", resource, FhirVersion::default())
            .await;
        assert!(matches!(
            result,
            Err(StorageError::Resource(ResourceError::AlreadyExists { .. }))
        ));
    }

    #[tokio::test]
    async fn test_read_nonexistent() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        let result = backend
            .read(&tenant, "Patient", "nonexistent")
            .await
            .unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn test_update() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create
        let resource = json!({"name": [{"family": "Original"}]});
        let created = backend
            .create(&tenant, "Patient", resource, FhirVersion::default())
            .await
            .unwrap();

        // Update
        let updated_content = json!({"name": [{"family": "Updated"}]});
        let updated = backend
            .update(&tenant, &created, updated_content)
            .await
            .unwrap();
        assert_eq!(updated.version_id(), "2");

        // Verify
        let read = backend
            .read(&tenant, "Patient", created.id())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(read.content()["name"][0]["family"], "Updated");
    }

    #[tokio::test]
    async fn test_update_version_conflict() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create
        let resource = json!({});
        let created = backend
            .create(&tenant, "Patient", resource, FhirVersion::default())
            .await
            .unwrap();

        // Update once
        let _ = backend.update(&tenant, &created, json!({})).await.unwrap();

        // Try to update with stale version
        let result = backend.update(&tenant, &created, json!({})).await;
        assert!(matches!(
            result,
            Err(StorageError::Concurrency(
                ConcurrencyError::VersionConflict { .. }
            ))
        ));
    }

    #[tokio::test]
    async fn test_delete() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create
        let resource = json!({});
        let created = backend
            .create(&tenant, "Patient", resource, FhirVersion::default())
            .await
            .unwrap();

        // Delete
        backend
            .delete(&tenant, "Patient", created.id())
            .await
            .unwrap();

        // Read should return Gone
        let result = backend.read(&tenant, "Patient", created.id()).await;
        assert!(matches!(
            result,
            Err(StorageError::Resource(ResourceError::Gone { .. }))
        ));
    }

    #[tokio::test]
    async fn test_create_or_update_new() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        let (resource, created) = backend
            .create_or_update(
                &tenant,
                "Patient",
                "new-id",
                json!({}),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        assert!(created);
        assert_eq!(resource.id(), "new-id");
        assert_eq!(resource.version_id(), "1");
    }

    #[tokio::test]
    async fn test_create_or_update_existing() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create first
        backend
            .create(
                &tenant,
                "Patient",
                json!({"id": "existing-id"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        // Update via create_or_update
        let (resource, created) = backend
            .create_or_update(
                &tenant,
                "Patient",
                "existing-id",
                json!({}),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        assert!(!created);
        assert_eq!(resource.version_id(), "2");
    }

    #[tokio::test]
    async fn test_count() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Initially empty
        assert_eq!(backend.count(&tenant, Some("Patient")).await.unwrap(), 0);

        // Create some resources
        backend
            .create(&tenant, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();
        backend
            .create(&tenant, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();
        backend
            .create(&tenant, "Observation", json!({}), FhirVersion::default())
            .await
            .unwrap();

        assert_eq!(backend.count(&tenant, Some("Patient")).await.unwrap(), 2);
        assert_eq!(
            backend.count(&tenant, Some("Observation")).await.unwrap(),
            1
        );
        assert_eq!(backend.count(&tenant, None).await.unwrap(), 3);
    }

    // ========================================================================
    // Console dashboard count_* tests
    // ========================================================================

    #[tokio::test]
    async fn test_count_by_types() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Seed a small deterministic dataset: 2 Patients, 1 Observation.
        backend
            .create(&tenant, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();
        backend
            .create(&tenant, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();
        backend
            .create(&tenant, "Observation", json!({}), FhirVersion::default())
            .await
            .unwrap();

        let counts = backend
            .count_by_types(&tenant, &["Patient", "Observation", "Encounter"])
            .await
            .unwrap();
        let map: std::collections::HashMap<String, u64> = counts.into_iter().collect();
        assert_eq!(map.get("Patient"), Some(&2));
        assert_eq!(map.get("Observation"), Some(&1));
        // A type with zero rows is ABSENT from the result, not a 0 row.
        assert!(!map.contains_key("Encounter"));
    }

    #[tokio::test]
    async fn test_count_all_types() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        backend
            .create(&tenant, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();
        backend
            .create(&tenant, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();
        backend
            .create(&tenant, "Observation", json!({}), FhirVersion::default())
            .await
            .unwrap();

        let counts = backend.count_all_types(&tenant).await.unwrap();
        let map: std::collections::HashMap<String, u64> = counts.into_iter().collect();
        assert_eq!(map.get("Patient"), Some(&2));
        assert_eq!(map.get("Observation"), Some(&1));
    }

    #[tokio::test]
    async fn test_count_by_day() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        backend
            .create(&tenant, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();
        backend
            .create(&tenant, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();

        // `since` = start of today (UTC midnight), built the same way the handler
        // does; `today` is derived from the same clock so this stays date-robust.
        let since = Utc::now()
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc();
        let today = Utc::now().date_naive();

        let rows = backend
            .count_by_day(&tenant, "Patient", since)
            .await
            .unwrap();
        let today_row = rows
            .iter()
            .find(|r| r.day == today)
            .expect("today bucket should be present");
        assert_eq!(today_row.count, 2);
    }

    /// The delta rule, straight from SQL: a create is `+1`, an update is `0` (it
    /// must not move the resource into a newer bucket — the whole point of reading
    /// history rather than `resources.last_updated`), and a delete is `-1`.
    #[tokio::test]
    async fn test_count_deltas_by_bucket() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        let first = backend
            .create(&tenant, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();
        backend
            .create(&tenant, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();
        // An update writes a v2 history row, which must contribute nothing.
        backend
            .update(&tenant, &first, json!({"active": true}))
            .await
            .unwrap();

        // A one-minute bucket, so the writes above all land in the same one.
        let since = Utc::now() - chrono::Duration::minutes(5);
        let rows = backend
            .count_deltas_by_bucket(&tenant, "Patient", since, 60)
            .await
            .unwrap();

        assert_eq!(
            rows.iter().map(|r| r.delta).sum::<i64>(),
            2,
            "two creates and one update net to +2"
        );
        assert!(
            rows.iter().all(|r| r.bucket_start.timestamp() % 60 == 0),
            "buckets are epoch-aligned to their width"
        );

        // Deleting one nets it back out.
        backend
            .delete(&tenant, "Patient", first.id())
            .await
            .unwrap();
        let rows = backend
            .count_deltas_by_bucket(&tenant, "Patient", since, 60)
            .await
            .unwrap();
        assert_eq!(rows.iter().map(|r| r.delta).sum::<i64>(), 1);

        // Buckets narrower than the window still cover it, and a bogus width is
        // rejected rather than silently dividing by zero.
        assert!(
            backend
                .count_deltas_by_bucket(&tenant, "Patient", since, 0)
                .await
                .is_err()
        );
    }

    /// #1078: the grouped `count_deltas_by_type_and_bucket` returns exactly the
    /// `(type, bucket, delta)` rows the per-type `count_deltas_by_bucket` calls
    /// return — over creates, updates and deletes in two buckets, per tenant,
    /// with a type netting to zero in a bucket and a requested type with no
    /// rows at all.
    #[tokio::test]
    async fn test_count_deltas_by_type_and_bucket_matches_per_type_calls() {
        use std::collections::BTreeSet;

        let backend = create_test_backend();
        let tenant_a = create_test_tenant();
        let tenant_b = TenantContext::new(
            TenantId::new("other-tenant"),
            TenantPermissions::full_access(),
        );
        let v = FhirVersion::default();

        // Earlier bucket, backdated below: tenant A creates two Patients
        // (updating one) and an Observation, and creates then deletes an
        // Encounter (a net zero); tenant B creates three Patients.
        let p1 = backend
            .create(&tenant_a, "Patient", json!({}), v)
            .await
            .unwrap();
        let p2 = backend
            .create(&tenant_a, "Patient", json!({}), v)
            .await
            .unwrap();
        let p1 = backend
            .update(&tenant_a, &p1, json!({"active": true}))
            .await
            .unwrap();
        let o1 = backend
            .create(&tenant_a, "Observation", json!({}), v)
            .await
            .unwrap();
        let e1 = backend
            .create(&tenant_a, "Encounter", json!({}), v)
            .await
            .unwrap();
        backend
            .delete(&tenant_a, "Encounter", e1.id())
            .await
            .unwrap();
        let mut b_patients = Vec::new();
        for _ in 0..3 {
            b_patients.push(
                backend
                    .create(&tenant_b, "Patient", json!({}), v)
                    .await
                    .unwrap(),
            );
        }
        let earlier = Utc::now() - chrono::Duration::hours(2);
        backend
            .get_connection()
            .unwrap()
            .execute(
                "UPDATE resource_history SET last_updated = ?1",
                params![earlier.to_rfc3339()],
            )
            .unwrap();

        // Current bucket: tenant A deletes a Patient, updates p1 and the
        // Observation, and creates an Observation and an Encounter; tenant B
        // deletes a Patient and creates an Observation.
        backend.delete(&tenant_a, "Patient", p2.id()).await.unwrap();
        backend
            .update(&tenant_a, &p1, json!({"active": false}))
            .await
            .unwrap();
        backend
            .update(&tenant_a, &o1, json!({"status": "final"}))
            .await
            .unwrap();
        backend
            .create(&tenant_a, "Observation", json!({}), v)
            .await
            .unwrap();
        backend
            .create(&tenant_a, "Encounter", json!({}), v)
            .await
            .unwrap();
        backend
            .delete(&tenant_b, "Patient", b_patients[0].id())
            .await
            .unwrap();
        backend
            .create(&tenant_b, "Observation", json!({}), v)
            .await
            .unwrap();

        let since = Utc::now() - chrono::Duration::hours(3);
        let bucket = 3600;
        let earlier_bucket = crate::core::bucket_floor(earlier, bucket).timestamp();
        let types = ["Patient", "Observation", "Encounter", "Condition"];

        type Row = (String, i64, i64);
        let mut grouped_by_tenant = Vec::new();
        for tenant in [&tenant_a, &tenant_b] {
            let grouped: Vec<Row> = backend
                .count_deltas_by_type_and_bucket(tenant, &types, since, bucket)
                .await
                .unwrap()
                .into_iter()
                .map(|(rt, d)| (rt, d.bucket_start.timestamp(), d.delta))
                .collect();
            let mut per_type: BTreeSet<Row> = BTreeSet::new();
            for rt in types {
                for d in backend
                    .count_deltas_by_bucket(tenant, rt, since, bucket)
                    .await
                    .unwrap()
                {
                    per_type.insert((rt.to_string(), d.bucket_start.timestamp(), d.delta));
                }
            }
            let grouped_set: BTreeSet<Row> = grouped.iter().cloned().collect();
            assert_eq!(grouped.len(), grouped_set.len(), "no duplicate rows");
            assert_eq!(grouped_set, per_type, "{}", tenant.tenant_id().as_str());
            assert!(grouped.iter().all(|(_, b, d)| b % bucket == 0 && *d != 0));
            assert!(
                grouped
                    .windows(2)
                    .all(|w| w[0].0 != w[1].0 || w[0].1 < w[1].1),
                "buckets ascend within a type"
            );
            assert!(
                !grouped.iter().any(|(rt, _, _)| rt == "Condition"),
                "a type with no rows contributes none"
            );
            grouped_by_tenant.push(grouped_set);
        }

        let net = |rows: &BTreeSet<Row>, rt: &str| -> i64 {
            rows.iter()
                .filter(|(t, _, _)| t == rt)
                .map(|(_, _, d)| d)
                .sum()
        };
        let at = |rows: &BTreeSet<Row>, rt: &str, b: i64| -> Option<i64> {
            rows.iter()
                .find(|(t, rb, _)| t == rt && *rb == b)
                .map(|(_, _, d)| *d)
        };
        let a = &grouped_by_tenant[0];
        let buckets: BTreeSet<i64> = a.iter().map(|(_, b, _)| *b).collect();
        assert!(buckets.len() >= 2, "the fixture spans two buckets: {a:?}");
        assert_eq!(at(a, "Patient", earlier_bucket), Some(2));
        assert_eq!(at(a, "Observation", earlier_bucket), Some(1));
        assert_eq!(
            at(a, "Encounter", earlier_bucket),
            None,
            "a create and delete in one bucket net to zero and are dropped"
        );
        assert_eq!(net(a, "Patient"), 1);
        assert_eq!(net(a, "Observation"), 2);
        assert_eq!(net(a, "Encounter"), 1);

        let b = &grouped_by_tenant[1];
        assert_eq!(at(b, "Patient", earlier_bucket), Some(3), "tenant-isolated");
        assert_eq!(net(b, "Patient"), 2);
        assert_eq!(net(b, "Observation"), 1);
        assert_eq!(net(b, "Encounter"), 0);

        // A duplicated type is counted once; no types means no rows; a bogus
        // width is rejected like the per-type method's.
        let twice = backend
            .count_deltas_by_type_and_bucket(&tenant_a, &["Patient", "Patient"], since, bucket)
            .await
            .unwrap();
        assert_eq!(twice.len(), a.iter().filter(|r| r.0 == "Patient").count());
        assert!(
            backend
                .count_deltas_by_type_and_bucket(&tenant_a, &[], since, bucket)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            backend
                .count_deltas_by_type_and_bucket(&tenant_a, &["Patient"], since, 0)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn test_activity_histogram() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // 3 writes for this tenant -> 3 resource_history rows.
        backend
            .create(&tenant, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();
        backend
            .create(&tenant, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();
        backend
            .create(&tenant, "Observation", json!({}), FhirVersion::default())
            .await
            .unwrap();

        let since = Utc::now()
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc();

        let cells = backend.activity_histogram(&tenant, since).await.unwrap();
        assert!(!cells.is_empty());
        // Total across returned cells equals the number of writes seeded.
        let total: u64 = cells.iter().map(|c| c.count).sum();
        assert_eq!(total, 3);
    }

    #[tokio::test]
    async fn test_count_by_tenant() {
        let backend = create_test_backend();
        let tenant_a =
            TenantContext::new(TenantId::new("tenant-a"), TenantPermissions::full_access());
        let tenant_b =
            TenantContext::new(TenantId::new("tenant-b"), TenantPermissions::full_access());
        let gone = TenantContext::new(
            TenantId::new("tenant-gone"),
            TenantPermissions::full_access(),
        );

        // tenant-a: 3 live resources plus one soft-deleted; tenant-b: 2 live.
        backend
            .create(&tenant_a, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();
        backend
            .create(&tenant_a, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();
        backend
            .create(&tenant_a, "Observation", json!({}), FhirVersion::default())
            .await
            .unwrap();
        let deleted = backend
            .create(&tenant_a, "Observation", json!({}), FhirVersion::default())
            .await
            .unwrap();
        backend
            .delete(&tenant_a, "Observation", deleted.id())
            .await
            .unwrap();
        backend
            .create(&tenant_b, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();
        backend
            .create(&tenant_b, "Observation", json!({}), FhirVersion::default())
            .await
            .unwrap();
        // A tenant whose only resource is a tombstone has no live data.
        let tombstone = backend
            .create(&gone, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();
        backend
            .delete(&gone, "Patient", tombstone.id())
            .await
            .unwrap();

        // tenant-a is registered and has data; "empty" is registered with no
        // data; tenant-b has data but was never registered.
        backend.register_tenant("tenant-a", None).await.unwrap();
        backend.register_tenant("empty", None).await.unwrap();

        // Cross-tenant admin aggregate: takes NO TenantContext. It counts live
        // resources only (the tombstones are excluded), finds tenant-b even
        // though the registry does not know it, and has no entry for a tenant
        // without live data — registered ("empty") or not ("tenant-gone").
        let map: std::collections::HashMap<String, u64> = backend
            .count_by_tenant()
            .await
            .unwrap()
            .into_iter()
            .collect();
        assert_eq!(map.get("tenant-a"), Some(&3));
        assert_eq!(map.get("tenant-b"), Some(&2));
        assert_eq!(map.get("empty"), None);
        assert_eq!(map.get("tenant-gone"), None);
        assert_eq!(map.len(), 2);

        // The registry lists registered tenants only, data or not. (Sorted
        // here: `created_at` has one-second resolution, so the two rows may
        // tie and fall back to id order.)
        let mut ids: Vec<String> = backend
            .list_tenants()
            .await
            .unwrap()
            .into_iter()
            .map(|t| t.id)
            .collect();
        ids.sort();
        assert_eq!(ids, vec!["empty".to_string(), "tenant-a".to_string()]);

        // Deregistering without a purge removes the registry row but not the
        // data, so tenant-a turns into a data-only tenant and stays counted.
        assert!(backend.deregister_tenant("tenant-a").await.unwrap());
        let after: std::collections::HashMap<String, u64> = backend
            .count_by_tenant()
            .await
            .unwrap()
            .into_iter()
            .collect();
        assert_eq!(after, map);
        let ids: Vec<String> = backend
            .list_tenants()
            .await
            .unwrap()
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(ids, vec!["empty".to_string()]);
    }

    /// #1672: SQLite discovery is its grouped live count, complete in one
    /// query. Deleted resources do not count, so a tenant left with only
    /// deleted resources is absent: a measured zero.
    #[tokio::test]
    async fn test_discover_tenants_reports_live_counts() {
        use crate::core::{CountBasis, DiscoveryCoverage, DiscoveryRequest, TenantDataEvidence};
        let backend = create_test_backend();
        let tenant_a =
            TenantContext::new(TenantId::new("tenant-a"), TenantPermissions::full_access());
        let tenant_gone = TenantContext::new(
            TenantId::new("tenant-gone"),
            TenantPermissions::full_access(),
        );

        for resource_type in ["Patient", "Patient", "Observation"] {
            backend
                .create(&tenant_a, resource_type, json!({}), FhirVersion::default())
                .await
                .unwrap();
        }
        let deleted = backend
            .create(&tenant_a, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();
        backend
            .delete(&tenant_a, "Patient", deleted.id())
            .await
            .unwrap();
        let only = backend
            .create(&tenant_gone, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();
        backend
            .delete(&tenant_gone, "Patient", only.id())
            .await
            .unwrap();

        let discovery = backend
            .discover_tenants(&DiscoveryRequest::default())
            .await
            .unwrap();
        assert_eq!(discovery.coverage, DiscoveryCoverage::Complete);
        let found: std::collections::HashMap<String, TenantDataEvidence> = discovery
            .tenants
            .into_iter()
            .map(|t| (t.id, t.evidence))
            .collect();
        assert_eq!(
            found.get("tenant-a"),
            Some(&TenantDataEvidence::Counted {
                resources: 3,
                basis: CountBasis::LiveResources,
            })
        );
        assert!(!found.contains_key("tenant-gone"));
    }

    #[test]
    fn test_is_cluster_shared() {
        let backend = create_test_backend();
        assert!(!backend.is_cluster_shared());
    }

    #[tokio::test]
    async fn test_tenant_registry_crud() {
        let backend = create_test_backend();
        assert!(backend.supports_tenant_registry());

        // Empty to start.
        assert!(backend.list_tenants().await.unwrap().is_empty());
        assert!(backend.get_tenant("acme").await.unwrap().is_none());

        // Register two tenants, one with a display name.
        let acme = backend
            .register_tenant("acme", Some("Acme Health"))
            .await
            .unwrap();
        assert_eq!(acme.id, "acme");
        assert_eq!(acme.display_name.as_deref(), Some("Acme Health"));
        assert!(!acme.created_at.is_empty());
        backend.register_tenant("beta", None).await.unwrap();

        let all = backend.list_tenants().await.unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(backend.get_tenant("acme").await.unwrap(), Some(acme));

        // Duplicate registration is an error (handler pre-checks for 409).
        assert!(backend.register_tenant("acme", None).await.is_err());

        // Deregister removes the row; second call reports nothing removed.
        assert!(backend.deregister_tenant("beta").await.unwrap());
        assert!(!backend.deregister_tenant("beta").await.unwrap());
        assert_eq!(backend.list_tenants().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn test_purge_tenant_data() {
        let backend = create_test_backend();
        let acme = TenantContext::new(TenantId::new("acme"), TenantPermissions::full_access());
        let other = TenantContext::new(TenantId::new("other"), TenantPermissions::full_access());

        for _ in 0..3 {
            backend
                .create(&acme, "Patient", json!({}), FhirVersion::default())
                .await
                .unwrap();
        }
        let tombstone = backend
            .create(&acme, "Observation", json!({}), FhirVersion::default())
            .await
            .unwrap();
        backend
            .delete(&acme, "Observation", tombstone.id())
            .await
            .unwrap();
        backend
            .create(&other, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();

        let live: std::collections::HashMap<String, u64> = backend
            .count_by_tenant()
            .await
            .unwrap()
            .into_iter()
            .collect();
        assert_eq!(live.get("acme"), Some(&3));

        // Purge removes acme's data only. The number it reports counts every
        // current row, the tombstone included, so it is NOT the live count and
        // must not be used as a delta against `count_by_tenant` (#1827).
        let removed = backend.purge_tenant_data("acme").await.unwrap();
        assert_eq!(removed, 4);

        let counts: std::collections::HashMap<String, u64> = backend
            .count_by_tenant()
            .await
            .unwrap()
            .into_iter()
            .collect();
        assert_eq!(counts.get("acme"), None);
        assert_eq!(counts.get("other"), Some(&1));
    }

    /// Every table carrying a `tenant_id` column, excluding FTS5 shadow tables.
    fn tenant_id_tables(conn: &rusqlite::Connection) -> Vec<String> {
        let mut stmt = conn
            .prepare(
                "SELECT m.name FROM sqlite_master m, pragma_table_info(m.name) p
                 WHERE m.type = 'table' AND p.name = 'tenant_id'
                 ORDER BY m.name",
            )
            .unwrap();
        stmt.query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|r| r.unwrap())
            .filter(|n| !n.starts_with("resource_fts_") || n == "resource_fts_map")
            .collect()
    }

    /// Seeds one row per bulk-state table for `tenant` with raw INSERTs.
    fn seed_bulk_state(conn: &rusqlite::Connection, tenant: &str) {
        let now = "2026-01-01T00:00:00Z";
        let sub = ("sub", "s1");
        conn.execute(
            "INSERT INTO bulk_submissions (tenant_id, submitter, submission_id, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?4)",
            params![tenant, sub.0, sub.1, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO bulk_manifests (tenant_id, submitter, submission_id, manifest_id, added_at)
             VALUES (?1, ?2, ?3, 'm1', ?4)",
            params![tenant, sub.0, sub.1, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO bulk_entry_results
               (tenant_id, submitter, submission_id, manifest_id, line_number, resource_type, outcome)
             VALUES (?1, ?2, ?3, 'm1', 1, 'Patient', 'created')",
            params![tenant, sub.0, sub.1],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO bulk_manifest_file_progress
               (tenant_id, submitter, submission_id, manifest_id, file_url, updated_at)
             VALUES (?1, ?2, ?3, 'm1', 'u', ?4)",
            params![tenant, sub.0, sub.1, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO bulk_submission_changes
               (tenant_id, submitter, submission_id, change_id, manifest_id, change_type,
                resource_type, resource_id, new_version, previous_content, changed_at)
             VALUES (?1, ?2, ?3, 'c1', 'm1', 'update', 'Patient', 'p1', '2', X'7B7D', ?4)",
            params![tenant, sub.0, sub.1, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO bulk_submit_files
               (tenant_id, submitter, submission_id, file_type, file_path, created_at)
             VALUES (?1, ?2, ?3, 'output', 'f', ?4)",
            params![tenant, sub.0, sub.1, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO secondary_sync_failures
               (tenant_id, resource_type, resource_id, backend_id, operation,
                first_failed_at, last_failed_at, last_error)
             VALUES (?1, 'Patient', 'p1', 'es', 'create', ?2, ?2, 'boom')",
            params![tenant, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO subscription_authority (tenant_id, subscription_id, data, recorded_at)
             VALUES (?1, 's1', '{}', ?2)",
            params![tenant, now],
        )
        .unwrap();
        let job = format!("job-{tenant}");
        conn.execute(
            "INSERT INTO bulk_export_jobs (id, tenant_id, level, request_json, transaction_time)
             VALUES (?1, ?2, 'system', '{}', ?3)",
            params![job, tenant, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO bulk_export_progress (job_id, resource_type) VALUES (?1, 'Patient')",
            params![job],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO bulk_export_files (job_id, resource_type, file_path)
             VALUES (?1, 'Patient', 'f')",
            params![job],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO search_index_dirty (tenant_id, resource_type, min_affected_at)
             VALUES (?1, 'Patient', NULL)",
            params![tenant],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO search_reindex_checkpoints (tenant_id, run_id, scope, progress)
             VALUES (?1, 'run', '{}', '{}')",
            params![tenant],
        )
        .unwrap();
    }

    /// Clearing the index of any type, or purging a type, removes what an
    /// interrupted rebuild would skip, so its checkpoint goes too (#4342).
    #[tokio::test]
    async fn clearing_the_index_or_purging_a_type_drops_the_reindex_checkpoint() {
        let backend = create_test_backend();
        let acme = TenantContext::new(TenantId::new("acme"), TenantPermissions::full_access());
        let checkpoints = |tenant: &str| {
            count_tenant_rows(
                &backend.get_connection().unwrap(),
                "search_reindex_checkpoints",
                tenant,
            )
        };
        seed_bulk_state(&backend.get_connection().unwrap(), "acme");
        seed_bulk_state(&backend.get_connection().unwrap(), "other");

        backend
            .clear_search_index_for_types(&acme, Some(&["Patient".to_string()]))
            .await
            .unwrap();
        assert_eq!(checkpoints("acme"), 0);

        backend
            .get_connection()
            .unwrap()
            .execute(
                "INSERT INTO search_reindex_checkpoints (tenant_id, run_id, scope, progress)
                 VALUES ('acme', 'run', '{}', '{}')",
                [],
            )
            .unwrap();
        backend.purge_all(&acme, "Observation").await.unwrap();
        assert_eq!(checkpoints("acme"), 0);
        assert_eq!(checkpoints("other"), 1, "another tenant's is untouched");
    }

    fn count_tenant_rows(conn: &rusqlite::Connection, table: &str, tenant: &str) -> i64 {
        conn.query_row(
            &format!("SELECT COUNT(*) FROM {table} WHERE tenant_id = ?1"),
            params![tenant],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// Schema-driven (#2279): every table with a `tenant_id` column must hold a
    /// row for the tenant before the purge (so a new table cannot be forgotten
    /// in the seed) and none after it, while the other tenant is untouched.
    #[tokio::test]
    async fn test_purge_tenant_data_empties_every_tenant_id_table() {
        let backend = create_test_backend();
        let acme = TenantContext::new(TenantId::new("acme"), TenantPermissions::full_access());
        let other = TenantContext::new(TenantId::new("other"), TenantPermissions::full_access());
        for t in [&acme, &other] {
            backend
                .create(
                    t,
                    "Patient",
                    json!({"name": [{"family": "Smith"}]}),
                    FhirVersion::default(),
                )
                .await
                .unwrap();
        }
        {
            let conn = backend.get_connection().unwrap();
            seed_bulk_state(&conn, "acme");
            seed_bulk_state(&conn, "other");
        }

        let tables = tenant_id_tables(&backend.get_connection().unwrap());
        // Guard against the enumeration silently returning nothing.
        for expected in [
            "resources",
            "bulk_submissions",
            "bulk_export_jobs",
            "secondary_sync_failures",
        ] {
            assert!(
                tables.iter().any(|t| t == expected),
                "missing {expected}: {tables:?}"
            );
        }
        // Tables the seeds above cannot reach through plain INSERTs: populated
        // by the resource create path or by their own hooks / virtual-table logic.
        let not_seeded_here = [
            "resource_fts",
            "resource_fts_map",
            "search_index",
            "bulk_provider_submissions",
            "sof_terminology_tables",
            "sof_terminology_refs",
        ];
        {
            let conn = backend.get_connection().unwrap();
            for t in tables
                .iter()
                .filter(|t| !not_seeded_here.contains(&t.as_str()))
            {
                assert!(
                    count_tenant_rows(&conn, t, "acme") > 0,
                    "table {t} has tenant_id but the test does not seed it"
                );
            }
        }

        backend.purge_tenant_data("acme").await.unwrap();

        let conn = backend.get_connection().unwrap();
        for t in &tables {
            assert_eq!(
                count_tenant_rows(&conn, t, "acme"),
                0,
                "{t} kept rows after purge"
            );
        }
        for t in [
            "bulk_submissions",
            "bulk_submission_changes",
            "bulk_export_jobs",
            "secondary_sync_failures",
        ] {
            assert_eq!(
                count_tenant_rows(&conn, t, "other"),
                1,
                "{t} lost the other tenant's row"
            );
        }
        for t in ["bulk_export_progress", "bulk_export_files"] {
            let n: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {t}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(n, 1, "{t} should only keep the other tenant's job");
        }
    }

    /// Same purge with foreign-key enforcement off: the explicit child deletes
    /// must not rely on `ON DELETE CASCADE`.
    #[tokio::test]
    async fn test_purge_tenant_data_bulk_state_without_foreign_keys() {
        let backend = create_test_backend();
        let acme = TenantContext::new(TenantId::new("acme"), TenantPermissions::full_access());
        backend
            .create(&acme, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();
        {
            let conn = backend.get_connection().unwrap();
            seed_bulk_state(&conn, "acme");
            conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        }
        backend.purge_tenant_data("acme").await.unwrap();
        let conn = backend.get_connection().unwrap();
        for t in [
            "bulk_entry_results",
            "bulk_manifest_file_progress",
            "bulk_submit_files",
            "bulk_manifests",
        ] {
            assert_eq!(count_tenant_rows(&conn, t, "acme"), 0, "{t}");
        }
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM bulk_export_files", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0);
    }

    /// Single-resource purge erases that resource's retained pre-update body
    /// (#2279) and leaves other resources' change rows alone.
    #[tokio::test]
    async fn test_purge_resource_clears_previous_content() {
        let backend = create_test_backend();
        let acme = TenantContext::new(TenantId::new("acme"), TenantPermissions::full_access());
        let created = backend
            .create(&acme, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();
        let id = created.id().to_string();
        {
            let conn = backend.get_connection().unwrap();
            seed_bulk_state(&conn, "acme");
            conn.execute(
                "UPDATE bulk_submission_changes SET resource_id = ?1",
                params![id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO bulk_submission_changes
                   (tenant_id, submitter, submission_id, change_id, manifest_id, change_type,
                    resource_type, resource_id, new_version, previous_content, changed_at)
                 VALUES ('acme', 'sub', 's1', 'c2', 'm1', 'update', 'Patient', 'other-id', '2', X'7B7D', 'now')",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE secondary_sync_failures SET resource_id = ?1",
                params![id],
            )
            .unwrap();
        }
        backend.purge(&acme, "Patient", &id).await.unwrap();

        let conn = backend.get_connection().unwrap();
        let nulls: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM bulk_submission_changes
                 WHERE resource_id = ?1 AND previous_content IS NULL",
                params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(nulls, 1);
        let kept: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM bulk_submission_changes
                 WHERE resource_id = 'other-id' AND previous_content IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(kept, 1);
        assert_eq!(
            count_tenant_rows(&conn, "secondary_sync_failures", "acme"),
            0
        );
    }

    /// A file-backed backend whose pool has exactly one connection, so a
    /// thread that checks that connection out leaves every other caller
    /// waiting in `pool.get()` (#1827). File-backed rather than `:memory:`
    /// because the shared-cache in-memory URI is inert on some builds (#787).
    /// The acquire timeout is the red phase's only cost: on code that acquires
    /// on the runtime thread, the gate tests below block for this long and
    /// then fail.
    fn one_connection_backend(dir: &tempfile::TempDir) -> SqliteBackend {
        let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .map(|p| p.join("data"))
            .unwrap_or_else(|| PathBuf::from("data"));
        let backend = SqliteBackend::with_config(
            dir.path().join("one-connection.db"),
            SqliteBackendConfig {
                max_connections: 1,
                min_connections: 1,
                connection_timeout_ms: 3_000,
                data_dir: Some(data_dir),
                ..Default::default()
            },
        )
        .unwrap();
        backend.init_schema().unwrap();
        backend
    }

    /// Checks out the pool's only connection on a separate std thread and
    /// keeps it until the returned sender fires (or is dropped, so a failing
    /// test cannot leave the thread parked).
    fn hold_only_connection(
        backend: &SqliteBackend,
    ) -> (std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>) {
        let pool = backend.pool();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let conn = pool.get().expect("holder acquires the only connection");
            held_tx.send(()).unwrap();
            let _ = release_rx.recv();
            drop(conn);
        });
        held_rx
            .recv()
            .expect("holder signals that it holds the connection");
        assert_eq!(backend.pool().state().idle_connections, 0);
        (release_tx, holder)
    }

    /// #1827: with the pool's only connection held elsewhere, `count_by_tenant`
    /// must wait for it on a blocking thread, leaving the (single) runtime
    /// thread free to poll other futures. The heartbeat is what releases the
    /// connection, so the count can only succeed if the heartbeat ran while it
    /// was still pending. Before the fix the acquire parked the runtime thread
    /// itself: the heartbeat never ran, and the count failed with
    /// `ConnectionFailed` once the acquire timed out.
    #[tokio::test(flavor = "current_thread")]
    async fn count_by_tenant_waits_for_a_pooled_connection_off_the_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let backend = one_connection_backend(&dir);
        let acme = TenantContext::new(TenantId::new("acme"), TenantPermissions::full_access());
        let beta = TenantContext::new(TenantId::new("beta"), TenantPermissions::full_access());
        for _ in 0..2 {
            backend
                .create(&acme, "Patient", json!({}), FhirVersion::default())
                .await
                .unwrap();
        }
        backend
            .create(&beta, "Observation", json!({}), FhirVersion::default())
            .await
            .unwrap();

        let (release, holder) = hold_only_connection(&backend);
        let events = std::cell::RefCell::new(Vec::new());
        let (counts, ()) = tokio::join!(
            async {
                let r = backend.count_by_tenant().await;
                events.borrow_mut().push("count");
                r
            },
            async {
                events.borrow_mut().push("heartbeat");
                release.send(()).unwrap();
            },
        );
        holder.join().unwrap();

        assert_eq!(events.into_inner(), vec!["heartbeat", "count"]);
        let counts: std::collections::HashMap<String, u64> = counts.unwrap().into_iter().collect();
        assert_eq!(counts.get("acme"), Some(&2));
        assert_eq!(counts.get("beta"), Some(&1));
        assert_eq!(counts.len(), 2);
    }

    /// #1827: the same gate for the tenant registry read.
    #[tokio::test(flavor = "current_thread")]
    async fn list_tenants_waits_for_a_pooled_connection_off_the_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let backend = one_connection_backend(&dir);
        backend
            .register_tenant("acme", Some("Acme Health"))
            .await
            .unwrap();
        backend.register_tenant("beta", None).await.unwrap();

        let (release, holder) = hold_only_connection(&backend);
        let events = std::cell::RefCell::new(Vec::new());
        let (tenants, ()) = tokio::join!(
            async {
                let r = backend.list_tenants().await;
                events.borrow_mut().push("list");
                r
            },
            async {
                events.borrow_mut().push("heartbeat");
                release.send(()).unwrap();
            },
        );
        holder.join().unwrap();

        assert_eq!(events.into_inner(), vec!["heartbeat", "list"]);
        let mut tenants = tenants.unwrap();
        tenants.sort_by(|a, b| a.id.cmp(&b.id));
        assert_eq!(tenants.len(), 2);
        assert_eq!(tenants[0].id, "acme");
        assert_eq!(tenants[0].display_name.as_deref(), Some("Acme Health"));
        assert_eq!(tenants[1].id, "beta");
        assert_eq!(tenants[1].display_name, None);
    }

    /// Polls `call` while the only pooled connection is held elsewhere and
    /// returns its answer. The heartbeat is what releases the connection, so
    /// `call` can only succeed if the (single) runtime thread stayed free to
    /// poll the heartbeat while `call` was waiting for the pool. A call that
    /// acquires on the runtime thread parks it instead: the heartbeat never
    /// runs and the call fails with `ConnectionFailed` at the acquire timeout.
    async fn answer_while_the_pool_is_exhausted<T>(
        backend: &SqliteBackend,
        call: impl Future<Output = StorageResult<T>>,
    ) -> T {
        let (release, holder) = hold_only_connection(backend);
        let events = std::cell::RefCell::new(Vec::new());
        let (answer, ()) = tokio::join!(
            async {
                let r = call.await;
                events.borrow_mut().push("call");
                r
            },
            async {
                events.borrow_mut().push("heartbeat");
                release.send(()).unwrap();
            },
        );
        holder.join().unwrap();
        assert_eq!(events.into_inner(), vec!["heartbeat", "call"]);
        answer.expect("the call succeeds once a connection frees up")
    }

    /// A rebuild page that gets no pooled connection wrote nothing and says
    /// nothing about its resources: they stay retryable (#4342).
    #[tokio::test(flavor = "current_thread")]
    async fn a_reindex_page_without_a_pooled_connection_is_retryable() {
        let dir = tempfile::tempdir().unwrap();
        let backend = one_connection_backend(&dir);
        let tenant = create_test_tenant();
        let mut page = Vec::new();
        for _ in 0..2 {
            let created = backend
                .create(&tenant, "Patient", json!({}), FhirVersion::default())
                .await
                .unwrap();
            page.push(created);
        }

        let held = backend.get_connection().unwrap();
        let outcomes = backend.write_search_entries_page(&tenant, &page).await;
        drop(held);
        assert_eq!(outcomes.len(), 2);
        for outcome in outcomes {
            assert!(
                matches!(
                    outcome,
                    Err(StorageError::Backend(BackendError::Unavailable { .. }))
                ),
                "{outcome:?}"
            );
        }

        let outcomes = backend.write_search_entries_page(&tenant, &page).await;
        assert!(outcomes.iter().all(Result::is_ok), "{outcomes:?}");
    }

    /// #3129: `read` waits for a pooled connection on a blocking thread.
    #[tokio::test(flavor = "current_thread")]
    async fn read_waits_for_a_pooled_connection_off_the_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let backend = one_connection_backend(&dir);
        let tenant = create_test_tenant();
        let created = backend
            .create(
                &tenant,
                "Patient",
                json!({"name": [{"family": "Smith"}]}),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        let found = answer_while_the_pool_is_exhausted(
            &backend,
            backend.read(&tenant, "Patient", created.id()),
        )
        .await
        .expect("the resource exists");
        assert_eq!(found.id(), created.id());
        assert_eq!(found.version_id(), "1");
        assert_eq!(found.content()["name"][0]["family"], "Smith");

        let missing = answer_while_the_pool_is_exhausted(
            &backend,
            backend.read(&tenant, "Patient", "no-such-id"),
        )
        .await;
        assert!(missing.is_none());
    }

    /// #3775: the bulk-export claim waits for a pooled connection on a
    /// blocking thread, and a pool that stays busy is an empty poll.
    #[tokio::test(flavor = "current_thread")]
    async fn export_claim_waits_for_a_pooled_connection_off_the_runtime() {
        use crate::core::bulk_export::{BulkExportStorage, ExportRequest, StartExportInput};
        use crate::core::bulk_export_worker::{ExportClaimStrategy, WorkerId};

        let dir = tempfile::tempdir().unwrap();
        let backend = one_connection_backend(&dir);
        let tenant = create_test_tenant();
        let job_id = backend
            .start_export(
                &tenant,
                StartExportInput {
                    request: ExportRequest::system(),
                    transaction_time: Utc::now(),
                    request_url: "http://localhost/$export".to_string(),
                    owner_subject: None,
                    fhir_version: FhirVersion::default(),
                },
            )
            .await
            .unwrap();
        let worker = WorkerId::new("worker-a");
        let lease_duration = std::time::Duration::from_secs(60);

        let (release, holder) = hold_only_connection(&backend);
        let skipped = backend
            .claim_next(&worker, lease_duration, 3)
            .await
            .expect("a busy pool is not an error");
        assert!(skipped.is_none());
        release.send(()).unwrap();
        holder.join().unwrap();

        let lease = answer_while_the_pool_is_exhausted(
            &backend,
            backend.claim_next(&worker, lease_duration, 3),
        )
        .await
        .expect("the queued job is claimed");
        assert_eq!(lease.job_id, job_id);
    }

    /// #3775: the same for the bulk-submit manifest claim.
    #[tokio::test(flavor = "current_thread")]
    async fn submit_claim_waits_for_a_pooled_connection_off_the_runtime() {
        use crate::core::bulk_export_worker::WorkerId;
        use crate::core::bulk_submit::{BulkSubmitProvider, SubmissionId};
        use crate::core::bulk_submit_worker::SubmitClaimStrategy;

        let dir = tempfile::tempdir().unwrap();
        let backend = one_connection_backend(&dir);
        let tenant = create_test_tenant();
        let submission = SubmissionId::generate("claim-off-the-runtime");
        backend
            .create_submission(&tenant, &submission, None)
            .await
            .unwrap();
        let manifest_id = backend
            .add_manifest(
                &tenant,
                &submission,
                Some("http://provider/manifest.json"),
                None,
            )
            .await
            .unwrap()
            .manifest_id;
        let worker = WorkerId::new("submit-worker-a");
        let lease_duration = std::time::Duration::from_secs(60);

        let (release, holder) = hold_only_connection(&backend);
        let skipped = backend
            .claim_next_manifest(&worker, lease_duration)
            .await
            .expect("a busy pool is not an error");
        assert!(skipped.is_none());
        release.send(()).unwrap();
        holder.join().unwrap();

        let lease = answer_while_the_pool_is_exhausted(
            &backend,
            backend.claim_next_manifest(&worker, lease_duration),
        )
        .await
        .expect("the pending manifest is claimed");
        assert_eq!(lease.manifest_id, manifest_id);
    }

    /// #3775: the job counts the dashboard's reconcile loop reads wait for a
    /// pooled connection on a blocking thread. The export count gives up on a
    /// pool that stays busy.
    #[tokio::test(flavor = "current_thread")]
    async fn dashboard_job_counts_wait_for_a_pooled_connection_off_the_runtime() {
        use crate::core::bulk_export::{
            BulkExportStorage, ExportRequest, ExportStatus, StartExportInput,
        };
        use crate::core::bulk_submit::{BulkSubmitProvider, SubmissionId};
        use crate::core::bulk_submit_worker::SubmitWorkerStorage;

        let dir = tempfile::tempdir().unwrap();
        let backend = one_connection_backend(&dir);
        let tenant = create_test_tenant();
        backend
            .start_export(
                &tenant,
                StartExportInput {
                    request: ExportRequest::system(),
                    transaction_time: Utc::now(),
                    request_url: "http://localhost/$export".to_string(),
                    owner_subject: None,
                    fhir_version: FhirVersion::default(),
                },
            )
            .await
            .unwrap();
        backend
            .create_submission(&tenant, &SubmissionId::generate("job-counts"), None)
            .await
            .unwrap();

        let (release, holder) = hold_only_connection(&backend);
        let busy = backend
            .count_exports_by_status(&tenant, ExportStatus::Accepted)
            .await;
        assert!(
            matches!(
                busy,
                Err(crate::error::StorageError::Backend(
                    crate::error::BackendError::PoolExhausted { .. }
                ))
            ),
            "{busy:?}"
        );
        release.send(()).unwrap();
        holder.join().unwrap();

        let queued = answer_while_the_pool_is_exhausted(
            &backend,
            backend.count_exports_by_status(&tenant, ExportStatus::Accepted),
        )
        .await;
        assert_eq!(queued, 1);
        let submissions =
            answer_while_the_pool_is_exhausted(&backend, backend.count_active_submissions(&tenant))
                .await;
        assert_eq!(submissions, 1);
    }

    /// A point read on the in-memory database finishes on the first poll: yielding
    /// between a request's read and its write would let another read overlap the
    /// write, which the shared cache fails with `SQLITE_LOCKED`.
    #[tokio::test(flavor = "current_thread")]
    async fn an_in_memory_read_does_not_leave_the_calling_thread() {
        use futures::FutureExt;

        let backend = create_test_backend();
        let tenant = create_test_tenant();
        backend
            .create(
                &tenant,
                "Patient",
                json!({"id": "p1", "name": [{"family": "Smith"}]}),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        let read = backend
            .read(&tenant, "Patient", "p1")
            .now_or_never()
            .expect("the read finishes on the first poll")
            .unwrap();
        assert!(read.is_some());
        let history = backend
            .history_system(&tenant, &HistoryParams::new())
            .now_or_never()
            .expect("the history read finishes on the first poll")
            .unwrap();
        assert_eq!(history.items.len(), 1);
    }

    /// #3129: a deleted resource is still answered with `Gone` when the read
    /// runs on a blocking thread.
    #[tokio::test(flavor = "current_thread")]
    async fn read_of_a_deleted_resource_is_still_gone() {
        let dir = tempfile::tempdir().unwrap();
        let backend = one_connection_backend(&dir);
        let tenant = create_test_tenant();
        let created = backend
            .create(&tenant, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();
        backend
            .delete(&tenant, "Patient", created.id())
            .await
            .unwrap();

        let err = backend
            .read(&tenant, "Patient", created.id())
            .await
            .unwrap_err();
        assert!(
            matches!(err, StorageError::Resource(ResourceError::Gone { .. })),
            "unexpected error: {err:?}"
        );
    }

    /// #3129: the same gate for the versioned reads.
    #[tokio::test(flavor = "current_thread")]
    async fn versioned_reads_wait_for_a_pooled_connection_off_the_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let backend = one_connection_backend(&dir);
        let tenant = create_test_tenant();
        let v1 = backend
            .create(
                &tenant,
                "Patient",
                json!({"name": [{"family": "Smith"}]}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        backend
            .update(&tenant, &v1, json!({"name": [{"family": "Jones"}]}))
            .await
            .unwrap();
        let id = v1.id();

        let first = answer_while_the_pool_is_exhausted(
            &backend,
            backend.vread(&tenant, "Patient", id, "1"),
        )
        .await
        .expect("version 1 exists");
        assert_eq!(first.version_id(), "1");
        assert_eq!(first.content()["name"][0]["family"], "Smith");

        let versions = answer_while_the_pool_is_exhausted(
            &backend,
            backend.list_versions(&tenant, "Patient", id),
        )
        .await;
        assert_eq!(versions, vec!["1".to_string(), "2".to_string()]);
    }

    /// #3129: the same gate for the history reads and their counts.
    #[tokio::test(flavor = "current_thread")]
    async fn history_reads_wait_for_a_pooled_connection_off_the_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let backend = one_connection_backend(&dir);
        let tenant = create_test_tenant();
        let v1 = backend
            .create(&tenant, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();
        backend
            .update(&tenant, &v1, json!({"active": true}))
            .await
            .unwrap();
        backend
            .create(&tenant, "Observation", json!({}), FhirVersion::default())
            .await
            .unwrap();
        let id = v1.id();
        let params = HistoryParams::new();

        let instance = answer_while_the_pool_is_exhausted(
            &backend,
            backend.history_instance(&tenant, "Patient", id, &params),
        )
        .await;
        assert_eq!(instance.items.len(), 2);
        assert_eq!(instance.items[0].resource.version_id(), "2");

        let of_type = answer_while_the_pool_is_exhausted(
            &backend,
            backend.history_type(&tenant, "Patient", &params),
        )
        .await;
        assert_eq!(of_type.items.len(), 2);

        let system =
            answer_while_the_pool_is_exhausted(&backend, backend.history_system(&tenant, &params))
                .await;
        assert_eq!(system.items.len(), 3);

        let instance_count = answer_while_the_pool_is_exhausted(
            &backend,
            backend.history_instance_count(&tenant, "Patient", id),
        )
        .await;
        assert_eq!(instance_count, 2);

        let type_count = answer_while_the_pool_is_exhausted(
            &backend,
            backend.history_type_count(&tenant, "Patient"),
        )
        .await;
        assert_eq!(type_count, 2);

        let system_count =
            answer_while_the_pool_is_exhausted(&backend, backend.history_system_count(&tenant))
                .await;
        assert_eq!(system_count, 3);
    }

    /// #3129: the same gate for `modified_since`, `get_tenant` and the
    /// resource type listing of the reindex source.
    #[tokio::test(flavor = "current_thread")]
    async fn remaining_point_reads_wait_for_a_pooled_connection_off_the_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let backend = one_connection_backend(&dir);
        let tenant = create_test_tenant();
        let before = Utc::now() - chrono::Duration::seconds(60);
        backend
            .create(&tenant, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();
        backend
            .register_tenant("acme", Some("Acme Health"))
            .await
            .unwrap();
        let pagination = Pagination::default();

        let modified = answer_while_the_pool_is_exhausted(
            &backend,
            backend.modified_since(&tenant, Some("Patient"), before, &pagination),
        )
        .await;
        assert_eq!(modified.items.len(), 1);

        let record = answer_while_the_pool_is_exhausted(&backend, backend.get_tenant("acme"))
            .await
            .expect("the tenant is registered");
        assert_eq!(record.display_name.as_deref(), Some("Acme Health"));

        let types = answer_while_the_pool_is_exhausted(
            &backend,
            ReindexSource::list_resource_types(&backend, &tenant),
        )
        .await;
        assert_eq!(types, vec!["Patient".to_string()]);
    }

    /// Counts to `rows` in one statement: a stand-in for a scan long enough to
    /// be interrupted.
    fn count_to(conn: &rusqlite::Connection, rows: u64) -> rusqlite::Result<i64> {
        conn.query_row(
            "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c LIMIT ?1) \
             SELECT COUNT(*) FROM c",
            params![rows as i64],
            |row| row.get(0),
        )
    }

    /// #3131: dropping the future interrupts the statement in progress, and
    /// the connection goes back to the pool without the handler that stopped
    /// it.
    #[tokio::test(flavor = "current_thread")]
    async fn abandoned_run_blocking_interrupts_its_statement() {
        let dir = tempfile::tempdir().unwrap();
        let backend = one_connection_backend(&dir);
        let pool = backend.pool();

        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (outcome_tx, outcome_rx) = std::sync::mpsc::channel();
        let work = backend.run_blocking(move |conn| {
            started_tx.send(()).unwrap();
            let counted = count_to(conn, 100_000_000);
            outcome_tx
                .send(counted.as_ref().copied().map_err(|e| e.sqlite_error_code()))
                .unwrap();
            counted.or_query_error("count")
        });
        tokio::select! {
            biased;
            _ = started_rx => {}
            _ = work => panic!("the statement cannot finish this early"),
        }

        let (outcome, counted_after) = tokio::task::spawn_blocking(move || {
            let outcome = outcome_rx
                .recv_timeout(std::time::Duration::from_secs(60))
                .expect("the abandoned closure ended");
            let conn = pool
                .get_timeout(std::time::Duration::from_secs(10))
                .expect("the connection came back");
            (outcome, count_to(&conn, 1_000_000).unwrap())
        })
        .await
        .unwrap();
        assert_eq!(
            outcome,
            Err(Some(rusqlite::ErrorCode::OperationInterrupted))
        );
        assert_eq!(counted_after, 1_000_000);
    }

    /// #3131: a caller that gives up while `run_blocking` is still waiting for
    /// a connection withdraws its closure.
    #[tokio::test(flavor = "current_thread")]
    async fn run_blocking_abandoned_while_acquiring_never_runs_its_closure() {
        let dir = tempfile::tempdir().unwrap();
        let backend = one_connection_backend(&dir);
        let (release, holder) = hold_only_connection(&backend);

        let (ran_tx, ran_rx) = std::sync::mpsc::channel::<()>();
        let mut work = Box::pin(backend.run_blocking(move |_conn| {
            ran_tx.send(()).unwrap();
            Ok(())
        }));
        assert!(futures::poll!(work.as_mut()).is_pending());
        drop(work);

        release.send(()).unwrap();
        holder.join().unwrap();
        let ran = tokio::task::spawn_blocking(move || {
            ran_rx.recv_timeout(std::time::Duration::from_secs(10))
        })
        .await
        .unwrap();
        assert_eq!(ran, Err(std::sync::mpsc::RecvTimeoutError::Disconnected));
    }

    /// #3131: a write whose caller gave up is not interrupted. The statement
    /// is long enough for the interrupt check to run many times.
    #[tokio::test(flavor = "current_thread")]
    async fn abandoned_run_blocking_to_completion_finishes_its_write() {
        let dir = tempfile::tempdir().unwrap();
        let backend = one_connection_backend(&dir);
        let pool = backend.pool();

        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let work = backend.run_blocking_to_completion(move |conn| {
            started_tx.send(()).unwrap();
            let _ = release_rx.recv();
            conn.execute(
                "INSERT INTO tenants (id, display_name, created_at) \
                 WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c LIMIT 20000) \
                 SELECT 't' || x, NULL, '2026-01-01T00:00:00Z' FROM c",
                [],
            )
            .or_query_error("insert")
        });
        tokio::select! {
            biased;
            _ = started_rx => {}
            _ = work => panic!("the closure cannot finish before it is released"),
        }
        release_tx.send(()).unwrap();

        let written: i64 = tokio::task::spawn_blocking(move || {
            pool.get_timeout(std::time::Duration::from_secs(30))
                .expect("the connection came back")
                .query_row(
                    "SELECT COUNT(*) FROM tenants WHERE id GLOB 't[0-9]*'",
                    [],
                    |row| row.get(0),
                )
                .unwrap()
        })
        .await
        .unwrap();
        assert_eq!(written, 20_000);
    }

    /// #1827: what a caller that stops waiting does NOT get. Once
    /// `run_blocking_to_completion`'s closure has started, dropping the future
    /// (a timeout, an aborted request) leaves the closure running and its
    /// pooled connection checked out until the closure itself returns.
    #[tokio::test(flavor = "current_thread")]
    async fn abandoned_run_blocking_to_completion_keeps_its_connection_until_the_closure_ends() {
        let dir = tempfile::tempdir().unwrap();
        let backend = one_connection_backend(&dir);
        let pool = backend.pool();

        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let work = backend.run_blocking_to_completion(move |conn| {
            started_tx.send(()).unwrap();
            // Stand-in for a long aggregate: the closure is mid-flight and
            // owns `conn` until the test lets it finish.
            let _ = release_rx.recv();
            let one: i64 = conn
                .query_row("SELECT 1", [], |r| r.get(0))
                .or_query_error("select 1")?;
            done_tx.send(()).unwrap();
            Ok(one)
        });

        // Stop waiting as soon as the closure is known to be running; the
        // `select!` drops `work` on the way out.
        tokio::select! {
            biased;
            _ = started_rx => {}
            _ = work => panic!("the closure cannot finish before it is released"),
        }

        // Nobody is waiting any more, yet the connection is still checked out.
        assert_eq!(pool.state().connections, 1);
        assert_eq!(pool.state().idle_connections, 0);
        assert!(pool.try_get().is_none());

        // Letting the closure finish is what returns the connection.
        release_tx.send(()).unwrap();
        let reacquired = tokio::task::spawn_blocking(move || {
            done_rx
                .recv()
                .expect("the abandoned closure ran to completion");
            pool.get_timeout(std::time::Duration::from_secs(10))
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
        .await
        .unwrap();
        assert_eq!(reacquired, Ok(()));
    }

    /// #1827: a caller that gives up while `run_blocking_to_completion` is still
    /// waiting for a connection does not withdraw the work either. The blocking task keeps
    /// waiting, and once a connection frees up it acquires it and runs the
    /// closure for nobody — the reason an abandoned refresh is not free.
    #[tokio::test(flavor = "current_thread")]
    async fn run_blocking_to_completion_abandoned_while_acquiring_still_runs_its_closure() {
        let dir = tempfile::tempdir().unwrap();
        let backend = one_connection_backend(&dir);
        let (release, holder) = hold_only_connection(&backend);

        let (ran_tx, ran_rx) = std::sync::mpsc::channel::<()>();
        let mut work = Box::pin(backend.run_blocking_to_completion(move |_conn| {
            ran_tx.send(()).unwrap();
            Ok(())
        }));
        // One poll spawns the blocking task, which parks in `pool.get()`.
        assert!(futures::poll!(work.as_mut()).is_pending());
        drop(work);

        release.send(()).unwrap();
        holder.join().unwrap();
        let ran = tokio::task::spawn_blocking(move || {
            ran_rx.recv_timeout(std::time::Duration::from_secs(10))
        })
        .await
        .unwrap();
        assert!(ran.is_ok(), "the abandoned closure still ran: {ran:?}");
    }

    /// Opens a read transaction on `table` from another pooled connection of
    /// an in-memory backend and keeps it, with its read lock, until the
    /// returned sender fires (or is dropped).
    fn hold_read_lock(
        backend: &SqliteBackend,
        table: &'static str,
    ) -> (std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>) {
        let pool = backend.pool();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let conn = pool.get().expect("holder acquires a connection");
            conn.execute_batch("BEGIN").unwrap();
            let _: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            held_tx.send(()).unwrap();
            let _ = release_rx.recv();
            conn.execute_batch("COMMIT").unwrap();
        });
        held_rx
            .recv()
            .expect("holder signals that it holds the lock");
        (release_tx, holder)
    }

    /// #1827, #3516: a reader on another connection of the in-memory database
    /// must not fail a tenant registry write or a purge. Both wait for the
    /// reader to finish.
    #[tokio::test(flavor = "current_thread")]
    async fn tenant_writes_wait_out_an_in_memory_reader() {
        let backend = create_test_backend();
        let acme = TenantContext::new(TenantId::new("acme"), TenantPermissions::full_access());
        backend.register_tenant("acme", None).await.unwrap();
        backend.register_tenant("beta", None).await.unwrap();
        backend
            .create(&acme, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();

        // Registry write against a registry reader.
        let (release, holder) = hold_read_lock(&backend, "tenants");
        let (deregistered, ()) = tokio::join!(backend.deregister_tenant("beta"), async {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            release.send(()).unwrap();
        });
        holder.join().unwrap();
        assert!(deregistered.unwrap(), "beta was registered");
        let ids: Vec<String> = backend
            .list_tenants()
            .await
            .unwrap()
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(ids, vec!["acme".to_string()]);

        // Purge against a reader of the resources table (a count).
        let (release, holder) = hold_read_lock(&backend, "resources");
        let (removed, ()) = tokio::join!(backend.purge_tenant_data("acme"), async {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            release.send(()).unwrap();
        });
        holder.join().unwrap();
        assert_eq!(removed.unwrap(), 1);
        assert!(backend.count_by_tenant().await.unwrap().is_empty());
    }

    /// #3516, #3224: a reader on another connection of the in-memory database
    /// must not fail a resource write with `table is locked`. The create and
    /// the update wait for the reader to finish.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resource_writes_wait_out_an_in_memory_reader() {
        let backend = create_test_backend();
        let tenant = TenantContext::new(TenantId::new("acme"), TenantPermissions::full_access());
        backend
            .create(
                &tenant,
                "Patient",
                json!({"id": "p1"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        for table in ["resource_history", "resources"] {
            let (release, holder) = hold_read_lock(&backend, table);
            let releaser = std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(150));
                release.send(()).unwrap();
            });
            let created = backend
                .create(&tenant, "Patient", json!({}), FhirVersion::default())
                .await;
            releaser.join().unwrap();
            holder.join().unwrap();
            created.unwrap_or_else(|e| panic!("create against a reader of {table}: {e}"));

            let (release, holder) = hold_read_lock(&backend, table);
            let releaser = std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(150));
                release.send(()).unwrap();
            });
            let updated = backend
                .create_or_update(
                    &tenant,
                    "Patient",
                    "p1",
                    json!({"id": "p1", "active": true}),
                    FhirVersion::default(),
                )
                .await;
            releaser.join().unwrap();
            holder.join().unwrap();
            updated.unwrap_or_else(|e| panic!("update against a reader of {table}: {e}"));
        }
    }

    #[tokio::test]
    async fn test_tenant_isolation() {
        let backend = create_test_backend();

        let tenant1 =
            TenantContext::new(TenantId::new("tenant-1"), TenantPermissions::full_access());
        let tenant2 =
            TenantContext::new(TenantId::new("tenant-2"), TenantPermissions::full_access());

        // Create in tenant 1
        let resource = json!({"id": "patient-1"});
        backend
            .create(&tenant1, "Patient", resource, FhirVersion::default())
            .await
            .unwrap();

        // Tenant 1 can read
        assert!(
            backend
                .read(&tenant1, "Patient", "patient-1")
                .await
                .unwrap()
                .is_some()
        );

        // Tenant 2 cannot read
        assert!(
            backend
                .read(&tenant2, "Patient", "patient-1")
                .await
                .unwrap()
                .is_none()
        );
    }

    // ========================================================================
    // History Tests
    // ========================================================================

    #[tokio::test]
    async fn test_history_instance_basic() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create a resource
        let resource = json!({"name": [{"family": "Smith"}]});
        let created = backend
            .create(&tenant, "Patient", resource, FhirVersion::default())
            .await
            .unwrap();

        // Update it twice
        let v2 = backend
            .update(&tenant, &created, json!({"name": [{"family": "Jones"}]}))
            .await
            .unwrap();
        let _v3 = backend
            .update(&tenant, &v2, json!({"name": [{"family": "Brown"}]}))
            .await
            .unwrap();

        // Get history
        let params = HistoryParams::new();
        let history = backend
            .history_instance(&tenant, "Patient", created.id(), &params)
            .await
            .unwrap();

        // Should have 3 versions, newest first
        assert_eq!(history.items.len(), 3);
        assert_eq!(history.items[0].resource.version_id(), "3");
        assert_eq!(history.items[1].resource.version_id(), "2");
        assert_eq!(history.items[2].resource.version_id(), "1");

        // Check methods
        assert_eq!(history.items[0].method, HistoryMethod::Put);
        assert_eq!(history.items[1].method, HistoryMethod::Put);
        assert_eq!(history.items[2].method, HistoryMethod::Post);
    }

    #[tokio::test]
    async fn test_history_instance_count() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create and update
        let resource = json!({});
        let created = backend
            .create(&tenant, "Patient", resource, FhirVersion::default())
            .await
            .unwrap();
        let v2 = backend.update(&tenant, &created, json!({})).await.unwrap();
        let _v3 = backend.update(&tenant, &v2, json!({})).await.unwrap();

        let count = backend
            .history_instance_count(&tenant, "Patient", created.id())
            .await
            .unwrap();
        assert_eq!(count, 3);
    }

    #[tokio::test]
    async fn test_history_instance_with_delete() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create, update, then delete
        let resource = json!({"id": "p1"});
        let created = backend
            .create(&tenant, "Patient", resource, FhirVersion::default())
            .await
            .unwrap();
        let _v2 = backend
            .update(&tenant, &created, json!({"id": "p1"}))
            .await
            .unwrap();
        backend.delete(&tenant, "Patient", "p1").await.unwrap();

        // Get history including deleted
        let params = HistoryParams::new().include_deleted(true);
        let history = backend
            .history_instance(&tenant, "Patient", "p1", &params)
            .await
            .unwrap();

        assert_eq!(history.items.len(), 3);
        assert_eq!(history.items[0].method, HistoryMethod::Delete);
        assert_eq!(history.items[0].resource.version_id(), "3");
    }

    #[tokio::test]
    async fn test_history_instance_exclude_deleted() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create, update, then delete
        let resource = json!({"id": "p2"});
        let created = backend
            .create(&tenant, "Patient", resource, FhirVersion::default())
            .await
            .unwrap();
        let _v2 = backend
            .update(&tenant, &created, json!({"id": "p2"}))
            .await
            .unwrap();
        backend.delete(&tenant, "Patient", "p2").await.unwrap();

        // Get history excluding deleted
        let params = HistoryParams::new().include_deleted(false);
        let history = backend
            .history_instance(&tenant, "Patient", "p2", &params)
            .await
            .unwrap();

        // Should not include the delete version
        assert_eq!(history.items.len(), 2);
        assert_eq!(history.items[0].resource.version_id(), "2");
        assert_eq!(history.items[1].resource.version_id(), "1");
    }

    #[tokio::test]
    async fn test_history_instance_pagination() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create with multiple versions
        let resource = json!({});
        let mut current = backend
            .create(&tenant, "Patient", resource, FhirVersion::default())
            .await
            .unwrap();
        for _ in 0..4 {
            current = backend.update(&tenant, &current, json!({})).await.unwrap();
        }
        // Now have 5 versions

        // Get first page (2 items)
        let params = HistoryParams::new().count(2);
        let page1 = backend
            .history_instance(&tenant, "Patient", current.id(), &params)
            .await
            .unwrap();

        assert_eq!(page1.items.len(), 2);
        assert_eq!(page1.items[0].resource.version_id(), "5");
        assert_eq!(page1.items[1].resource.version_id(), "4");
        assert!(page1.page_info.has_next);
    }

    #[tokio::test]
    async fn test_history_instance_nonexistent() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        let params = HistoryParams::new();
        let history = backend
            .history_instance(&tenant, "Patient", "nonexistent", &params)
            .await
            .unwrap();

        assert!(history.items.is_empty());
    }

    #[tokio::test]
    async fn test_history_instance_tenant_isolation() {
        let backend = create_test_backend();
        let tenant1 =
            TenantContext::new(TenantId::new("tenant-1"), TenantPermissions::full_access());
        let tenant2 =
            TenantContext::new(TenantId::new("tenant-2"), TenantPermissions::full_access());

        // Create in tenant 1
        let resource = json!({"id": "shared-id"});
        let created = backend
            .create(&tenant1, "Patient", resource, FhirVersion::default())
            .await
            .unwrap();
        let _v2 = backend
            .update(&tenant1, &created, json!({"id": "shared-id"}))
            .await
            .unwrap();

        // Tenant 1 sees history
        let history1 = backend
            .history_instance(&tenant1, "Patient", "shared-id", &HistoryParams::new())
            .await
            .unwrap();
        assert_eq!(history1.items.len(), 2);

        // Tenant 2 sees nothing
        let history2 = backend
            .history_instance(&tenant2, "Patient", "shared-id", &HistoryParams::new())
            .await
            .unwrap();
        assert!(history2.items.is_empty());
    }

    // ========================================================================
    // Type History Tests
    // ========================================================================

    #[tokio::test]
    async fn test_history_type_basic() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create multiple patients
        let p1 = backend
            .create(
                &tenant,
                "Patient",
                json!({"id": "p1"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        let _p2 = backend
            .create(
                &tenant,
                "Patient",
                json!({"id": "p2"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        // Update p1
        let _p1_v2 = backend
            .update(&tenant, &p1, json!({"id": "p1"}))
            .await
            .unwrap();

        // Get type history
        let params = HistoryParams::new();
        let history = backend
            .history_type(&tenant, "Patient", &params)
            .await
            .unwrap();

        // Should have 3 entries total (p1 v1, p1 v2, p2 v1)
        assert_eq!(history.items.len(), 3);

        // All should be Patient type
        for entry in &history.items {
            assert_eq!(entry.resource.resource_type(), "Patient");
        }
    }

    #[tokio::test]
    async fn test_history_type_count() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create multiple patients with updates
        let p1 = backend
            .create(&tenant, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();
        let _p1_v2 = backend.update(&tenant, &p1, json!({})).await.unwrap();
        let _p2 = backend
            .create(&tenant, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();

        // Create an observation (different type)
        backend
            .create(&tenant, "Observation", json!({}), FhirVersion::default())
            .await
            .unwrap();

        // Count patient history
        let count = backend
            .history_type_count(&tenant, "Patient")
            .await
            .unwrap();
        assert_eq!(count, 3); // p1 v1, p1 v2, p2 v1

        // Count observation history
        let obs_count = backend
            .history_type_count(&tenant, "Observation")
            .await
            .unwrap();
        assert_eq!(obs_count, 1);
    }

    #[tokio::test]
    async fn test_history_type_filters_by_type() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create different resource types
        backend
            .create(&tenant, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();
        backend
            .create(&tenant, "Observation", json!({}), FhirVersion::default())
            .await
            .unwrap();
        backend
            .create(&tenant, "Encounter", json!({}), FhirVersion::default())
            .await
            .unwrap();

        // Get only Patient history
        let history = backend
            .history_type(&tenant, "Patient", &HistoryParams::new())
            .await
            .unwrap();
        assert_eq!(history.items.len(), 1);
        assert_eq!(history.items[0].resource.resource_type(), "Patient");

        // Get only Observation history
        let obs_history = backend
            .history_type(&tenant, "Observation", &HistoryParams::new())
            .await
            .unwrap();
        assert_eq!(obs_history.items.len(), 1);
        assert_eq!(obs_history.items[0].resource.resource_type(), "Observation");
    }

    #[tokio::test]
    async fn test_history_type_includes_deleted() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create and delete a patient
        let _p1 = backend
            .create(
                &tenant,
                "Patient",
                json!({"id": "del-p1"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        backend.delete(&tenant, "Patient", "del-p1").await.unwrap();

        // Create another patient
        backend
            .create(
                &tenant,
                "Patient",
                json!({"id": "p2"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        // Without including deleted
        let history = backend
            .history_type(&tenant, "Patient", &HistoryParams::new())
            .await
            .unwrap();
        assert_eq!(history.items.len(), 2); // p1 v1, p2 v1 (excludes delete)

        // Including deleted
        let history_with_deleted = backend
            .history_type(
                &tenant,
                "Patient",
                &HistoryParams::new().include_deleted(true),
            )
            .await
            .unwrap();
        assert_eq!(history_with_deleted.items.len(), 3); // p1 v1, p1 delete, p2 v1
    }

    #[tokio::test]
    async fn test_history_type_tenant_isolation() {
        let backend = create_test_backend();
        let tenant1 =
            TenantContext::new(TenantId::new("tenant-1"), TenantPermissions::full_access());
        let tenant2 =
            TenantContext::new(TenantId::new("tenant-2"), TenantPermissions::full_access());

        // Create patients in tenant 1
        backend
            .create(&tenant1, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();
        backend
            .create(&tenant1, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();

        // Create patient in tenant 2
        backend
            .create(&tenant2, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();

        // Tenant 1 sees only its history
        let history1 = backend
            .history_type(&tenant1, "Patient", &HistoryParams::new())
            .await
            .unwrap();
        assert_eq!(history1.items.len(), 2);

        // Tenant 2 sees only its history
        let history2 = backend
            .history_type(&tenant2, "Patient", &HistoryParams::new())
            .await
            .unwrap();
        assert_eq!(history2.items.len(), 1);
    }

    #[tokio::test]
    async fn test_history_type_pagination() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create several patients
        for i in 0..5 {
            backend
                .create(
                    &tenant,
                    "Patient",
                    json!({"id": format!("p{}", i)}),
                    FhirVersion::default(),
                )
                .await
                .unwrap();
        }

        // Get first page (2 items)
        let params = HistoryParams::new().count(2);
        let page1 = backend
            .history_type(&tenant, "Patient", &params)
            .await
            .unwrap();

        assert_eq!(page1.items.len(), 2);
        assert!(page1.page_info.has_next);
    }

    #[tokio::test]
    async fn test_history_type_empty() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // No resources created
        let history = backend
            .history_type(&tenant, "Patient", &HistoryParams::new())
            .await
            .unwrap();
        assert!(history.items.is_empty());
        assert!(!history.page_info.has_next);
    }

    // ========================================================================
    // System History Tests
    // ========================================================================

    #[tokio::test]
    async fn test_history_system_basic() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create different resource types
        let p1 = backend
            .create(
                &tenant,
                "Patient",
                json!({"id": "p1"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        backend
            .create(
                &tenant,
                "Observation",
                json!({"id": "o1"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        backend
            .create(
                &tenant,
                "Encounter",
                json!({"id": "e1"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        // Update patient
        let _p1_v2 = backend
            .update(&tenant, &p1, json!({"id": "p1"}))
            .await
            .unwrap();

        // Get system history
        let history = backend
            .history_system(&tenant, &HistoryParams::new())
            .await
            .unwrap();

        // Should have 4 entries total
        assert_eq!(history.items.len(), 4);

        // Should include all resource types
        let types: std::collections::HashSet<_> = history
            .items
            .iter()
            .map(|e| e.resource.resource_type())
            .collect();
        assert!(types.contains("Patient"));
        assert!(types.contains("Observation"));
        assert!(types.contains("Encounter"));
    }

    #[tokio::test]
    async fn test_history_system_count() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create different resource types
        let p1 = backend
            .create(&tenant, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();
        let _p1_v2 = backend.update(&tenant, &p1, json!({})).await.unwrap();
        backend
            .create(&tenant, "Observation", json!({}), FhirVersion::default())
            .await
            .unwrap();
        backend
            .create(&tenant, "Encounter", json!({}), FhirVersion::default())
            .await
            .unwrap();

        // Count all history
        let count = backend.history_system_count(&tenant).await.unwrap();
        assert_eq!(count, 4); // p1 v1, p1 v2, o1, e1
    }

    #[tokio::test]
    async fn test_history_system_includes_deleted() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create and delete a patient
        backend
            .create(
                &tenant,
                "Patient",
                json!({"id": "del-p1"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        backend.delete(&tenant, "Patient", "del-p1").await.unwrap();

        // Create another resource
        backend
            .create(&tenant, "Observation", json!({}), FhirVersion::default())
            .await
            .unwrap();

        // Without including deleted
        let history = backend
            .history_system(&tenant, &HistoryParams::new())
            .await
            .unwrap();
        assert_eq!(history.items.len(), 2); // p1 v1, obs (excludes delete)

        // Including deleted
        let history_with_deleted = backend
            .history_system(&tenant, &HistoryParams::new().include_deleted(true))
            .await
            .unwrap();
        assert_eq!(history_with_deleted.items.len(), 3); // p1 v1, p1 delete, obs
    }

    #[tokio::test]
    async fn test_history_system_tenant_isolation() {
        let backend = create_test_backend();
        let tenant1 =
            TenantContext::new(TenantId::new("tenant-1"), TenantPermissions::full_access());
        let tenant2 =
            TenantContext::new(TenantId::new("tenant-2"), TenantPermissions::full_access());

        // Create resources in tenant 1
        backend
            .create(&tenant1, "Patient", json!({}), FhirVersion::default())
            .await
            .unwrap();
        backend
            .create(&tenant1, "Observation", json!({}), FhirVersion::default())
            .await
            .unwrap();

        // Create resource in tenant 2
        backend
            .create(&tenant2, "Encounter", json!({}), FhirVersion::default())
            .await
            .unwrap();

        // Tenant 1 sees only its history
        let history1 = backend
            .history_system(&tenant1, &HistoryParams::new())
            .await
            .unwrap();
        assert_eq!(history1.items.len(), 2);

        // Tenant 2 sees only its history
        let history2 = backend
            .history_system(&tenant2, &HistoryParams::new())
            .await
            .unwrap();
        assert_eq!(history2.items.len(), 1);

        // Counts should also be isolated
        assert_eq!(backend.history_system_count(&tenant1).await.unwrap(), 2);
        assert_eq!(backend.history_system_count(&tenant2).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn test_history_system_pagination() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create several resources of different types
        for i in 0..3 {
            backend
                .create(
                    &tenant,
                    "Patient",
                    json!({"id": format!("p{}", i)}),
                    FhirVersion::default(),
                )
                .await
                .unwrap();
        }
        for i in 0..2 {
            backend
                .create(
                    &tenant,
                    "Observation",
                    json!({"id": format!("o{}", i)}),
                    FhirVersion::default(),
                )
                .await
                .unwrap();
        }
        // Total: 5 entries

        // Get first page (2 items)
        let params = HistoryParams::new().count(2);
        let page1 = backend.history_system(&tenant, &params).await.unwrap();

        assert_eq!(page1.items.len(), 2);
        assert!(page1.page_info.has_next);
    }

    #[tokio::test]
    async fn test_history_system_empty() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // No resources created
        let history = backend
            .history_system(&tenant, &HistoryParams::new())
            .await
            .unwrap();
        assert!(history.items.is_empty());
        assert!(!history.page_info.has_next);

        assert_eq!(backend.history_system_count(&tenant).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn test_history_system_ordered_by_time() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create resources - they should be ordered by last_updated DESC
        backend
            .create(
                &tenant,
                "Patient",
                json!({"id": "first"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        backend
            .create(
                &tenant,
                "Observation",
                json!({"id": "second"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        backend
            .create(
                &tenant,
                "Encounter",
                json!({"id": "third"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        let history = backend
            .history_system(&tenant, &HistoryParams::new())
            .await
            .unwrap();

        // Should be in reverse chronological order (newest first)
        assert_eq!(history.items.len(), 3);
        // The last created should be first in the list
        assert_eq!(history.items[0].resource.id(), "third");
        assert_eq!(history.items[1].resource.id(), "second");
        assert_eq!(history.items[2].resource.id(), "first");
    }

    // ========================================================================
    // Delete History Tests (FHIR v6.0.0)
    // ========================================================================

    #[tokio::test]
    async fn test_delete_instance_history() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create a resource and update it twice
        let p1 = backend
            .create(
                &tenant,
                "Patient",
                json!({"id": "p1", "name": [{"family": "Smith"}]}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        let p1_v2 = backend
            .update(
                &tenant,
                &p1,
                json!({"id": "p1", "name": [{"family": "Jones"}]}),
            )
            .await
            .unwrap();
        let _p1_v3 = backend
            .update(
                &tenant,
                &p1_v2,
                json!({"id": "p1", "name": [{"family": "Brown"}]}),
            )
            .await
            .unwrap();

        // Verify we have 3 versions in history
        let history = backend
            .history_instance(&tenant, "Patient", "p1", &HistoryParams::new())
            .await
            .unwrap();
        assert_eq!(history.items.len(), 3);

        // Delete the instance history (preserves current version)
        let deleted_count = backend
            .delete_instance_history(&tenant, "Patient", "p1")
            .await
            .unwrap();
        assert_eq!(deleted_count, 2); // Only v1 and v2 deleted, v3 preserved

        // History should now only contain the current version
        let history = backend
            .history_instance(&tenant, "Patient", "p1", &HistoryParams::new())
            .await
            .unwrap();
        assert_eq!(history.items.len(), 1);
        assert_eq!(history.items[0].resource.version_id(), "3");

        // Resource should still be readable
        let resource = backend.read(&tenant, "Patient", "p1").await.unwrap();
        assert!(resource.is_some());
        assert_eq!(resource.unwrap().version_id(), "3");
    }

    #[tokio::test]
    async fn test_delete_instance_history_nonexistent() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Try to delete history for a resource that doesn't exist
        let result = backend
            .delete_instance_history(&tenant, "Patient", "nonexistent")
            .await;

        assert!(matches!(
            result,
            Err(StorageError::Resource(ResourceError::NotFound { .. }))
        ));
    }

    #[tokio::test]
    async fn test_delete_version() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create a resource and update it twice
        let p1 = backend
            .create(
                &tenant,
                "Patient",
                json!({"id": "p1", "name": [{"family": "Smith"}]}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        let p1_v2 = backend
            .update(
                &tenant,
                &p1,
                json!({"id": "p1", "name": [{"family": "Jones"}]}),
            )
            .await
            .unwrap();
        let _p1_v3 = backend
            .update(
                &tenant,
                &p1_v2,
                json!({"id": "p1", "name": [{"family": "Brown"}]}),
            )
            .await
            .unwrap();

        // Delete version 2
        backend
            .delete_version(&tenant, "Patient", "p1", "2")
            .await
            .unwrap();

        // History should now only have versions 1 and 3
        let history = backend
            .history_instance(&tenant, "Patient", "p1", &HistoryParams::new())
            .await
            .unwrap();
        assert_eq!(history.items.len(), 2);
        let versions: Vec<&str> = history
            .items
            .iter()
            .map(|e| e.resource.version_id())
            .collect();
        assert!(versions.contains(&"1"));
        assert!(versions.contains(&"3"));
        assert!(!versions.contains(&"2"));
    }

    #[tokio::test]
    async fn test_delete_version_current_fails() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create a resource
        let p1 = backend
            .create(
                &tenant,
                "Patient",
                json!({"id": "p1"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        let _p1_v2 = backend
            .update(&tenant, &p1, json!({"id": "p1"}))
            .await
            .unwrap();

        // Try to delete the current version (2)
        let result = backend.delete_version(&tenant, "Patient", "p1", "2").await;

        // Should fail with validation error
        assert!(matches!(result, Err(StorageError::Validation(_))));
    }

    #[tokio::test]
    async fn test_delete_version_nonexistent() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create a resource
        backend
            .create(
                &tenant,
                "Patient",
                json!({"id": "p1"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        // Try to delete a version that doesn't exist
        let result = backend
            .delete_version(&tenant, "Patient", "p1", "999")
            .await;

        assert!(matches!(
            result,
            Err(StorageError::Resource(
                ResourceError::VersionNotFound { .. }
            ))
        ));
    }

    #[tokio::test]
    async fn test_delete_version_resource_not_found() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Try to delete a version for a resource that doesn't exist
        let result = backend
            .delete_version(&tenant, "Patient", "nonexistent", "1")
            .await;

        assert!(matches!(
            result,
            Err(StorageError::Resource(ResourceError::NotFound { .. }))
        ));
    }

    // ========================================================================
    // PurgableStorage Tests
    // ========================================================================

    #[tokio::test]
    async fn test_purge_single_resource() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create a resource with multiple versions
        let p1 = backend
            .create(
                &tenant,
                "Patient",
                json!({"id": "p1"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        let _p1_v2 = backend
            .update(&tenant, &p1, json!({"id": "p1"}))
            .await
            .unwrap();

        // Purge the resource
        backend.purge(&tenant, "Patient", "p1").await.unwrap();

        // Resource should be gone
        let read_result = backend.read(&tenant, "Patient", "p1").await.unwrap();
        assert!(read_result.is_none());

        // History should also be gone
        let history = backend
            .history_instance(&tenant, "Patient", "p1", &HistoryParams::new())
            .await
            .unwrap();
        assert!(history.items.is_empty());
    }

    #[tokio::test]
    async fn test_purge_deleted_resource() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create and delete a resource
        backend
            .create(
                &tenant,
                "Patient",
                json!({"id": "del-p1"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        backend.delete(&tenant, "Patient", "del-p1").await.unwrap();

        // Purge the deleted resource
        backend.purge(&tenant, "Patient", "del-p1").await.unwrap();

        // History should be completely gone
        let history = backend
            .history_instance(
                &tenant,
                "Patient",
                "del-p1",
                &HistoryParams::new().include_deleted(true),
            )
            .await
            .unwrap();
        assert!(history.items.is_empty());
    }

    #[tokio::test]
    async fn test_purge_nonexistent_resource() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Purging a nonexistent resource should fail
        let result = backend.purge(&tenant, "Patient", "nonexistent").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_purge_tenant_isolation() {
        let backend = create_test_backend();
        let tenant1 =
            TenantContext::new(TenantId::new("tenant-1"), TenantPermissions::full_access());
        let tenant2 =
            TenantContext::new(TenantId::new("tenant-2"), TenantPermissions::full_access());

        // Create resource in tenant 1
        backend
            .create(
                &tenant1,
                "Patient",
                json!({"id": "shared-id"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        // Create resource with same ID in tenant 2
        backend
            .create(
                &tenant2,
                "Patient",
                json!({"id": "shared-id"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        // Purge from tenant 1
        backend
            .purge(&tenant1, "Patient", "shared-id")
            .await
            .unwrap();

        // Tenant 2's resource should still exist
        let t2_read = backend
            .read(&tenant2, "Patient", "shared-id")
            .await
            .unwrap();
        assert!(t2_read.is_some());

        // Tenant 1's resource should be gone
        let t1_read = backend
            .read(&tenant1, "Patient", "shared-id")
            .await
            .unwrap();
        assert!(t1_read.is_none());
    }

    #[tokio::test]
    async fn test_purge_all_single_type() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create multiple patients
        for i in 0..5 {
            backend
                .create(
                    &tenant,
                    "Patient",
                    json!({"id": format!("p{}", i)}),
                    FhirVersion::default(),
                )
                .await
                .unwrap();
        }

        // Create some observations too
        backend
            .create(&tenant, "Observation", json!({}), FhirVersion::default())
            .await
            .unwrap();

        // Purge all patients
        let count = backend.purge_all(&tenant, "Patient").await.unwrap();
        assert_eq!(count, 5);

        // Patients should be gone
        let patient_history = backend
            .history_type(&tenant, "Patient", &HistoryParams::new())
            .await
            .unwrap();
        assert!(patient_history.items.is_empty());

        // Observations should still exist
        let obs_history = backend
            .history_type(&tenant, "Observation", &HistoryParams::new())
            .await
            .unwrap();
        assert_eq!(obs_history.items.len(), 1);
    }

    #[tokio::test]
    async fn test_purge_all_empty_type() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Purging empty type should return 0
        let count = backend.purge_all(&tenant, "Patient").await.unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn test_purge_all_tenant_isolation() {
        let backend = create_test_backend();
        let tenant1 =
            TenantContext::new(TenantId::new("tenant-1"), TenantPermissions::full_access());
        let tenant2 =
            TenantContext::new(TenantId::new("tenant-2"), TenantPermissions::full_access());

        // Create patients in both tenants
        for i in 0..3 {
            backend
                .create(
                    &tenant1,
                    "Patient",
                    json!({"id": format!("t1-p{}", i)}),
                    FhirVersion::default(),
                )
                .await
                .unwrap();
        }
        for i in 0..2 {
            backend
                .create(
                    &tenant2,
                    "Patient",
                    json!({"id": format!("t2-p{}", i)}),
                    FhirVersion::default(),
                )
                .await
                .unwrap();
        }

        // Purge all patients from tenant 1
        let count = backend.purge_all(&tenant1, "Patient").await.unwrap();
        assert_eq!(count, 3);

        // Tenant 2's patients should still exist
        let t2_history = backend
            .history_type(&tenant2, "Patient", &HistoryParams::new())
            .await
            .unwrap();
        assert_eq!(t2_history.items.len(), 2);
    }

    // ========================================================================
    // DifferentialHistoryProvider Tests
    // ========================================================================

    #[tokio::test]
    async fn test_modified_since_basic() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Capture time before creating resources
        let before_create = Utc::now();

        // Create some resources
        backend
            .create(
                &tenant,
                "Patient",
                json!({"id": "p1"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        backend
            .create(
                &tenant,
                "Patient",
                json!({"id": "p2"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        backend
            .create(
                &tenant,
                "Observation",
                json!({"id": "o1"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        // Query for all resources modified since before_create
        let pagination = Pagination::default();
        let result = backend
            .modified_since(&tenant, None, before_create, &pagination)
            .await
            .unwrap();

        // Should find all 3 resources
        assert_eq!(result.items.len(), 3);
    }

    #[tokio::test]
    async fn test_modified_since_with_type_filter() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        let before_create = Utc::now();

        // Create different resource types
        backend
            .create(
                &tenant,
                "Patient",
                json!({"id": "p1"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        backend
            .create(
                &tenant,
                "Patient",
                json!({"id": "p2"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        backend
            .create(
                &tenant,
                "Observation",
                json!({"id": "o1"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        // Query for only Patient resources
        let pagination = Pagination::default();
        let result = backend
            .modified_since(&tenant, Some("Patient"), before_create, &pagination)
            .await
            .unwrap();

        // Should find only 2 patients
        assert_eq!(result.items.len(), 2);
        for resource in &result.items {
            assert_eq!(resource.resource_type(), "Patient");
        }
    }

    #[tokio::test]
    async fn test_modified_since_excludes_older() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create a resource
        backend
            .create(
                &tenant,
                "Patient",
                json!({"id": "old"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        // Wait a tiny bit and capture time
        let after_first = Utc::now();

        // Create another resource
        backend
            .create(
                &tenant,
                "Patient",
                json!({"id": "new"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        // Query for resources modified after the first creation
        let pagination = Pagination::default();
        let result = backend
            .modified_since(&tenant, None, after_first, &pagination)
            .await
            .unwrap();

        // Should find only the newer resource
        assert_eq!(result.items.len(), 1);
        assert_eq!(result.items[0].id(), "new");
    }

    #[tokio::test]
    async fn test_modified_since_tenant_isolation() {
        let backend = create_test_backend();
        let tenant1 =
            TenantContext::new(TenantId::new("tenant-1"), TenantPermissions::full_access());
        let tenant2 =
            TenantContext::new(TenantId::new("tenant-2"), TenantPermissions::full_access());

        let before_create = Utc::now();

        // Create resources in both tenants
        backend
            .create(
                &tenant1,
                "Patient",
                json!({"id": "t1-p1"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        backend
            .create(
                &tenant2,
                "Patient",
                json!({"id": "t2-p1"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        // Query tenant 1
        let pagination = Pagination::default();
        let result1 = backend
            .modified_since(&tenant1, None, before_create, &pagination)
            .await
            .unwrap();
        assert_eq!(result1.items.len(), 1);
        assert_eq!(result1.items[0].id(), "t1-p1");

        // Query tenant 2
        let result2 = backend
            .modified_since(&tenant2, None, before_create, &pagination)
            .await
            .unwrap();
        assert_eq!(result2.items.len(), 1);
        assert_eq!(result2.items[0].id(), "t2-p1");
    }

    #[tokio::test]
    async fn test_modified_since_excludes_deleted() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        let before_create = Utc::now();

        // Create and then delete a resource
        backend
            .create(
                &tenant,
                "Patient",
                json!({"id": "del-p1"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        backend.delete(&tenant, "Patient", "del-p1").await.unwrap();

        // Create another resource
        backend
            .create(
                &tenant,
                "Patient",
                json!({"id": "live-p1"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        // Query - deleted resources should be excluded
        let pagination = Pagination::default();
        let result = backend
            .modified_since(&tenant, None, before_create, &pagination)
            .await
            .unwrap();

        // Should only find the live resource
        assert_eq!(result.items.len(), 1);
        assert_eq!(result.items[0].id(), "live-p1");
    }

    #[tokio::test]
    async fn test_modified_since_pagination() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        let before_create = Utc::now();

        // Create multiple resources
        for i in 0..5 {
            backend
                .create(
                    &tenant,
                    "Patient",
                    json!({"id": format!("p{}", i)}),
                    FhirVersion::default(),
                )
                .await
                .unwrap();
        }

        // Get first page (2 items)
        let pagination = Pagination::cursor().with_count(2);
        let page1 = backend
            .modified_since(&tenant, None, before_create, &pagination)
            .await
            .unwrap();

        assert_eq!(page1.items.len(), 2);
        assert!(page1.page_info.has_next);
    }

    #[tokio::test]
    async fn test_modified_since_empty() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Query with no resources
        let pagination = Pagination::default();
        let result = backend
            .modified_since(&tenant, None, Utc::now(), &pagination)
            .await
            .unwrap();

        assert!(result.items.is_empty());
        assert!(!result.page_info.has_next);
    }

    #[tokio::test]
    async fn test_modified_since_returns_current_version() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        let before_create = Utc::now();

        // Create a resource and update it multiple times
        let p1 = backend
            .create(
                &tenant,
                "Patient",
                json!({"id": "p1", "name": "v1"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        let p1_v2 = backend
            .update(&tenant, &p1, json!({"id": "p1", "name": "v2"}))
            .await
            .unwrap();
        let _p1_v3 = backend
            .update(&tenant, &p1_v2, json!({"id": "p1", "name": "v3"}))
            .await
            .unwrap();

        // Query - should return only the current (latest) version
        let pagination = Pagination::default();
        let result = backend
            .modified_since(&tenant, None, before_create, &pagination)
            .await
            .unwrap();

        assert_eq!(result.items.len(), 1);
        assert_eq!(result.items[0].version_id(), "3");
    }

    // ========================================================================
    // History cursor tie-break keys and wrong-shape cursors (#2402)
    // ========================================================================

    /// The tests live in the lib because `SqliteBackend::get_connection` is
    /// `pub(crate)`: `tests/sqlite_tests.rs` cannot force `last_updated`.
    mod history_cursor_2402 {
        use super::*;
        use crate::error::SearchError;
        use chrono::{DateTime, FixedOffset, SecondsFormat};

        /// One history entry or modified resource, as `(resource_type, id, version_id)`.
        type HistoryKey = (String, String, String);

        /// Which paged read a test drives.
        #[derive(Clone, Copy, Debug)]
        enum Read {
            Type,
            System,
            Modified(Option<&'static str>),
        }

        /// The pagination a REST caller builds from the `next_cursor` of the
        /// page before: decoded with `Pagination::from_cursor`, never
        /// `with_cursor`, which silently drops a cursor it cannot decode.
        fn page_after(count: u32, next: Option<&str>) -> Pagination {
            match next {
                None => Pagination::new(count),
                Some(cursor) => Pagination::from_cursor(cursor)
                    .expect("next_cursor decodes")
                    .with_count(count),
            }
        }

        fn since() -> DateTime<Utc> {
            DateTime::parse_from_rfc3339("2000-01-01T00:00:00Z")
                .unwrap()
                .with_timezone(&Utc)
        }

        /// `2001-02-03T04:05:06.789012Z`: six significant fractional digits, so a
        /// cursor that truncated its timestamp would move the boundary.
        fn tie_instant() -> DateTime<Utc> {
            DateTime::parse_from_rfc3339("2001-02-03T04:05:06.789012Z")
                .unwrap()
                .with_timezone(&Utc)
        }

        /// One microsecond after [`tie_instant`]: a neighbour that is not in the tie.
        fn tie_instant_plus_1us() -> DateTime<Utc> {
            tie_instant() + chrono::Duration::microseconds(1)
        }

        fn history_key(entry: &HistoryEntry) -> HistoryKey {
            (
                entry.resource.resource_type().to_string(),
                entry.resource.id().to_string(),
                entry.resource.version_id().to_string(),
            )
        }

        fn resource_key(resource: &StoredResource) -> HistoryKey {
            (
                resource.resource_type().to_string(),
                resource.id().to_string(),
                resource.version_id().to_string(),
            )
        }

        fn key_list(keys: &[(&str, &str, &str)]) -> Vec<HistoryKey> {
            keys.iter()
                .map(|(resource_type, id, version)| {
                    (
                        resource_type.to_string(),
                        id.to_string(),
                        version.to_string(),
                    )
                })
                .collect()
        }

        /// The keys of versions `top` down to 1 of one resource, newest first.
        fn versions_desc(resource_type: &str, id: &str, top: u32) -> Vec<HistoryKey> {
            (1..=top)
                .rev()
                .map(|v| (resource_type.to_string(), id.to_string(), v.to_string()))
                .collect()
        }

        /// Creates `resource_type/id` and updates it until it has `versions`
        /// versions. Every update changes the content, so none is a no-op.
        async fn create_with_versions(
            backend: &SqliteBackend,
            tenant: &TenantContext,
            resource_type: &str,
            id: &str,
            versions: u32,
        ) {
            let mut current = backend
                .create(
                    tenant,
                    resource_type,
                    json!({"resourceType": resource_type, "id": id}),
                    FhirVersion::default(),
                )
                .await
                .unwrap();
            for v in 2..=versions {
                current = backend
                    .update(
                        tenant,
                        &current,
                        json!({"resourceType": resource_type, "id": id, "language": format!("v{v}")}),
                    )
                    .await
                    .unwrap();
            }
            assert_eq!(current.version_id(), versions.to_string());
        }

        /// Sets `last_updated` of the named rows of `table` (`resource_history`
        /// or `resources`) to `at`, in the text form the backend writes
        /// (`to_rfc3339`). `version` narrows it to one version of each id
        /// (history only). Returns the number of rows changed; the caller
        /// asserts it. The pooled connection is dropped before returning.
        fn force_last_updated(
            backend: &SqliteBackend,
            table: &str,
            tenant: &TenantContext,
            resource_type: &str,
            ids: &[&str],
            version: Option<&str>,
            at: DateTime<Utc>,
        ) -> usize {
            let conn = backend.get_connection().unwrap();
            let tenant_id = tenant.tenant_id().as_str();
            let at = at.to_rfc3339();
            let mut changed = 0;
            for id in ids {
                changed += match version {
                    Some(version) => conn.execute(
                        &format!(
                            "UPDATE {table} SET last_updated = ?1 \
                             WHERE tenant_id = ?2 AND resource_type = ?3 AND id = ?4 \
                             AND version_id = ?5"
                        ),
                        params![at, tenant_id, resource_type, id, version],
                    ),
                    None => conn.execute(
                        &format!(
                            "UPDATE {table} SET last_updated = ?1 \
                             WHERE tenant_id = ?2 AND resource_type = ?3 AND id = ?4"
                        ),
                        params![at, tenant_id, resource_type, id],
                    ),
                }
                .unwrap();
            }
            changed
        }

        /// One page of `read`, as keys.
        async fn read_keys(
            backend: &SqliteBackend,
            tenant: &TenantContext,
            read: Read,
            pagination: Pagination,
        ) -> StorageResult<Page<HistoryKey>> {
            match read {
                Read::Type | Read::System => {
                    let mut params = HistoryParams::new().include_deleted(true);
                    params.pagination = pagination;
                    let page = match read {
                        Read::Type => backend.history_type(tenant, "Patient", &params).await?,
                        _ => backend.history_system(tenant, &params).await?,
                    };
                    Ok(page.map(|entry| history_key(&entry)))
                }
                Read::Modified(resource_type) => backend
                    .modified_since(tenant, resource_type, since(), &pagination)
                    .await
                    .map(|page| page.map(|resource| resource_key(&resource))),
            }
        }

        /// Follows `next_cursor` from `start` (or the first page) to the last,
        /// `n` items at a time, and returns every key in the order it was
        /// served.
        ///
        /// Each page holds at most `n` items. A page that carries a next cursor
        /// is full and reports `has_next`; the page without one reports neither
        /// and ends the walk. A walk that does not end in 100 pages is looping.
        async fn walk_cursor_pages_from(
            start: Option<String>,
            n: u32,
            backend: &SqliteBackend,
            tenant: &TenantContext,
            read: Read,
        ) -> Vec<HistoryKey> {
            let mut next = start;
            let mut walked = Vec::new();
            for i in 0..100 {
                let page = read_keys(backend, tenant, read, page_after(n, next.as_deref()))
                    .await
                    .unwrap_or_else(|e| panic!("{read:?} count {n} page {i}: {e:?}"));
                assert!(
                    page.items.len() <= n as usize,
                    "{read:?} count {n} page {i}: {} items",
                    page.items.len()
                );
                let page_info = page.page_info;
                walked.extend(page.items);
                match page_info.next_cursor {
                    Some(cursor) => {
                        assert!(
                            page_info.has_next,
                            "{read:?} count {n} page {i}: cursor without has_next"
                        );
                        assert_eq!(
                            walked.len(),
                            (i + 1) * n as usize,
                            "{read:?} count {n} page {i}: a page with a next cursor must be full"
                        );
                        next = Some(cursor);
                    }
                    None => {
                        assert!(
                            !page_info.has_next,
                            "{read:?} count {n} page {i}: has_next without cursor"
                        );
                        return walked;
                    }
                }
            }
            panic!("{read:?} count {n}: the walk did not end within 100 pages");
        }

        async fn walk_cursor_pages(
            n: u32,
            backend: &SqliteBackend,
            tenant: &TenantContext,
            read: Read,
        ) -> Vec<HistoryKey> {
            walk_cursor_pages_from(None, n, backend, tenant, read).await
        }

        /// Everything on one page, in the database's own order.
        async fn oracle_keys(
            backend: &SqliteBackend,
            tenant: &TenantContext,
            read: Read,
        ) -> Vec<HistoryKey> {
            let page = read_keys(backend, tenant, read, Pagination::new(1000))
                .await
                .unwrap();
            assert!(page.page_info.next_cursor.is_none(), "{read:?}");
            assert!(!page.page_info.has_next, "{read:?}");
            page.items
        }

        /// A type-level history walk visits every version once when several
        /// versions of one id, and several ids, share a `last_updated` instant:
        /// the cursor carries the version as well as `(last_updated, id)`. Ten
        /// versions pin the numeric version order ('10' sorts before '9' as
        /// text) (#2402).
        #[tokio::test]
        async fn sqlite_history_type_cursor_walk_breaks_version_and_id_ties_2402() {
            let backend = create_test_backend();
            let tenant = create_test_tenant();

            create_with_versions(&backend, &tenant, "Patient", "n", 10).await;
            create_with_versions(&backend, &tenant, "Patient", "a", 3).await;
            for id in ["d1", "d2", "d3", "b", "c"] {
                create_with_versions(&backend, &tenant, "Patient", id, 1).await;
            }
            // Never in the Patient history.
            create_with_versions(&backend, &tenant, "Observation", "n", 2).await;

            // Sixteen versions of five ids share one instant; b's only version is
            // one microsecond later, and c's stays at the time of the write.
            for (ids, rows) in [(vec!["n"], 10), (vec!["a"], 3), (vec!["d1", "d2", "d3"], 3)] {
                assert_eq!(
                    force_last_updated(
                        &backend,
                        "resource_history",
                        &tenant,
                        "Patient",
                        &ids,
                        None,
                        tie_instant(),
                    ),
                    rows
                );
            }
            assert_eq!(
                force_last_updated(
                    &backend,
                    "resource_history",
                    &tenant,
                    "Patient",
                    &["b"],
                    None,
                    tie_instant_plus_1us(),
                ),
                1
            );

            // Newest instant first; at the tied instant id DESC, then version DESC.
            let mut expected = key_list(&[("Patient", "c", "1"), ("Patient", "b", "1")]);
            expected.extend(versions_desc("Patient", "n", 10));
            expected.extend(key_list(&[
                ("Patient", "d3", "1"),
                ("Patient", "d2", "1"),
                ("Patient", "d1", "1"),
            ]));
            expected.extend(versions_desc("Patient", "a", 3));

            let oracle = oracle_keys(&backend, &tenant, Read::Type).await;
            assert_eq!(oracle, expected);

            for n in 1..=4u32 {
                let walked = walk_cursor_pages(n, &backend, &tenant, Read::Type).await;
                assert_eq!(walked, oracle, "count {n}");
            }
        }

        /// A system-level history walk visits every version once when versions of
        /// one id, and the same id in several types, share a `last_updated`
        /// instant (#2402).
        #[tokio::test]
        async fn sqlite_history_system_cursor_walk_breaks_version_and_type_ties_2402() {
            let backend = create_test_backend();
            let tenant = create_test_tenant();

            create_with_versions(&backend, &tenant, "Observation", "x", 10).await;
            create_with_versions(&backend, &tenant, "Patient", "x", 3).await;
            create_with_versions(&backend, &tenant, "Encounter", "x", 1).await;
            create_with_versions(&backend, &tenant, "Patient", "y", 1).await;

            // Fourteen versions of "x" in three types share one instant;
            // Patient/y is one microsecond later.
            for (resource_type, rows) in [("Observation", 10), ("Patient", 3), ("Encounter", 1)] {
                assert_eq!(
                    force_last_updated(
                        &backend,
                        "resource_history",
                        &tenant,
                        resource_type,
                        &["x"],
                        None,
                        tie_instant(),
                    ),
                    rows
                );
            }
            assert_eq!(
                force_last_updated(
                    &backend,
                    "resource_history",
                    &tenant,
                    "Patient",
                    &["y"],
                    None,
                    tie_instant_plus_1us(),
                ),
                1
            );

            // Newest instant first; at the tied instant resource_type DESC, then
            // version DESC.
            let mut expected = key_list(&[("Patient", "y", "1")]);
            expected.extend(versions_desc("Patient", "x", 3));
            expected.extend(versions_desc("Observation", "x", 10));
            expected.extend(versions_desc("Encounter", "x", 1));

            let oracle = oracle_keys(&backend, &tenant, Read::System).await;
            assert_eq!(oracle, expected);

            for n in 1..=4u32 {
                let walked = walk_cursor_pages(n, &backend, &tenant, Read::System).await;
                assert_eq!(walked, oracle, "count {n}");
            }
        }

        /// Creates the resources of the `modified_since` tie tests and forces
        /// their `last_updated`: five resources of three types, "x" in all
        /// three, share one instant; Patient/z is one microsecond later and
        /// Observation/w keeps the time of the write.
        async fn seed_modified_since_ties(backend: &SqliteBackend, tenant: &TenantContext) {
            for (resource_type, id) in [
                ("Patient", "x"),
                ("Observation", "x"),
                ("Encounter", "x"),
                ("Patient", "y"),
                ("Observation", "y"),
                ("Patient", "z"),
                ("Observation", "w"),
            ] {
                create_with_versions(backend, tenant, resource_type, id, 1).await;
            }
            for (resource_type, ids, rows) in [
                ("Patient", vec!["x", "y"], 2),
                ("Observation", vec!["x", "y"], 2),
                ("Encounter", vec!["x"], 1),
            ] {
                assert_eq!(
                    force_last_updated(
                        backend,
                        "resources",
                        tenant,
                        resource_type,
                        &ids,
                        None,
                        tie_instant(),
                    ),
                    rows
                );
            }
            assert_eq!(
                force_last_updated(
                    backend,
                    "resources",
                    tenant,
                    "Patient",
                    &["z"],
                    None,
                    tie_instant_plus_1us(),
                ),
                1
            );
        }

        /// A `modified_since` walk visits every resource once when the same id
        /// in several types shares a `last_updated` instant, with and without a
        /// type filter: the order and the cursor carry `resource_type` (#2402).
        #[tokio::test]
        async fn sqlite_modified_since_cursor_walk_breaks_type_ties_2402() {
            let backend = create_test_backend();
            let tenant = create_test_tenant();
            seed_modified_since_ties(&backend, &tenant).await;

            // Oldest instant first; at the tied instant resource_type ASC, then id ASC.
            for (resource_type, expected) in [
                (
                    None,
                    key_list(&[
                        ("Encounter", "x", "1"),
                        ("Observation", "x", "1"),
                        ("Observation", "y", "1"),
                        ("Patient", "x", "1"),
                        ("Patient", "y", "1"),
                        ("Patient", "z", "1"),
                        ("Observation", "w", "1"),
                    ]),
                ),
                (
                    Some("Patient"),
                    key_list(&[
                        ("Patient", "x", "1"),
                        ("Patient", "y", "1"),
                        ("Patient", "z", "1"),
                    ]),
                ),
            ] {
                let read = Read::Modified(resource_type);
                let oracle = oracle_keys(&backend, &tenant, read).await;
                assert_eq!(oracle, expected, "{read:?}");

                for n in 1..=4u32 {
                    let walked = walk_cursor_pages(n, &backend, &tenant, read).await;
                    assert_eq!(walked, oracle, "{read:?}, count {n}");
                }
            }
        }

        /// A cursor that decodes but does not fit the read it is sent to, or
        /// whose timestamp is not a timestamp, is a bad request
        /// (`InvalidCursor`), not "no cursor": it must never restart the read
        /// at page 1 (#2402, #1120).
        #[tokio::test]
        async fn sqlite_history_cursor_wrong_shape_is_invalid_cursor_2402() {
            let backend = create_test_backend();
            let tenant = create_test_tenant();
            create_with_versions(&backend, &tenant, "Patient", "x", 2).await;

            // A valid timestamp, so only the shape is wrong.
            let ts = tie_instant().to_rfc3339();
            let s = |v: &str| CursorValue::String(v.to_string());
            let n = CursorValue::Number;

            let check = |label: String, read: Read, values: Vec<CursorValue>, resource_id: &str| {
                // The cursor as a REST caller would hold it: encoded, then decoded.
                let cursor = PageCursor::new(values, resource_id).encode();
                (label, read, page_after(2, Some(&cursor)), cursor)
            };

            let mut cases = Vec::new();
            let type_cases: Vec<(&str, Vec<CursorValue>)> = vec![
                ("empty", vec![]),
                ("old (ts, id)", vec![s(&ts), s("x")]),
                ("system cursor", vec![s(&ts), s("Patient"), s("x"), n(1)]),
                ("modified_since cursor", vec![s(&ts), s("Patient"), s("x")]),
                ("number for timestamp", vec![n(1), s("x"), n(1)]),
                ("string version", vec![s(&ts), s("x"), s("1")]),
                ("null version", vec![s(&ts), s("x"), CursorValue::Null]),
                ("too long", vec![s(&ts), s("x"), n(1), n(1)]),
            ];
            for (label, values) in type_cases {
                cases.push(check(
                    format!("history_type, {label}"),
                    Read::Type,
                    values,
                    "Patient",
                ));
            }
            let system_cases: Vec<(&str, Vec<CursorValue>)> = vec![
                ("empty", vec![]),
                ("old (ts, type, id)", vec![s(&ts), s("Patient"), s("x")]),
                ("type cursor", vec![s(&ts), s("x"), n(1)]),
                (
                    "number for timestamp",
                    vec![n(1), s("Patient"), s("x"), n(1)],
                ),
                ("string version", vec![s(&ts), s("Patient"), s("x"), s("1")]),
                ("too long", vec![s(&ts), s("Patient"), s("x"), n(1), n(1)]),
            ];
            for (label, values) in system_cases {
                cases.push(check(
                    format!("history_system, {label}"),
                    Read::System,
                    values,
                    "system",
                ));
            }
            let modified_cases: Vec<(&str, Vec<CursorValue>)> = vec![
                ("empty", vec![]),
                ("old (ts, id)", vec![s(&ts), s("x")]),
                ("type cursor", vec![s(&ts), s("x"), n(1)]),
                ("system cursor", vec![s(&ts), s("Patient"), s("x"), n(1)]),
                ("number for timestamp", vec![n(1), s("Patient"), s("x")]),
                ("number for id", vec![s(&ts), s("Patient"), n(1)]),
            ];
            for resource_type in [None, Some("Patient")] {
                for (label, values) in &modified_cases {
                    cases.push(check(
                        format!("modified_since({resource_type:?}), {label}"),
                        Read::Modified(resource_type),
                        values.clone(),
                        "modified_since",
                    ));
                }
            }
            // The right shape for each read, with a timestamp that is not one.
            for bad in ["not-a-timestamp", "", "2001-02-03"] {
                cases.push(check(
                    format!("history_type, timestamp {bad:?}"),
                    Read::Type,
                    vec![s(bad), s("x"), n(1)],
                    "Patient",
                ));
                cases.push(check(
                    format!("history_system, timestamp {bad:?}"),
                    Read::System,
                    vec![s(bad), s("Patient"), s("x"), n(1)],
                    "system",
                ));
                for resource_type in [None, Some("Patient")] {
                    cases.push(check(
                        format!("modified_since({resource_type:?}), timestamp {bad:?}"),
                        Read::Modified(resource_type),
                        vec![s(bad), s("Patient"), s("x")],
                        "modified_since",
                    ));
                }
            }

            for (label, read, pagination, cursor) in cases {
                match read_keys(&backend, &tenant, read, pagination).await {
                    Err(StorageError::Search(SearchError::InvalidCursor { cursor: got })) => {
                        assert_eq!(got, cursor, "{label}");
                    }
                    Err(other) => panic!("{label}: expected InvalidCursor, got {other:?}"),
                    Ok(_) => panic!("{label}: expected InvalidCursor, got a page"),
                }
            }
        }

        /// A cursor of the right shape and with a valid timestamp that another
        /// read wrote is a bad request, not a position in this read. A
        /// `Patient/_history` cursor and an `Observation/_history` cursor have
        /// the same shape, so without the check one silently skips versions of
        /// the other. A cursor each read wrote is still accepted by that read
        /// (#2402).
        #[tokio::test]
        async fn sqlite_history_cursor_from_another_read_is_invalid_cursor_2402() {
            let backend = create_test_backend();
            let tenant = create_test_tenant();
            create_with_versions(&backend, &tenant, "Patient", "x", 3).await;
            create_with_versions(&backend, &tenant, "Observation", "o", 3).await;

            let ts = tie_instant().to_rfc3339();
            let s = |v: &str| CursorValue::String(v.to_string());
            let n = CursorValue::Number;
            let check = |label: String, read: Read, values: Vec<CursorValue>, resource_id: &str| {
                let cursor = PageCursor::new(values, resource_id).encode();
                (label, read, page_after(2, Some(&cursor)), cursor)
            };

            // The right shape for each read, written by another read.
            let mut cases = Vec::new();
            for resource_id in ["Observation", "system", "modified_since", ""] {
                cases.push(check(
                    format!("history_type, resource_id {resource_id:?}"),
                    Read::Type,
                    vec![s(&ts), s("x"), n(1)],
                    resource_id,
                ));
            }
            for resource_id in ["Patient", "modified_since", ""] {
                cases.push(check(
                    format!("history_system, resource_id {resource_id:?}"),
                    Read::System,
                    vec![s(&ts), s("Patient"), s("x"), n(1)],
                    resource_id,
                ));
            }
            for resource_type in [None, Some("Patient")] {
                for resource_id in ["Patient", "system", ""] {
                    cases.push(check(
                        format!("modified_since({resource_type:?}), resource_id {resource_id:?}"),
                        Read::Modified(resource_type),
                        vec![s(&ts), s("Patient"), s("x")],
                        resource_id,
                    ));
                }
            }
            for (label, read, pagination, cursor) in cases {
                match read_keys(&backend, &tenant, read, pagination).await {
                    Err(StorageError::Search(SearchError::InvalidCursor { cursor: got })) => {
                        assert_eq!(got, cursor, "{label}");
                    }
                    Err(other) => panic!("{label}: expected InvalidCursor, got {other:?}"),
                    Ok(_) => panic!("{label}: expected InvalidCursor, got a page"),
                }
            }

            // A real cursor of one type's history sent to another's.
            let page_of = |resource_type: &'static str, pagination: Pagination| {
                let backend = &backend;
                let tenant = &tenant;
                async move {
                    let mut params = HistoryParams::new();
                    params.pagination = pagination;
                    backend.history_type(tenant, resource_type, &params).await
                }
            };
            let patient_page = page_of("Patient", Pagination::new(1)).await.unwrap();
            let patient_cursor = patient_page.page_info.next_cursor.expect("a next cursor");
            let observation_page = page_of("Observation", Pagination::new(1)).await.unwrap();
            let observation_cursor = observation_page
                .page_info
                .next_cursor
                .expect("a next cursor");
            for (label, resource_type, cursor) in [
                (
                    "Patient cursor to Observation",
                    "Observation",
                    &patient_cursor,
                ),
                (
                    "Observation cursor to Patient",
                    "Patient",
                    &observation_cursor,
                ),
            ] {
                match page_of(resource_type, page_after(1, Some(cursor))).await {
                    Err(StorageError::Search(SearchError::InvalidCursor { cursor: got })) => {
                        assert_eq!(&got, cursor, "{label}");
                    }
                    Err(other) => panic!("{label}: expected InvalidCursor, got {other:?}"),
                    Ok(_) => panic!("{label}: expected InvalidCursor, got a page"),
                }
            }

            // The same cursors, sent back to the read that wrote them, page on.
            for (resource_type, cursor, id) in [
                ("Patient", &patient_cursor, "x"),
                ("Observation", &observation_cursor, "o"),
            ] {
                let page = page_of(resource_type, page_after(1, Some(cursor)))
                    .await
                    .unwrap();
                assert_eq!(page.items.len(), 1, "{resource_type}");
                assert_eq!(page.items[0].resource.id(), id, "{resource_type}");
                assert_eq!(page.items[0].resource.version_id(), "2", "{resource_type}");
            }
        }

        /// An instance history cursor is exactly `[version]`, written for that
        /// instance. Any other shape, a version that is not an integer, or a
        /// cursor written for another instance is a bad request
        /// (`InvalidCursor`), not "no cursor": it must never restart the read
        /// at page 1 (#2402). A cursor the read wrote is still accepted.
        #[tokio::test]
        async fn sqlite_history_instance_cursor_that_does_not_fit_is_invalid_cursor_2402() {
            let backend = create_test_backend();
            let tenant = create_test_tenant();
            create_with_versions(&backend, &tenant, "Patient", "x", 3).await;
            create_with_versions(&backend, &tenant, "Patient", "y", 2).await;

            let ts = tie_instant().to_rfc3339();
            let s = |v: &str| CursorValue::String(v.to_string());
            let n = CursorValue::Number;
            let versions_of = |page: Page<HistoryEntry>| -> Vec<String> {
                page.items
                    .iter()
                    .map(|entry| entry.resource.version_id().to_string())
                    .collect()
            };
            let instance_page = |id: &'static str, pagination: Pagination| {
                let backend = &backend;
                let tenant = &tenant;
                async move {
                    let mut params = HistoryParams::new();
                    params.pagination = pagination;
                    backend
                        .history_instance(tenant, "Patient", id, &params)
                        .await
                }
            };

            let cases: Vec<(&str, Vec<CursorValue>, &str)> = vec![
                ("empty", vec![], "x"),
                ("number for version", vec![n(2)], "x"),
                ("null for version", vec![CursorValue::Null], "x"),
                ("non-integer version", vec![s("two")], "x"),
                ("empty version", vec![s("")], "x"),
                ("fractional version", vec![s("1.5")], "x"),
                ("version beyond i64", vec![s("99999999999999999999")], "x"),
                ("two values", vec![s("2"), s("1")], "x"),
                ("version and id", vec![s("2"), s("x")], "x"),
                ("type cursor", vec![s(&ts), s("x"), n(2)], "Patient"),
                ("written for another instance", vec![s("2")], "y"),
                ("no resource_id", vec![s("2")], ""),
            ];
            for (label, values, resource_id) in cases {
                let cursor = PageCursor::new(values, resource_id).encode();
                match instance_page("x", page_after(2, Some(&cursor))).await {
                    Err(StorageError::Search(SearchError::InvalidCursor { cursor: got })) => {
                        assert_eq!(got, cursor, "{label}");
                    }
                    Err(other) => panic!("{label}: expected InvalidCursor, got {other:?}"),
                    Ok(_) => panic!("{label}: expected InvalidCursor, got a page"),
                }
            }

            // A real cursor of one instance sent to another.
            let y_page = instance_page("y", Pagination::new(1)).await.unwrap();
            let y_cursor = y_page.page_info.next_cursor.expect("a next cursor");
            match instance_page("x", page_after(1, Some(&y_cursor))).await {
                Err(StorageError::Search(SearchError::InvalidCursor { cursor: got })) => {
                    assert_eq!(got, y_cursor);
                }
                Err(other) => panic!("expected InvalidCursor, got {other:?}"),
                Ok(_) => panic!("expected InvalidCursor, got a page"),
            }

            // The cursors the read wrote: a walk visits every version once.
            for count in 1..=3u32 {
                let mut next: Option<String> = None;
                let mut walked = Vec::new();
                for i in 0..10 {
                    let page = instance_page("x", page_after(count, next.as_deref()))
                        .await
                        .unwrap_or_else(|e| panic!("count {count} page {i}: {e:?}"));
                    next = page.page_info.next_cursor.clone();
                    walked.extend(versions_of(page));
                    if next.is_none() {
                        break;
                    }
                }
                assert_eq!(walked, ["3", "2", "1"], "count {count}");
            }
        }

        /// The cursor timestamp is compared as text, so an offset form of the
        /// same instant must page like the UTC form the backend wrote: `+01:00`
        /// and `Z` forms, which are what a client may hold (#2402).
        #[tokio::test]
        async fn sqlite_history_cursor_with_offset_timestamp_pages_like_utc_2402() {
            let backend = create_test_backend();
            let tenant = create_test_tenant();

            // Six Patients whose first version is one second apart, newest p5.
            for k in 0..6u32 {
                let id = format!("p{k}");
                create_with_versions(&backend, &tenant, "Patient", &id, 1).await;
                for table in ["resource_history", "resources"] {
                    assert_eq!(
                        force_last_updated(
                            &backend,
                            table,
                            &tenant,
                            "Patient",
                            &[id.as_str()],
                            None,
                            tie_instant() + chrono::Duration::seconds(i64::from(k)),
                        ),
                        1
                    );
                }
            }

            // The same instant with its sub-seconds spelled as a client might.
            let plus_one_hour = |ts: &str| {
                DateTime::parse_from_rfc3339(ts)
                    .unwrap()
                    .with_timezone(&FixedOffset::east_opt(3600).unwrap())
                    .to_rfc3339()
            };
            let zulu = |ts: &str| {
                DateTime::parse_from_rfc3339(ts)
                    .unwrap()
                    .to_rfc3339_opts(SecondsFormat::AutoSi, true)
            };
            let rewrite = |cursor: &str, form: &dyn Fn(&str) -> String| -> String {
                let decoded = PageCursor::decode(cursor).unwrap();
                let mut values = decoded.sort_values().to_vec();
                let rewritten = match &values[0] {
                    CursorValue::String(ts) => form(ts),
                    other => panic!("the timestamp key is {other:?}"),
                };
                values[0] = CursorValue::String(rewritten);
                PageCursor::new(values, decoded.resource_id()).encode()
            };

            for read in [Read::Type, Read::System, Read::Modified(None)] {
                let oracle = oracle_keys(&backend, &tenant, read).await;
                assert_eq!(oracle.len(), 6, "{read:?}");

                let page1 = read_keys(&backend, &tenant, read, Pagination::new(2))
                    .await
                    .unwrap();
                assert_eq!(page1.items, oracle[..2], "{read:?}");
                let cursor = page1.page_info.next_cursor.expect("a next cursor");

                let page2 = read_keys(&backend, &tenant, read, page_after(2, Some(&cursor)))
                    .await
                    .unwrap();
                assert_eq!(page2.items, oracle[2..4], "{read:?}");

                for (form, rewritten) in [
                    ("+01:00", rewrite(&cursor, &plus_one_hour)),
                    ("Z", rewrite(&cursor, &zulu)),
                ] {
                    assert_ne!(rewritten, cursor, "{read:?} {form}: the form must differ");
                    let page = read_keys(&backend, &tenant, read, page_after(2, Some(&rewritten)))
                        .await
                        .unwrap();
                    assert_eq!(page.items, page2.items, "{read:?} {form}");
                    assert_eq!(
                        page.page_info.next_cursor.is_some(),
                        page2.page_info.next_cursor.is_some(),
                        "{read:?} {form}"
                    );

                    let tail =
                        walk_cursor_pages_from(Some(rewritten), 2, &backend, &tenant, read).await;
                    assert_eq!(tail, oracle[2..], "{read:?} {form}: walk from the cursor");
                }
            }
        }

        /// `cursor_timestamp` yields the text form the backend stores, so a
        /// stored value round-trips unchanged and an offset or padded form of
        /// the same instant compares at the right place; a value that does not
        /// parse is `InvalidCursor` (#2402).
        #[tokio::test]
        async fn sqlite_cursor_timestamp_is_the_stored_text_form_2402() {
            let cursor = PageCursor::new(
                vec![
                    CursorValue::String("not-a-timestamp".to_string()),
                    CursorValue::String("x".to_string()),
                    CursorValue::Number(1),
                ],
                "Patient",
            );

            // The form the backend writes, at every sub-second width chrono prints.
            let whole_second = DateTime::parse_from_rfc3339("2001-02-03T04:05:06Z")
                .unwrap()
                .with_timezone(&Utc);
            for sub_second in [
                chrono::Duration::zero(),
                chrono::Duration::milliseconds(789),
                chrono::Duration::microseconds(789_012),
                chrono::Duration::nanoseconds(789_012_345),
                chrono::Duration::nanoseconds(1),
            ] {
                let stored = (whole_second + sub_second).to_rfc3339();
                assert_eq!(cursor_timestamp(&cursor, &stored).unwrap(), stored);
            }

            // Other spellings of one instant become the stored form.
            for form in [
                "2001-02-03T05:05:06.789012+01:00",
                "2001-02-03T04:05:06.789012Z",
                "2001-02-03T04:05:06.789012000+00:00",
            ] {
                assert_eq!(
                    cursor_timestamp(&cursor, form).unwrap(),
                    "2001-02-03T04:05:06.789012+00:00",
                    "{form}"
                );
            }

            // What a real write stores is a fixed point.
            let backend = create_test_backend();
            let tenant = create_test_tenant();
            create_with_versions(&backend, &tenant, "Patient", "x", 1).await;
            let stored: Vec<String> = {
                let conn = backend.get_connection().unwrap();
                ["resources", "resource_history"]
                    .into_iter()
                    .map(|table| {
                        conn.query_row(
                            &format!(
                                "SELECT last_updated FROM {table} \
                                 WHERE tenant_id = ?1 AND resource_type = 'Patient' AND id = 'x'"
                            ),
                            params![tenant.tenant_id().as_str()],
                            |row| row.get::<_, String>(0),
                        )
                        .unwrap()
                    })
                    .collect()
            };
            for stored in stored {
                assert_eq!(cursor_timestamp(&cursor, &stored).unwrap(), stored);
            }

            for value in ["not-a-timestamp", "", "2001-02-03"] {
                match cursor_timestamp(&cursor, value) {
                    Err(StorageError::Search(SearchError::InvalidCursor { cursor: got })) => {
                        assert_eq!(got, cursor.encode(), "{value:?}");
                    }
                    other => panic!("{value:?}: expected InvalidCursor, got {other:?}"),
                }
            }
        }
    }

    // ========================================================================
    // ConditionalStorage Tests
    // ========================================================================

    #[tokio::test]
    async fn test_conditional_create_no_match() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create with no matching resources
        let result = backend
            .conditional_create(
                &tenant,
                "Patient",
                json!({"identifier": [{"value": "12345"}]}),
                "identifier=99999", // No match
                FhirVersion::default(),
            )
            .await
            .unwrap();

        match result {
            ConditionalCreateResult::Created(resource) => {
                assert_eq!(resource.resource_type(), "Patient");
            }
            _ => panic!("Expected Created result"),
        }
    }

    #[tokio::test]
    async fn test_conditional_create_single_match() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create an existing resource
        let existing = backend
            .create(
                &tenant,
                "Patient",
                json!({"id": "p1", "identifier": [{"value": "12345"}]}),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        // Conditional create with matching identifier
        let result = backend
            .conditional_create(
                &tenant,
                "Patient",
                json!({"identifier": [{"value": "12345"}]}),
                "identifier=12345",
                FhirVersion::default(),
            )
            .await
            .unwrap();

        match result {
            ConditionalCreateResult::Exists(resource) => {
                assert_eq!(resource.id(), existing.id());
            }
            _ => panic!("Expected Exists result"),
        }
    }

    #[tokio::test]
    async fn test_conditional_create_by_id() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create an existing resource
        backend
            .create(
                &tenant,
                "Patient",
                json!({"id": "p1"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        // Conditional create with _id parameter
        let result = backend
            .conditional_create(
                &tenant,
                "Patient",
                json!({}),
                "_id=p1",
                FhirVersion::default(),
            )
            .await
            .unwrap();

        match result {
            ConditionalCreateResult::Exists(resource) => {
                assert_eq!(resource.id(), "p1");
            }
            _ => panic!("Expected Exists result"),
        }
    }

    #[tokio::test]
    async fn test_conditional_update_single_match() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create an existing resource
        backend
            .create(
                &tenant,
                "Patient",
                json!({"id": "p1", "identifier": [{"value": "12345"}], "active": false}),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        // Conditional update
        let result = backend
            .conditional_update(
                &tenant,
                "Patient",
                json!({"id": "p1", "identifier": [{"value": "12345"}], "active": true}),
                "identifier=12345",
                false,
                FhirVersion::default(),
                &crate::core::EntityTagPrecondition::Absent,
            )
            .await
            .unwrap();

        match result {
            ConditionalUpdateResult::Updated(resource) => {
                assert_eq!(resource.version_id(), "2");
            }
            _ => panic!("Expected Updated result"),
        }
    }

    #[tokio::test]
    async fn test_conditional_update_no_match_no_upsert() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Conditional update with no match and upsert=false
        let result = backend
            .conditional_update(
                &tenant,
                "Patient",
                json!({"identifier": [{"value": "99999"}]}),
                "identifier=99999",
                false,
                FhirVersion::default(),
                &crate::core::EntityTagPrecondition::Absent,
            )
            .await
            .unwrap();

        match result {
            ConditionalUpdateResult::NoMatch => {}
            _ => panic!("Expected NoMatch result"),
        }
    }

    #[tokio::test]
    async fn test_conditional_update_no_match_with_upsert() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Conditional update with no match and upsert=true
        let result = backend
            .conditional_update(
                &tenant,
                "Patient",
                json!({"identifier": [{"value": "new-id"}]}),
                "identifier=new-id",
                true,
                FhirVersion::default(),
                &crate::core::EntityTagPrecondition::Absent,
            )
            .await
            .unwrap();

        match result {
            ConditionalUpdateResult::Created(resource) => {
                assert_eq!(resource.resource_type(), "Patient");
            }
            _ => panic!("Expected Created result"),
        }
    }

    #[tokio::test]
    async fn test_conditional_delete_single_match() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create a resource
        backend
            .create(
                &tenant,
                "Patient",
                json!({"id": "p1"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        // Conditional delete
        let result = backend
            .conditional_delete(
                &tenant,
                "Patient",
                "_id=p1",
                &crate::core::EntityTagPrecondition::Absent,
            )
            .await
            .unwrap();

        match result {
            ConditionalDeleteResult::Deleted(_) => {
                // Verify resource is deleted (read returns Gone error or None)
                let read_result = backend.read(&tenant, "Patient", "p1").await;
                match read_result {
                    Ok(None) => {}                                                // Resource not found
                    Err(StorageError::Resource(ResourceError::Gone { .. })) => {} // Soft deleted
                    other => panic!("Expected None or Gone, got {:?}", other),
                }
            }
            _ => panic!("Expected Deleted result"),
        }
    }

    #[tokio::test]
    async fn test_conditional_delete_no_match() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Conditional delete with no match
        let result = backend
            .conditional_delete(
                &tenant,
                "Patient",
                "_id=nonexistent",
                &crate::core::EntityTagPrecondition::Absent,
            )
            .await
            .unwrap();

        match result {
            ConditionalDeleteResult::NoMatch => {}
            _ => panic!("Expected NoMatch result"),
        }
    }

    #[tokio::test]
    async fn test_conditional_operations_tenant_isolation() {
        let backend = create_test_backend();
        let tenant1 =
            TenantContext::new(TenantId::new("tenant-1"), TenantPermissions::full_access());
        let tenant2 =
            TenantContext::new(TenantId::new("tenant-2"), TenantPermissions::full_access());

        // Create resource in tenant 1
        backend
            .create(
                &tenant1,
                "Patient",
                json!({"id": "shared-id"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        // Conditional create in tenant 2 should not find tenant 1's resource
        let result = backend
            .conditional_create(
                &tenant2,
                "Patient",
                json!({}),
                "_id=shared-id",
                FhirVersion::default(),
            )
            .await
            .unwrap();

        match result {
            ConditionalCreateResult::Created(_) => {}
            _ => panic!("Expected Created result (tenant isolation)"),
        }
    }

    // ========================================================================
    // Conditional Patch Tests
    // ========================================================================

    #[tokio::test]
    async fn test_conditional_patch_json_patch() {
        use crate::core::PatchFormat;

        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create a resource
        backend
            .create(
                &tenant,
                "Patient",
                json!({"id": "p1", "active": false, "name": [{"family": "Smith"}]}),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        // Apply a JSON Patch
        let patch = PatchFormat::JsonPatch(json!([
            {"op": "replace", "path": "/active", "value": true}
        ]));

        let result = backend
            .conditional_patch(
                &tenant,
                "Patient",
                "_id=p1",
                &patch,
                &crate::core::EntityTagPrecondition::Absent,
            )
            .await
            .unwrap();

        match result {
            crate::core::ConditionalPatchResult::Patched(resource) => {
                assert_eq!(resource.content()["active"], json!(true));
            }
            _ => panic!("Expected Patched result"),
        }
    }

    #[tokio::test]
    async fn test_conditional_patch_merge_patch() {
        use crate::core::PatchFormat;

        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create a resource
        backend
            .create(
                &tenant,
                "Patient",
                json!({"id": "p1", "active": false, "gender": "unknown"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        // Apply a merge patch
        let patch = PatchFormat::MergePatch(json!({
            "active": true,
            "gender": null  // null removes the field
        }));

        let result = backend
            .conditional_patch(
                &tenant,
                "Patient",
                "_id=p1",
                &patch,
                &crate::core::EntityTagPrecondition::Absent,
            )
            .await
            .unwrap();

        match result {
            crate::core::ConditionalPatchResult::Patched(resource) => {
                assert_eq!(resource.content()["active"], json!(true));
                assert!(resource.content().get("gender").is_none());
            }
            _ => panic!("Expected Patched result"),
        }
    }

    #[tokio::test]
    async fn test_conditional_patch_no_match() {
        use crate::core::PatchFormat;

        let backend = create_test_backend();
        let tenant = create_test_tenant();

        let patch = PatchFormat::JsonPatch(json!([
            {"op": "replace", "path": "/active", "value": true}
        ]));

        let result = backend
            .conditional_patch(
                &tenant,
                "Patient",
                "_id=nonexistent",
                &patch,
                &crate::core::EntityTagPrecondition::Absent,
            )
            .await
            .unwrap();

        match result {
            crate::core::ConditionalPatchResult::NoMatch => {}
            _ => panic!("Expected NoMatch result"),
        }
    }

    // ========================================================================
    // BundleProvider Tests
    // ========================================================================

    /// #350: bundle-created resources must be stamped with the bundle's
    /// negotiated version, not the compile-time default.
    ///
    /// This covers the transaction arm only. The batch arm is executed by the
    /// REST layer, and its half of #350 is pinned by
    /// `batch_entries_stamp_the_configured_default` in
    /// `helios-rest/tests/default_version_fallback.rs`.
    #[cfg(feature = "R5")]
    #[tokio::test]
    async fn test_bundle_writes_stamp_the_negotiated_version() {
        use crate::core::transaction::BundleProvider;

        let backend = create_test_backend();
        let tenant = create_test_tenant();

        let entry = |id: &str| BundleEntry {
            method: BundleMethod::Post,
            url: "Patient".to_string(),
            resource: Some(json!({"resourceType": "Patient", "id": id})),
            if_match: None,
            if_none_match: None,
            if_none_exist: None,
            full_url: None,
            criteria: None,
            update_only: false,
        };

        let tx_result = backend
            .process_transaction(&tenant, vec![entry("tx-r5")], helios_fhir::FhirVersion::R5)
            .await
            .unwrap();
        assert_eq!(tx_result.entries[0].status, 201);

        let stored = backend
            .read(&tenant, "Patient", "tx-r5")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            stored.fhir_version(),
            helios_fhir::FhirVersion::R5,
            "tx-r5 should be stamped R5"
        );
    }

    #[tokio::test]
    async fn test_transaction_all_or_nothing() {
        use crate::core::transaction::BundleProvider;

        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create a resource first
        backend
            .create(
                &tenant,
                "Patient",
                json!({"id": "existing"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        let entries = vec![
            // This should succeed
            BundleEntry {
                method: BundleMethod::Post,
                url: "Patient".to_string(),
                resource: Some(json!({"resourceType": "Patient", "id": "tx-p1"})),
                if_match: None,
                if_none_match: None,
                if_none_exist: None,
                full_url: None,
                criteria: None,
                update_only: false,
            },
            // This should fail (duplicate ID)
            BundleEntry {
                method: BundleMethod::Post,
                url: "Patient".to_string(),
                resource: Some(json!({"resourceType": "Patient", "id": "existing"})),
                if_match: None,
                if_none_match: None,
                if_none_exist: None,
                full_url: None,
                criteria: None,
                update_only: false,
            },
        ];

        let result = backend
            .process_transaction(&tenant, entries, helios_fhir::FhirVersion::default())
            .await;

        // Should fail
        assert!(result.is_err());

        // First resource should NOT have been created (rollback)
        let read = backend.read(&tenant, "Patient", "tx-p1").await.unwrap();
        assert!(read.is_none());
    }

    #[tokio::test]
    async fn test_transaction_success() {
        use crate::core::transaction::BundleProvider;

        let backend = create_test_backend();
        let tenant = create_test_tenant();

        let entries = vec![
            BundleEntry {
                method: BundleMethod::Post,
                url: "Patient".to_string(),
                resource: Some(json!({"resourceType": "Patient", "id": "tx-success-1"})),
                if_match: None,
                if_none_match: None,
                if_none_exist: None,
                full_url: None,
                criteria: None,
                update_only: false,
            },
            BundleEntry {
                method: BundleMethod::Post,
                url: "Observation".to_string(),
                resource: Some(json!({"resourceType": "Observation", "id": "tx-success-2"})),
                if_match: None,
                if_none_match: None,
                if_none_exist: None,
                full_url: None,
                criteria: None,
                update_only: false,
            },
        ];

        let result = backend
            .process_transaction(&tenant, entries, helios_fhir::FhirVersion::default())
            .await
            .unwrap();

        assert_eq!(result.entries.len(), 2);
        assert_eq!(result.entries[0].status, 201);
        assert_eq!(result.entries[1].status, 201);

        // Both resources should exist
        assert!(
            backend
                .read(&tenant, "Patient", "tx-success-1")
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            backend
                .read(&tenant, "Observation", "tx-success-2")
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn test_parse_url_formats() {
        let backend = create_test_backend();

        // Simple format
        let (rt, id) = backend.parse_url("Patient/123").unwrap();
        assert_eq!(rt, "Patient");
        assert_eq!(id, "123");

        // With leading slash
        let (rt, id) = backend.parse_url("/Patient/456").unwrap();
        assert_eq!(rt, "Patient");
        assert_eq!(id, "456");

        // Full URL
        let (rt, id) = backend
            .parse_url("http://example.com/fhir/Patient/789")
            .unwrap();
        assert_eq!(rt, "Patient");
        assert_eq!(id, "789");

        // HTTPS URL
        let (rt, id) = backend
            .parse_url("https://example.com/fhir/Observation/obs-1")
            .unwrap();
        assert_eq!(rt, "Observation");
        assert_eq!(id, "obs-1");
    }

    // ========================================================================
    // Search Index Display Text Tests
    // ========================================================================

    #[tokio::test]
    async fn test_search_index_display_text_populated() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create an observation with display text
        backend
            .create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": "obs-display-test",
                    "code": {
                        "coding": [
                            {
                                "system": "http://loinc.org",
                                "code": "8867-4",
                                "display": "Heart rate"
                            }
                        ]
                    },
                    "status": "final"
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        // Query the search_index directly
        let conn = backend.get_connection().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT param_name, value_token_system, value_token_code, value_token_display
             FROM search_index
             WHERE tenant_id = 'test-tenant'
               AND resource_id = 'obs-display-test'
               AND param_name = 'code'",
            )
            .unwrap();

        #[allow(clippy::type_complexity)]
        let rows: Vec<(String, Option<String>, Option<String>, Option<String>)> = stmt
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();

        // Should have at least one entry
        assert!(
            !rows.is_empty(),
            "Should have indexed 'code' parameter for Observation"
        );

        // Find the entry with code 8867-4
        let entry = rows
            .iter()
            .find(|(_, _, code, _)| code.as_deref() == Some("8867-4"));
        assert!(entry.is_some(), "Should have entry with code 8867-4");

        // Verify display text is populated
        let (_, _, _, display) = entry.unwrap();
        assert_eq!(
            display.as_deref(),
            Some("Heart rate"),
            "Display text should be 'Heart rate'"
        );
    }

    /// #1379: a `code` element's row carries the implicit-system marker, and
    /// `system|code` accepts it. A row written before the marker existed has
    /// no system at all, exactly like a system-less Coding, so it cannot be
    /// told apart and must keep its old behaviour — never over-match — until
    /// the resource is reindexed.
    #[tokio::test]
    async fn test_unmarked_code_rows_keep_their_old_behaviour() {
        use crate::search::IMPLICIT_TOKEN_SYSTEM;

        let backend = create_test_backend();
        let tenant = create_test_tenant();
        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": "pt-f", "gender": "female"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        let ids = |modifier: Option<crate::types::SearchModifier>, value: &str| {
            let query = SearchQuery::new("Patient").with_parameter(SearchParameter {
                name: "gender".to_string(),
                param_type: SearchParamType::Token,
                modifier,
                values: vec![SearchValue::eq(value)],
                chain: vec![],
                components: vec![],
            });
            let backend = &backend;
            let tenant = &tenant;
            async move {
                let found = backend.search(tenant, &query).await.unwrap();
                found
                    .resources
                    .items
                    .iter()
                    .map(|r| r.id().to_string())
                    .collect::<Vec<_>>()
            }
        };
        let qualified = "http://hl7.org/fhir/administrative-gender|female";
        let not = Some(crate::types::SearchModifier::Not);

        // As indexed today.
        let stored: Option<String> = backend
            .get_connection()
            .unwrap()
            .query_row(
                "SELECT value_token_system FROM search_index
                 WHERE resource_id = 'pt-f' AND param_name = 'gender'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored.as_deref(), Some(IMPLICIT_TOKEN_SYSTEM));
        assert_eq!(ids(None, qualified).await, vec!["pt-f"]);
        assert!(ids(not.clone(), qualified).await.is_empty());

        // As indexed before #1379.
        let updated = backend
            .get_connection()
            .unwrap()
            .execute(
                "UPDATE search_index SET value_token_system = NULL
                 WHERE resource_id = 'pt-f' AND param_name = 'gender'",
                [],
            )
            .unwrap();
        assert_eq!(updated, 1);
        assert_eq!(ids(None, "female").await, vec!["pt-f"], "positive control");
        assert_eq!(ids(None, "|female").await, vec!["pt-f"]);
        assert!(ids(None, qualified).await.is_empty());
        assert_eq!(ids(not, qualified).await, vec!["pt-f"]);
    }

    #[tokio::test]
    async fn test_search_index_identifier_type_populated() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        // Create a patient with typed identifier
        backend
            .create(
                &tenant,
                "Patient",
                json!({
                    "resourceType": "Patient",
                    "id": "patient-type-test",
                    "identifier": [
                        {
                            "type": {
                                "coding": [
                                    {
                                        "system": "http://terminology.hl7.org/CodeSystem/v2-0203",
                                        "code": "MR"
                                    }
                                ]
                            },
                            "system": "http://hospital.org/mrn",
                            "value": "MRN12345"
                        }
                    ]
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        // Query the search_index directly
        let conn = backend.get_connection().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT param_name, value_token_code, value_identifier_type_system, value_identifier_type_code
             FROM search_index
             WHERE tenant_id = 'test-tenant'
               AND resource_id = 'patient-type-test'
               AND param_name = 'identifier'",
            )
            .unwrap();

        #[allow(clippy::type_complexity)]
        let rows: Vec<(String, Option<String>, Option<String>, Option<String>)> = stmt
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();

        // Should have at least one entry
        assert!(
            !rows.is_empty(),
            "Should have indexed 'identifier' parameter for Patient"
        );

        // Find the entry with value MRN12345
        let entry = rows
            .iter()
            .find(|(_, code, _, _)| code.as_deref() == Some("MRN12345"));
        assert!(entry.is_some(), "Should have entry with value MRN12345");

        // Verify identifier type is populated
        let (_, _, type_system, type_code) = entry.unwrap();
        assert_eq!(
            type_system.as_deref(),
            Some("http://terminology.hl7.org/CodeSystem/v2-0203"),
            "Identifier type system should be populated"
        );
        assert_eq!(
            type_code.as_deref(),
            Some("MR"),
            "Identifier type code should be populated"
        );
    }

    /// #967: the FTS delete goes through `resource_fts_map`, so the mapping has
    /// to stay exactly in step with the rows it points at — one mapping per
    /// FTS row, pointing at that row, and gone once the row is.
    #[tokio::test]
    async fn fts_rowid_mapping_tracks_the_rows_it_points_at() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();

        let doc = |text: &str| {
            json!({
                "resourceType": "Patient",
                "id": "map-1",
                "text": {"status": "generated", "div": format!("<div>{text}</div>")}
            })
        };

        let created = backend
            .create(&tenant, "Patient", doc("first"), FhirVersion::default())
            .await
            .unwrap();

        let mapping = || -> Vec<i64> {
            let conn = backend.get_connection().unwrap();
            let mut stmt = conn
                .prepare(
                    "SELECT fts_rowid FROM resource_fts_map
                     WHERE tenant_id = ?1 AND resource_type = 'Patient' AND resource_id = 'map-1'",
                )
                .unwrap();
            let v: Vec<i64> = stmt
                .query_map([tenant.tenant_id().as_str()], |r| r.get(0))
                .unwrap()
                .filter_map(|r| r.ok())
                .collect();
            v
        };
        let fts_rows_for = |rowids: &[i64]| -> usize {
            let conn = backend.get_connection().unwrap();
            rowids
                .iter()
                .filter(|rowid| {
                    conn.query_row(
                        "SELECT 1 FROM resource_fts WHERE rowid = ?1",
                        [**rowid],
                        |_| Ok(()),
                    )
                    .is_ok()
                })
                .count()
        };

        let after_create = mapping();
        assert_eq!(after_create.len(), 1, "the create must map exactly one row");
        assert_eq!(fts_rows_for(&after_create), 1, "the mapping must resolve");

        backend
            .update(&tenant, &created, doc("second"))
            .await
            .unwrap();

        let after_update = mapping();
        assert_eq!(
            after_update.len(),
            1,
            "an update must leave exactly one mapping, not accumulate them"
        );
        assert_eq!(fts_rows_for(&after_update), 1);
        // The rowid itself may well be the same integer: FTS5 hands back the
        // one the delete just freed. What has to be true is that the row it
        // names now holds the *new* content — i.e. the delete really removed
        // the old row rather than leaving two, and the mapping points at the
        // survivor.
        let content: String = {
            let conn = backend.get_connection().unwrap();
            conn.query_row(
                "SELECT full_content FROM resource_fts WHERE rowid = ?1",
                [after_update[0]],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert!(
            content.contains("second") && !content.contains("first"),
            "the mapped row must hold the updated content, got: {content}"
        );
        let total_rows: i64 = {
            let conn = backend.get_connection().unwrap();
            conn.query_row(
                "SELECT COUNT(*) FROM resource_fts WHERE resource_id = 'map-1'",
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(total_rows, 1, "the update must not leave a second FTS row");

        backend.purge(&tenant, "Patient", "map-1").await.unwrap();
        assert!(
            mapping().is_empty(),
            "a purge must clear the mapping with the rows"
        );
        assert_eq!(fts_rows_for(&after_update), 0);
    }

    /// A page read before a foreground update must not replace the index
    /// the update wrote inline for the newer version (combined-stack review
    /// SQLite F1; prefetch widens the read-to-write window).
    #[tokio::test]
    async fn a_stale_reindex_page_keeps_a_newer_versions_index() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        create_patients(&backend, &tenant, 1).await;
        let page = fetch_patient_page(&backend, &tenant).await;
        let current = backend
            .read(&tenant, "Patient", "p0")
            .await
            .unwrap()
            .unwrap();
        let mut content = current.content().clone();
        content["name"] = json!([{"family": "Newfamilyname"}]);
        backend.update(&tenant, &current, content).await.unwrap();
        let before = text_advanced_hits(&backend, "Newfamilyname");
        assert!(before > 0);
        let written = backend
            .write_search_entries_page(&tenant, &page.resources)
            .await;
        assert!(written.iter().all(|r| r.is_ok()), "{written:?}");
        assert_eq!(
            text_advanced_hits(&backend, "Newfamilyname"),
            before,
            "the stale page overwrote the current version's index"
        );
    }

    /// A resource deleted between the page read and its write is not indexed
    /// again (combined-stack review SQLite F2).
    #[tokio::test]
    async fn a_reindex_page_does_not_reindex_a_resource_deleted_since_it_was_read() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        create_patients(&backend, &tenant, 2).await;
        let page = fetch_patient_page(&backend, &tenant).await;
        backend.delete(&tenant, "Patient", "p0").await.unwrap();
        let q = "SELECT count(*) FROM search_index WHERE resource_id = 'p0'";
        let before = count(&backend, q);
        let written = backend
            .write_search_entries_page(&tenant, &page.resources)
            .await;
        assert!(written.iter().all(|r| r.is_ok()), "{written:?}");
        assert_eq!(
            count(&backend, q),
            before,
            "the page re-indexed a deleted resource"
        );
        assert!(
            count(
                &backend,
                "SELECT count(*) FROM search_index WHERE resource_id = 'p1'"
            ) > 0,
            "the live resource on the same page is still indexed"
        );
    }

    /// The orphan sweep lists ids from `search_index` and from the FTS map. A
    /// resource that only has FTS rows must still be listed and removable, at
    /// any page size (#2278).
    #[tokio::test]
    async fn indexed_id_listing_includes_fts_only_ids_and_pages_across_both_sources() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        for id in ["p1", "p2", "p3"] {
            backend
                .create(
                    &tenant,
                    "Patient",
                    json!({"resourceType": "Patient", "id": id, "name": [{"family": "Smith"}]}),
                    FhirVersion::default(),
                )
                .await
                .unwrap();
        }
        {
            let conn = backend.get_connection().unwrap();
            // p2 keeps no structured rows; "zfts" never had a resource.
            conn.execute("DELETE FROM search_index WHERE resource_id = 'p2'", [])
                .unwrap();
            conn.execute(
                "DELETE FROM resource_fts_map WHERE resource_id IN ('p2', 'zfts')",
                [],
            )
            .unwrap();
            for id in ["p2", "zfts"] {
                conn.execute(
                    "INSERT INTO resource_fts (resource_id, resource_type, tenant_id, narrative_text, full_content) \
                     VALUES (?1, 'Patient', ?2, 'n', 'c')",
                    params![id, tenant.tenant_id().as_str()],
                )
                .unwrap();
                conn.execute(
                    "INSERT OR REPLACE INTO resource_fts_map (tenant_id, resource_type, resource_id, fts_rowid) \
                     VALUES (?2, 'Patient', ?1, ?3)",
                    params![id, tenant.tenant_id().as_str(), conn.last_insert_rowid()],
                )
                .unwrap();
            }
        }

        async fn list_all(
            backend: &SqliteBackend,
            tenant: &TenantContext,
            limit: u32,
        ) -> Vec<String> {
            let mut all = Vec::new();
            let mut cursor: Option<String> = None;
            loop {
                let (page, next) = backend
                    .list_indexed_resource_ids_page(tenant, "Patient", cursor.as_deref(), limit)
                    .await
                    .unwrap();
                all.extend(page);
                match next {
                    Some(n) => cursor = Some(n),
                    None => break,
                }
            }
            all.sort();
            all.dedup();
            all
        }

        for limit in [1, 2, 100] {
            assert_eq!(
                list_all(&backend, &tenant, limit).await,
                ["p1", "p2", "p3", "zfts"],
                "limit {limit}: structured-only, FTS-only and FTS-orphan ids are all listed"
            );
        }

        backend
            .delete_search_entries_for_resources(
                &tenant,
                "Patient",
                &["p2".to_string(), "zfts".to_string()],
            )
            .await
            .unwrap();
        assert_eq!(list_all(&backend, &tenant, 2).await, ["p1", "p3"]);
    }

    // ---- #864: a Bundle's DELETE must clear the resource's search index ----

    /// `search_index` rows keyed to the `resources` row of `id`, contained
    /// rows included (they share their container's key).
    fn index_rows_for(
        backend: &SqliteBackend,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
    ) -> i64 {
        let conn = backend.get_connection().unwrap();
        conn.query_row(
            "SELECT COUNT(*) FROM search_index
              WHERE tenant_id = ?1 AND resource_type = ?2
                AND resource_key = (SELECT rowid FROM resources
                                     WHERE tenant_id = ?1 AND resource_type = ?2 AND id = ?3)",
            params![tenant.tenant_id().as_str(), resource_type, id],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn fts_rows_for(
        backend: &SqliteBackend,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
    ) -> i64 {
        let conn = backend.get_connection().unwrap();
        conn.query_row(
            "SELECT COUNT(*) FROM resource_fts
              WHERE tenant_id = ?1 AND resource_type = ?2 AND resource_id = ?3",
            params![tenant.tenant_id().as_str(), resource_type, id],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn mrn_patient(id: &str, value: &str) -> Value {
        json!({
            "resourceType": "Patient",
            "id": id,
            "identifier": [{"system": "http://example.org/mrn", "value": value}],
            "name": [{"family": "Deleted", "given": ["Ann"]}]
        })
    }

    fn instance_delete(url: &str) -> BundleEntry {
        BundleEntry {
            method: BundleMethod::Delete,
            url: url.to_string(),
            ..Default::default()
        }
    }

    fn identifier_query(resource_type: &str, value: &str) -> SearchQuery {
        SearchQuery::new(resource_type).with_parameter(SearchParameter {
            name: "identifier".to_string(),
            param_type: SearchParamType::Token,
            values: vec![SearchValue::eq(value)],
            ..Default::default()
        })
    }

    /// An instance `DELETE Patient/{id}` entry soft-deletes the resource and
    /// must take its index rows (and FTS row) with it, as the direct delete
    /// does for the index; a sibling's rows stay.
    #[tokio::test]
    async fn bundle_instance_delete_clears_the_search_index() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        for (id, value) in [("gone", "864-a"), ("kept", "864-b")] {
            backend
                .create(
                    &tenant,
                    "Patient",
                    mrn_patient(id, value),
                    FhirVersion::default(),
                )
                .await
                .unwrap();
        }
        let kept_rows = index_rows_for(&backend, &tenant, "Patient", "kept");
        assert!(
            index_rows_for(&backend, &tenant, "Patient", "gone") > 0,
            "precondition: the create indexed the resource"
        );
        assert!(
            fts_rows_for(&backend, &tenant, "Patient", "gone") > 0,
            "precondition: the create wrote an FTS row"
        );

        let result = backend
            .process_transaction(
                &tenant,
                vec![instance_delete("Patient/gone")],
                FhirVersion::default(),
            )
            .await
            .unwrap();
        assert_eq!(result.entries[0].status, 204);

        assert_eq!(
            index_rows_for(&backend, &tenant, "Patient", "gone"),
            0,
            "a Bundle DELETE must clear the deleted resource's search_index rows"
        );
        assert_eq!(
            fts_rows_for(&backend, &tenant, "Patient", "gone"),
            0,
            "a Bundle DELETE must clear the deleted resource's FTS row"
        );
        assert_eq!(
            index_rows_for(&backend, &tenant, "Patient", "kept"),
            kept_rows,
            "the delete must not touch another resource's rows"
        );
        let found = backend
            .search(
                &tenant,
                &identifier_query("Patient", "http://example.org/mrn|864-a"),
            )
            .await
            .unwrap();
        assert!(found.resources.items.is_empty());
        let found = backend
            .search(
                &tenant,
                &identifier_query("Patient", "http://example.org/mrn|864-b"),
            )
            .await
            .unwrap();
        assert_eq!(found.resources.items.len(), 1, "the sibling is still found");
    }

    /// The conditional arm (`DELETE Patient?identifier=…`) reaches the same
    /// `Transaction::delete`.
    #[tokio::test]
    async fn bundle_conditional_delete_clears_the_search_index() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        backend
            .create(
                &tenant,
                "Patient",
                mrn_patient("cond-gone", "864-cond"),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        assert!(index_rows_for(&backend, &tenant, "Patient", "cond-gone") > 0);

        let entry = BundleEntry {
            method: BundleMethod::Delete,
            url: "Patient?identifier=http://example.org/mrn|864-cond".to_string(),
            criteria: Some(
                identifier_query("Patient", "http://example.org/mrn|864-cond").parameters,
            ),
            ..Default::default()
        };
        let result = backend
            .process_transaction(&tenant, vec![entry], FhirVersion::default())
            .await
            .unwrap();
        assert_eq!(result.entries[0].status, 204);
        assert!(
            matches!(
                backend.read(&tenant, "Patient", "cond-gone").await,
                Err(StorageError::Resource(ResourceError::Gone { .. }))
            ),
            "the conditional delete must have matched and deleted the resource"
        );

        assert_eq!(
            index_rows_for(&backend, &tenant, "Patient", "cond-gone"),
            0,
            "a conditional Bundle DELETE must clear the search_index rows"
        );
        assert_eq!(fts_rows_for(&backend, &tenant, "Patient", "cond-gone"), 0);
    }

    /// The cleanup commits or rolls back with the delete: a Bundle that fails
    /// after the DELETE entry restores the resource, index rows included.
    #[tokio::test]
    async fn bundle_delete_rollback_keeps_the_search_index() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        backend
            .create(
                &tenant,
                "Patient",
                mrn_patient("rolled-back", "864-rb"),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        let before = index_rows_for(&backend, &tenant, "Patient", "rolled-back");
        assert!(before > 0);

        let result = backend
            .process_transaction(
                &tenant,
                vec![
                    instance_delete("Patient/rolled-back"),
                    // An `ifMatch` no resource can satisfy fails the whole
                    // Bundle. (A plain delete of an id that does not exist no
                    // longer does: it is a `204` no-op, #2523.)
                    BundleEntry {
                        if_match: Some("W/\"1\"".to_string()),
                        ..instance_delete("Patient/never-existed")
                    },
                ],
                FhirVersion::default(),
            )
            .await;
        assert!(result.is_err(), "the second entry must fail the Bundle");

        assert!(
            backend
                .read(&tenant, "Patient", "rolled-back")
                .await
                .unwrap()
                .is_some(),
            "the failed Bundle must roll the delete back"
        );
        assert_eq!(
            index_rows_for(&backend, &tenant, "Patient", "rolled-back"),
            before,
            "the rolled-back delete must leave the index rows in place"
        );
    }

    /// While search is offloaded to a secondary backend the transaction path
    /// skips local index cleanup, exactly as the direct delete does.
    #[tokio::test]
    async fn bundle_delete_skips_index_cleanup_when_search_is_offloaded() {
        let mut backend = create_test_backend();
        let tenant = create_test_tenant();
        backend
            .create(
                &tenant,
                "Patient",
                mrn_patient("offloaded", "864-off"),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        let before = index_rows_for(&backend, &tenant, "Patient", "offloaded");
        assert!(before > 0);

        backend.set_search_offloaded(true);
        backend
            .process_transaction(
                &tenant,
                vec![instance_delete("Patient/offloaded")],
                FhirVersion::default(),
            )
            .await
            .unwrap();
        assert_eq!(
            index_rows_for(&backend, &tenant, "Patient", "offloaded"),
            before,
            "an offloaded backend leaves local index cleanup to the secondary"
        );
    }

    /// The `_contained` reader has no `is_deleted` filter, so a container
    /// deleted by a Bundle must not leave contained rows behind: a stale key
    /// made `search_contained`'s follow-up read hit `Gone` and fail the page,
    /// and `_total` counted it.
    #[tokio::test]
    async fn bundle_delete_of_a_container_leaves_contained_search_intact() {
        use crate::types::{ContainedMode, TotalMode};

        let backend = create_test_backend();
        let tenant = create_test_tenant();
        for id in ["dr-gone", "dr-live"] {
            backend
                .create(
                    &tenant,
                    "DiagnosticReport",
                    json!({
                        "resourceType": "DiagnosticReport",
                        "id": id,
                        "status": "final",
                        "code": {"text": "panel"},
                        "contained": [{
                            "resourceType": "Observation",
                            "id": "o1",
                            "status": "final",
                            "code": {"coding": [{"system": "http://loinc.org", "code": "X864"}]}
                        }]
                    }),
                    FhirVersion::default(),
                )
                .await
                .unwrap();
        }

        let mut query = SearchQuery::new("Observation").with_parameter(SearchParameter {
            name: "code".to_string(),
            param_type: SearchParamType::Token,
            values: vec![SearchValue::eq("X864")],
            ..Default::default()
        });
        query.contained = ContainedMode::On;
        query.total = Some(TotalMode::Accurate);
        let ids = |result: &crate::core::SearchResult| {
            let mut ids: Vec<String> = result
                .resources
                .items
                .iter()
                .map(|r| r.id().to_string())
                .collect();
            ids.sort();
            ids
        };
        let before = backend.search(&tenant, &query).await.unwrap();
        assert_eq!(
            ids(&before),
            ["dr-gone", "dr-live"],
            "precondition: both containers match through their contained Observation"
        );

        backend
            .process_transaction(
                &tenant,
                vec![instance_delete("DiagnosticReport/dr-gone")],
                FhirVersion::default(),
            )
            .await
            .unwrap();

        let after = backend
            .search(&tenant, &query)
            .await
            .expect("a deleted container must not fail the _contained search");
        assert_eq!(ids(&after), ["dr-live"]);
        assert_eq!(
            after.total,
            Some(1),
            "_total must not count the deleted container"
        );
        assert_eq!(
            index_rows_for(&backend, &tenant, "DiagnosticReport", "dr-gone"),
            0,
            "the contained rows share the container's key and must go with it"
        );
    }

    /// `Observation?subject:identifier=…` resolves the target through
    /// `search_index` with no `is_deleted` join, so a Patient deleted by a
    /// Bundle must leave no identifier rows behind.
    #[tokio::test]
    async fn bundle_delete_of_the_target_stops_subject_identifier_matching() {
        let backend = create_test_backend();
        let tenant = create_test_tenant();
        backend
            .create(
                &tenant,
                "Patient",
                mrn_patient("target", "864-ref"),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        backend
            .create(
                &tenant,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": "about-target",
                    "status": "final",
                    "code": {"coding": [{"system": "http://loinc.org", "code": "864"}]},
                    "subject": {"reference": "Patient/target"}
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        let query = SearchQuery::new("Observation").with_parameter(SearchParameter {
            name: "subject".to_string(),
            param_type: SearchParamType::Reference,
            modifier: Some(crate::types::SearchModifier::Identifier),
            values: vec![SearchValue::eq("http://example.org/mrn|864-ref")],
            ..Default::default()
        });
        let before = backend.search(&tenant, &query).await.unwrap();
        assert_eq!(
            before.resources.items.len(),
            1,
            "precondition: subject:identifier resolves the live Patient"
        );

        backend
            .process_transaction(
                &tenant,
                vec![instance_delete("Patient/target")],
                FhirVersion::default(),
            )
            .await
            .unwrap();

        let after = backend.search(&tenant, &query).await.unwrap();
        assert!(
            after.resources.items.is_empty(),
            "a deleted Patient must not satisfy subject:identifier"
        );
    }
}
