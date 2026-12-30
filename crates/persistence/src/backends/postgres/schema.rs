//! PostgreSQL schema definitions and migrations.

use std::time::Duration;

use deadpool_postgres::GenericClient;
use serde_json::Value;

use super::search::REFERENCE_TARGET_ID_EXPR;
use crate::core::bulk_submit_legacy::{
    LegacyFile, LegacyManifest, LegacyPublicationAction, classify_legacy_publications,
};
use crate::error::{BackendError, StorageResult};

/// Current schema version.
///
/// A build refuses to start on a database that records a newer version, and
/// never lowers the recorded one (#2367).
pub const SCHEMA_VERSION: i32 = 60;

/// Advisory-lock key serializing schema migration across HFS instances sharing
/// one database. Arbitrary but must stay stable across releases.
const MIGRATION_LOCK_KEY: i64 = 0x4846_5300_4d49_4752; // "HFS\0MIGR"
const MIGRATION_LOCK_RETRY_DELAY: Duration = Duration::from_millis(100);
const POST_MIGRATION_ANALYZE_TIMEOUT: &str = "30s";

/// Lock timeout when dropping legacy 0.2.12 stored ViewDefinition objects.
pub(crate) const LEGACY_STORED_VIEW_DROP_LOCK_TIMEOUT: Duration = Duration::from_secs(10);

/// Initial interval between background retries when startup cleanup of legacy
/// 0.2.12 stored ViewDefinition objects fails (e.g. lock timeout). Doubles on
/// each retry up to [`LEGACY_STORED_VIEW_RETRY_MAX_INTERVAL`].
pub(crate) const LEGACY_STORED_VIEW_RETRY_INTERVAL: Duration = Duration::from_secs(30);

/// Maximum backoff interval between background retries of legacy 0.2.12 stored
/// ViewDefinition cleanup.
const LEGACY_STORED_VIEW_RETRY_MAX_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// Options controlling optional post-migration steps in
/// [`initialize_schema_with_patient_export_index`].
#[derive(Debug, Clone, Copy)]
pub(super) struct SchemaInitOptions {
    pub(super) build_patient_export_index: bool,
    pub(super) patient_export_index_mode: super::PostgresPatientExportIndexMode,
    pub(super) build_covering_reference_index: bool,
    pub(super) enable_fast_type_counts: bool,
    pub(super) cleanup_legacy_stored_views: bool,
    pub(super) legacy_cleanup_lock_timeout: Duration,
}

/// Outcome of [`initialize_schema_with_patient_export_index`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SchemaInitOutcome {
    /// True only for a verified usable patient export candidate index.
    pub(crate) patient_export_index_ready: bool,
    /// True only when `HFS_PG_FAST_TYPE_COUNTS=true` and `resource_type_counts`
    /// plus its statement-level triggers are atomically backfilled and live.
    pub(crate) fast_type_counts_ready: bool,
    /// True when startup cleanup of legacy 0.2.12 stored ViewDefinition objects
    /// failed with a retryable error and the caller should retry in the
    /// background.
    pub(crate) legacy_stored_views_retry_needed: bool,
}

#[cfg(test)]
tokio::task_local! {
    /// Replaces [`POST_MIGRATION_ANALYZE_TIMEOUT`] for the migrations run inside
    /// its scope, so a test can make the best-effort `ANALYZE` time out without
    /// waiting 30 s.
    static POST_MIGRATION_ANALYZE_TIMEOUT_OVERRIDE: &'static str;
}

/// The bound on the best-effort `ANALYZE` that follows a migration's build.
fn post_migration_analyze_timeout() -> &'static str {
    #[cfg(test)]
    if let Ok(timeout) = POST_MIGRATION_ANALYZE_TIMEOUT_OVERRIDE.try_with(|timeout| *timeout) {
        return timeout;
    }
    POST_MIGRATION_ANALYZE_TIMEOUT
}

/// The oldest PostgreSQL this backend runs on, as `server_version_num`: the
/// 14+ the crate README lists as a prerequisite, enforced at startup because
/// older servers break in ways that surface late:
///
/// - `split_part` with a negative field position arrived in 14. v42's
///   reference-target index and every bare-id reference search use it
///   ([`REFERENCE_TARGET_ID_EXPR`]), and 13 rejects it ("field position must be
///   greater than zero"): the v42 build fails over existing reference rows, and
///   on an empty table it succeeds and the first reference write fails instead.
/// - The v43 backfill selects its batches by `ctid` range, which only a TID
///   range scan (14+) reads as a range. On 13 every batch is a sequential scan
///   of the whole table, so the backfill reads the table once per
///   [`DATE_END_BACKFILL_BLOCKS`] blocks — quadratic in its size.
const MIN_SERVER_VERSION_NUM: i32 = 140_000;

/// Fails, before the migration lock is taken or anything is changed, on a
/// server older than [`MIN_SERVER_VERSION_NUM`].
async fn require_supported_server(client: &deadpool_postgres::Client) -> StorageResult<()> {
    let row = client
        .query_one(
            "SELECT current_setting('server_version_num')::int, current_setting('server_version')",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Failed to read the PostgreSQL server version: {e}")))?;
    check_server_version(row.get(0), row.get(1))
}

fn check_server_version(version_num: i32, version: &str) -> StorageResult<()> {
    if version_num >= MIN_SERVER_VERSION_NUM {
        return Ok(());
    }
    Err(pg_error(format!(
        "PostgreSQL {version} (server_version_num {version_num}) is not supported: \
         HFS needs PostgreSQL 14 or later. The schema was not changed; upgrade the \
         server and start again."
    )))
}

/// The startup error for a database whose recorded `schema_version` is above
/// `build`, the newest version this build understands (#2367). `Internal` like
/// every other schema-init failure, so `hfs` prints it and exits; worded like
/// the MongoDB refusal (#2352).
fn newer_schema_error(
    database_name: &str,
    recorded: i32,
    build: i32,
) -> crate::error::StorageError {
    pg_error(format!(
        "PostgreSQL database '{database_name}' has schema_version {recorded}, newer than the \
         {build} this HFS build supports: the database was written by a newer HFS. The schema \
         was not changed; run an HFS release that supports schema version {recorded} or later."
    ))
}

/// Fails, under the migration lock and before anything is changed, when the
/// database records a schema version newer than [`SCHEMA_VERSION`] (#2367). A
/// newer HFS has upgraded it, and this build must neither migrate it, relabel
/// it, nor run the `ensure_*` steps that follow the migrations.
async fn require_supported_schema_version(
    client: &deadpool_postgres::Client,
    recorded: i32,
) -> StorageResult<()> {
    if recorded <= SCHEMA_VERSION {
        return Ok(());
    }
    // Only the refusal needs the name, so a normal startup makes no extra round trip.
    let database: String = client
        .query_one("SELECT current_database()::text", &[])
        .await
        .map_err(|e| pg_error(format!("Failed to read the PostgreSQL database name: {e}")))?
        .get(0);
    Err(newer_schema_error(&database, recorded, SCHEMA_VERSION))
}

/// Initialize the database schema.
///
/// Serialized across instances with a session-level advisory lock: several HFS
/// processes routinely share one database (see `.github/workflows/cluster-smoke.yml`,
/// which runs two), and `schema_version` is read-then-written without a
/// transaction. While every migration was millisecond-fast the race window was
/// invisible; v15 builds indexes over the whole `search_index` table, which
/// widens it to minutes. Without the lock, a second instance can observe the old
/// version, re-run the migration, and begin serving traffic while the first is
/// still building.
///
/// The lock is session-scoped, so it is released even if the process is killed
/// mid-migration. Lock acquisition uses non-blocking probes with an async pause
/// between attempts. A deployment-wide `statement_timeout` therefore cannot
/// abort startup merely because another instance is still migrating, and
/// cancellation while waiting cannot strand a newly acquired session lock.
#[cfg(test)]
pub async fn initialize_schema(client: &mut deadpool_postgres::Client) -> StorageResult<()> {
    require_supported_server(client).await?;
    acquire_migration_lock(client).await?;

    let result = run_schema_init_locked(
        client,
        SchemaInitOptions {
            build_patient_export_index: true,
            patient_export_index_mode: super::PostgresPatientExportIndexMode::Eager,
            build_covering_reference_index: false,
            enable_fast_type_counts: false,
            cleanup_legacy_stored_views: true,
            legacy_cleanup_lock_timeout: LEGACY_STORED_VIEW_DROP_LOCK_TIMEOUT,
        },
    )
    .await;

    // Release even on failure; the connection may be recycled into the pool.
    if let Err(e) = client
        .execute("SELECT pg_advisory_unlock($1)", &[&MIGRATION_LOCK_KEY])
        .await
    {
        tracing::warn!("Failed to release migration advisory lock: {}", e);
    }

    result.map(|_| ())
}

async fn run_schema_init_locked(
    client: &mut deadpool_postgres::Client,
    options: SchemaInitOptions,
) -> StorageResult<SchemaInitOutcome> {
    run_migrations(client).await?;
    ensure_legacy_composite_index(client).await?;
    ensure_search_index_dirty_table(client).await?;
    ensure_reindex_checkpoints_table(client).await?;
    scrub_finished_manifest_fetch_secrets(client).await?;
    let patient_export_index_ready = if !options.build_patient_export_index {
        false
    } else {
        match options.patient_export_index_mode {
            super::PostgresPatientExportIndexMode::Eager => {
                ensure_patient_export_index_eager(client).await?
            }
            super::PostgresPatientExportIndexMode::Deferred => matches!(
                ensure_patient_export_index_opt_in(client).await?,
                EnsurePatientExportIndexOutcome::Ready
            ),
            super::PostgresPatientExportIndexMode::OnDemand => {
                // `on_demand` never builds the index at startup: the first Patient or
                // Group `$export` does. An index that is already there and usable is
                // used; a missing one is expected, not a fault to repair.
                matches!(patient_export_index_state(client).await, Ok(Some(true)))
            }
        }
    };
    let fast_type_counts_ready = if options.enable_fast_type_counts {
        ensure_fast_type_counts(client).await
    } else {
        false
    };
    if options.build_covering_reference_index {
        ensure_covering_reference_index(client).await?;
    }
    let legacy_stored_views_retry_needed = if options.cleanup_legacy_stored_views {
        drop_legacy_stored_view_objects(client, options.legacy_cleanup_lock_timeout).await
            == LegacyCleanupStatus::Retry
    } else {
        false
    };
    Ok(SchemaInitOutcome {
        patient_export_index_ready,
        fast_type_counts_ready,
        legacy_stored_views_retry_needed,
    })
}

/// Initializes the schema, optionally builds the patient export candidate
/// index, optionally enables fast type counts, optionally upgrades the covering
/// reference index, and optionally cleans up legacy 0.2.12 stored
/// ViewDefinition objects.
/// Audit-only PostgreSQL instances pass `false` for all optional flags: they do
/// not need the large export index (#1663), fast type counts, or covering
/// reference index, and 0.2.12 never installed stored views on audit-only
/// backends. Search-offloaded primaries still pass `true` for the patient
/// export index because `$export` reads compartments from PostgreSQL. The
/// returned capability is true only for a verified usable index. A server older
/// than PostgreSQL 14 is refused first ([`MIN_SERVER_VERSION_NUM`]). A database
/// that records a newer schema_version than [`SCHEMA_VERSION`] is refused next,
/// under the migration lock and before anything is changed, so neither the
/// migrations, the ensure steps, nor the legacy stored-view cleanup run on it
/// (#2367).
///
/// Takes `client` by value so that on any error (or if releasing the migration
/// advisory lock fails), the session is discarded via
/// `deadpool_postgres::Object::take` instead of returned to the pool while
/// holding the lock or altered session timeouts.
pub(super) async fn initialize_schema_with_patient_export_index(
    mut client: deadpool_postgres::Client,
    options: SchemaInitOptions,
) -> StorageResult<SchemaInitOutcome> {
    require_supported_server(&client).await?;
    acquire_migration_lock(&client).await?;

    let result = run_schema_init_locked(&mut client, options).await;

    if result.is_err() {
        // Release the advisory lock best-effort, then always discard the
        // session from the pool so altered session timeouts (e.g.
        // statement_timeout / lock_timeout) can never leak to pooled callers.
        let _ = client
            .execute("SELECT pg_advisory_unlock($1)", &[&MIGRATION_LOCK_KEY])
            .await;
        drop(deadpool_postgres::Object::take(client));
    } else {
        unlock_migration_lock_or_discard(client).await;
    }

    result
}

/// Advisory-lock namespace ("HFSV") and transaction lock key used by HFS
/// 0.2.12's `enable_stored_views` / `disable_stored_views`.
const LEGACY_STORED_VIEW_LOCK_NAMESPACE: i32 = 0x4846_5356;
const LEGACY_STORED_VIEW_INSTALL_LOCK_KEY: i32 = 2;

/// Statement triggers on `resources` installed by HFS 0.2.12 stored views.
const LEGACY_STORED_VIEW_TRIGGERS: &[&str] = &[
    "hfs_sof_views_insert",
    "hfs_sof_views_update",
    "hfs_sof_views_delete",
    "hfs_sof_views_truncate",
];

/// Zero-argument trigger functions installed by HFS 0.2.12 stored views.
const LEGACY_STORED_VIEW_FUNCTIONS: &[&str] =
    &["hfs_sof_views_maintain", "hfs_sof_views_truncated"];

/// Database-wide schema holding HFS 0.2.12 generated stored-view tables.
const LEGACY_STORED_VIEW_SCHEMA: &str = "hfs_sof_views";

/// Catalog tables installed by HFS 0.2.12 stored views, in drop order.
const LEGACY_STORED_VIEW_TABLES: &[&str] = &[
    "sof_stored_view_pending",
    "sof_stored_view_stale",
    "sof_stored_views",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LegacyCleanupStatus {
    /// Cleanup finished (nothing existed, every present object was dropped, or
    /// a non-retryable error was logged and automatic retries were stopped).
    Done,
    /// A retryable error occurred (lock timeout, canceled query, or connection
    /// failure); retry in the background with backoff.
    Retry,
}

/// Present legacy 0.2.12 stored-view objects with their resolved namespaces.
#[derive(Debug, Default, PartialEq, Eq)]
struct PresentLegacyStoredViews {
    /// `(resources_schema, trigger_name)` in drop order.
    triggers: Vec<(String, String)>,
    /// `(schema, function_name)` in drop order.
    functions: Vec<(String, String)>,
    /// Whether the database-wide `hfs_sof_views` schema exists.
    schema: bool,
    /// `(schema, table_name)` in drop order.
    tables: Vec<(String, String)>,
}

impl PresentLegacyStoredViews {
    fn tx1_is_empty(&self) -> bool {
        self.triggers.is_empty() && self.functions.is_empty()
    }

    fn tx2_is_empty(&self) -> bool {
        !self.schema && self.tables.is_empty()
    }

    fn is_empty(&self) -> bool {
        self.tx1_is_empty() && self.tx2_is_empty()
    }

    /// Transaction 1: triggers on `resources` and the two trigger functions,
    /// keeping the `ACCESS EXCLUSIVE` lock on `resources` as brief as possible.
    fn tx1_sql(&self) -> String {
        let mut sql = String::new();
        for (nsp, name) in &self.triggers {
            sql.push_str(&format!(
                "DROP TRIGGER IF EXISTS {} ON {};\n",
                quote_pg_ident(name),
                quote_pg_qualified(nsp, "resources"),
            ));
        }
        for (nsp, name) in &self.functions {
            sql.push_str(&format!(
                "DROP FUNCTION IF EXISTS {}();\n",
                quote_pg_qualified(nsp, name),
            ));
        }
        sql
    }

    /// Transaction 2: the `hfs_sof_views` schema (`CASCADE`) and the three
    /// catalog tables (`pending`, `stale`, `catalog`).
    fn tx2_sql(&self) -> String {
        let mut sql = String::new();
        if self.schema {
            sql.push_str(&format!(
                "DROP SCHEMA IF EXISTS {} CASCADE;\n",
                quote_pg_ident(LEGACY_STORED_VIEW_SCHEMA),
            ));
        }
        for (nsp, name) in &self.tables {
            sql.push_str(&format!(
                "DROP TABLE IF EXISTS {};\n",
                quote_pg_qualified(nsp, name),
            ));
        }
        sql
    }

    fn tx1_labels(&self) -> Vec<String> {
        let mut labels = Vec::with_capacity(self.triggers.len() + self.functions.len());
        for (nsp, name) in &self.triggers {
            labels.push(format!("trigger {name} on {nsp}.resources"));
        }
        for (nsp, name) in &self.functions {
            labels.push(format!("function {nsp}.{name}()"));
        }
        labels
    }

    fn tx2_labels(&self) -> Vec<String> {
        let mut labels = Vec::with_capacity(usize::from(self.schema) + self.tables.len());
        if self.schema {
            labels.push(format!("schema {LEGACY_STORED_VIEW_SCHEMA}"));
        }
        for (nsp, name) in &self.tables {
            labels.push(format!("table {nsp}.{name}"));
        }
        labels
    }

    fn all_labels(&self) -> Vec<String> {
        let mut labels = self.tx1_labels();
        labels.extend(self.tx2_labels());
        labels
    }
}

fn quote_pg_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

fn quote_pg_qualified(schema: &str, name: &str) -> String {
    format!("{}.{}", quote_pg_ident(schema), quote_pg_ident(name))
}

fn format_pg_timeout(duration: Duration) -> String {
    let millis = duration.as_millis().max(1);
    if millis.is_multiple_of(1_000) {
        format!("{}s", millis / 1_000)
    } else {
        format!("{millis}ms")
    }
}

fn next_legacy_cleanup_backoff(current: Duration, max: Duration) -> Duration {
    current.saturating_mul(2).min(max.max(current))
}

fn is_retryable_sqlstate(code: &tokio_postgres::error::SqlState) -> bool {
    *code == tokio_postgres::error::SqlState::LOCK_NOT_AVAILABLE
        || *code == tokio_postgres::error::SqlState::QUERY_CANCELED
        || *code == tokio_postgres::error::SqlState::T_R_DEADLOCK_DETECTED
        || *code == tokio_postgres::error::SqlState::T_R_SERIALIZATION_FAILURE
        || code.code().starts_with("08")
        || *code == tokio_postgres::error::SqlState::ADMIN_SHUTDOWN
        || *code == tokio_postgres::error::SqlState::CRASH_SHUTDOWN
        || *code == tokio_postgres::error::SqlState::CANNOT_CONNECT_NOW
}

fn is_retryable_pg_error(error: &tokio_postgres::Error) -> bool {
    match error.code() {
        Some(code) => is_retryable_sqlstate(code),
        // No PostgreSQL SQLSTATE means a transport/connection/closed error.
        None => true,
    }
}

fn all_legacy_candidate_labels() -> String {
    let mut labels = Vec::new();
    for name in LEGACY_STORED_VIEW_TRIGGERS {
        labels.push(format!("trigger {name}"));
    }
    for name in LEGACY_STORED_VIEW_FUNCTIONS {
        labels.push(format!("function {name}()"));
    }
    labels.push(format!("schema {LEGACY_STORED_VIEW_SCHEMA}"));
    for name in LEGACY_STORED_VIEW_TABLES {
        labels.push(format!("table {name}"));
    }
    labels.join(", ")
}

async fn probe_legacy_stored_view_objects(
    client: &deadpool_postgres::Client,
) -> Result<PresentLegacyStoredViews, tokio_postgres::Error> {
    let triggers = LEGACY_STORED_VIEW_TRIGGERS.to_vec();
    let functions = LEGACY_STORED_VIEW_FUNCTIONS.to_vec();
    let tables = LEGACY_STORED_VIEW_TABLES.to_vec();

    let rows = client
        .query(
            "WITH target_resources AS (
                 SELECT c.oid, n.nspname::text AS nspname
                 FROM pg_class c
                 JOIN pg_namespace n ON n.oid = c.relnamespace
                 WHERE c.oid = to_regclass('resources')
             ),
             target_namespaces AS (
                 SELECT DISTINCT nspname
                 FROM (
                     SELECT current_schema()::text AS nspname
                     UNION
                     SELECT nspname FROM target_resources
                 ) s
                 WHERE nspname IS NOT NULL
             )
             SELECT 'trigger'::text AS kind, r.nspname, t.tgname::text AS name
             FROM pg_trigger t
             JOIN target_resources r ON r.oid = t.tgrelid
             WHERE NOT t.tgisinternal
               AND t.tgname = ANY($1::text[])
             UNION ALL
             SELECT 'function'::text, n.nspname::text, p.proname::text
             FROM pg_proc p
             JOIN pg_namespace n ON n.oid = p.pronamespace
             WHERE n.nspname IN (SELECT nspname FROM target_namespaces)
               AND p.prokind = 'f'
               AND p.pronargs = 0
               AND p.prorettype = 'trigger'::regtype
               AND p.proname = ANY($2::text[])
             UNION ALL
             SELECT 'schema'::text, ''::text, n.nspname::text
             FROM pg_namespace n
             WHERE n.nspname = $3
             UNION ALL
             SELECT 'table'::text, n.nspname::text, c.relname::text
             FROM pg_class c
             JOIN pg_namespace n ON n.oid = c.relnamespace
             WHERE n.nspname IN (SELECT nspname FROM target_namespaces)
               AND c.relname = ANY($4::text[])
               AND c.relkind IN ('r', 'p')",
            &[&triggers, &functions, &LEGACY_STORED_VIEW_SCHEMA, &tables],
        )
        .await?;

    let mut raw_triggers = Vec::new();
    let mut raw_functions = Vec::new();
    let mut schema = false;
    let mut raw_tables = Vec::new();

    for row in rows {
        let kind: String = row.get(0);
        let nsp: String = row.get(1);
        let name: String = row.get(2);
        match kind.as_str() {
            "trigger" => raw_triggers.push((nsp, name)),
            "function" => raw_functions.push((nsp, name)),
            "schema" => schema = true,
            "table" => raw_tables.push((nsp, name)),
            _ => {}
        }
    }

    let order_by = |mut items: Vec<(String, String)>, order: &[&str]| {
        items.sort_by(|(nsp_a, name_a), (nsp_b, name_b)| {
            let pos_a = order.iter().position(|n| n == name_a).unwrap_or(usize::MAX);
            let pos_b = order.iter().position(|n| n == name_b).unwrap_or(usize::MAX);
            pos_a.cmp(&pos_b).then_with(|| nsp_a.cmp(nsp_b))
        });
        items
    };

    Ok(PresentLegacyStoredViews {
        triggers: order_by(raw_triggers, LEGACY_STORED_VIEW_TRIGGERS),
        functions: order_by(raw_functions, LEGACY_STORED_VIEW_FUNCTIONS),
        schema,
        tables: order_by(raw_tables, LEGACY_STORED_VIEW_TABLES),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LegacyTx2Outcome {
    Dropped,
    TriggersReappeared,
}

async fn run_legacy_drop_tx1(
    client: &mut deadpool_postgres::Client,
    lock_timeout: Duration,
    sql: &str,
) -> Result<(), tokio_postgres::Error> {
    let timeout_str = format_pg_timeout(lock_timeout);
    let tx = client.transaction().await?;
    let exec_result = async {
        tx.batch_execute(&format!(
            "SET LOCAL statement_timeout = 0;\n\
             SET LOCAL lock_timeout = '{timeout_str}';\n\
             SELECT pg_advisory_xact_lock({LEGACY_STORED_VIEW_LOCK_NAMESPACE}, {LEGACY_STORED_VIEW_INSTALL_LOCK_KEY});"
        ))
        .await?;
        tx.batch_execute(sql).await
    }
    .await;
    if let Err(e) = exec_result {
        let _ = tx.rollback().await;
        return Err(e);
    }
    tx.commit().await
}

async fn run_legacy_drop_tx2(
    client: &mut deadpool_postgres::Client,
    lock_timeout: Duration,
    sql: &str,
) -> Result<LegacyTx2Outcome, tokio_postgres::Error> {
    let timeout_str = format_pg_timeout(lock_timeout);
    let triggers = LEGACY_STORED_VIEW_TRIGGERS.to_vec();
    let tx = client.transaction().await?;
    let exec_result: Result<LegacyTx2Outcome, tokio_postgres::Error> = async {
        tx.batch_execute(&format!(
            "SET LOCAL statement_timeout = 0;\n\
             SET LOCAL lock_timeout = '{timeout_str}';\n\
             SELECT pg_advisory_xact_lock({LEGACY_STORED_VIEW_LOCK_NAMESPACE}, {LEGACY_STORED_VIEW_INSTALL_LOCK_KEY});"
        ))
        .await?;
        // A 0.2.12 node still in its install-retry loop may have recreated the
        // triggers between Tx1 and Tx2. Never drop catalog tables while a
        // trigger still references them, or writes on `resources` will fail
        // with 42P01.
        let triggers_reappeared: bool = tx
            .query_one(
                "SELECT EXISTS (
                     SELECT 1
                     FROM pg_trigger t
                     WHERE t.tgrelid = to_regclass('resources')
                       AND NOT t.tgisinternal
                       AND t.tgname = ANY($1::text[])
                 )",
                &[&triggers],
            )
            .await?
            .get(0);
        if triggers_reappeared {
            return Ok(LegacyTx2Outcome::TriggersReappeared);
        }
        tx.batch_execute(sql).await?;
        Ok(LegacyTx2Outcome::Dropped)
    }
    .await;
    match exec_result {
        Ok(LegacyTx2Outcome::Dropped) => {
            tx.commit().await?;
            Ok(LegacyTx2Outcome::Dropped)
        }
        Ok(LegacyTx2Outcome::TriggersReappeared) => {
            let _ = tx.rollback().await;
            Ok(LegacyTx2Outcome::TriggersReappeared)
        }
        Err(e) => {
            let _ = tx.rollback().await;
            Err(e)
        }
    }
}

fn log_legacy_cleanup_error(error: &tokio_postgres::Error, remaining: &str) -> LegacyCleanupStatus {
    if is_retryable_pg_error(error) {
        tracing::error!(
            "Failed to drop legacy 0.2.12 stored ViewDefinition objects ({error}); \
             remaining objects: {remaining}; will retry in the background"
        );
        LegacyCleanupStatus::Retry
    } else {
        tracing::error!(
            "Failed to drop legacy 0.2.12 stored ViewDefinition objects ({error}); \
             remaining objects: {remaining}; stopping automatic retries — drop them \
             manually or start HFS once with privileges to drop them"
        );
        LegacyCleanupStatus::Done
    }
}

/// Probes the PostgreSQL catalogs for any surviving 0.2.12 stored
/// ViewDefinition objects and drops only those that exist, split across two
/// transactions each bounded by `lock_timeout` with `statement_timeout = 0`
/// and serialized against 0.2.12's own install lock:
///
/// 1. Triggers on `resources` and the two trigger functions (keeps the
///    `ACCESS EXCLUSIVE` lock on `resources` brief).
/// 2. Re-check that no legacy trigger reappeared on `resources`, then drop the
///    `hfs_sof_views` schema (`CASCADE`) and the three catalog tables.
///
/// Probing per object avoids taking any lock on `resources` on a clean
/// database, while letting any partially cleaned database converge.
async fn drop_legacy_stored_view_objects(
    client: &mut deadpool_postgres::Client,
    lock_timeout: Duration,
) -> LegacyCleanupStatus {
    let present = match probe_legacy_stored_view_objects(client).await {
        Ok(present) => present,
        Err(e) => {
            let candidates = all_legacy_candidate_labels();
            return log_legacy_cleanup_error(&e, &candidates);
        }
    };

    if present.is_empty() {
        return LegacyCleanupStatus::Done;
    }

    let mut tx1_removed = false;
    if !present.tx1_is_empty() {
        if let Err(e) = run_legacy_drop_tx1(client, lock_timeout, &present.tx1_sql()).await {
            let remaining = present.all_labels().join(", ");
            return log_legacy_cleanup_error(&e, &remaining);
        }
        tx1_removed = true;
    }

    if !present.tx2_is_empty() {
        match run_legacy_drop_tx2(client, lock_timeout, &present.tx2_sql()).await {
            Ok(LegacyTx2Outcome::Dropped) => {}
            Ok(LegacyTx2Outcome::TriggersReappeared) => {
                if tx1_removed {
                    let removed = present.tx1_labels().join(", ");
                    tracing::info!(
                        "Removed legacy 0.2.12 stored ViewDefinition objects from PostgreSQL: {removed}"
                    );
                }
                let remaining = present.tx2_labels().join(", ");
                tracing::error!(
                    "Legacy 0.2.12 stored ViewDefinition triggers reappeared on resources \
                     before catalog objects could be dropped; remaining objects: {remaining}; \
                     will retry in the background"
                );
                return LegacyCleanupStatus::Retry;
            }
            Err(e) => {
                if tx1_removed {
                    let removed = present.tx1_labels().join(", ");
                    tracing::info!(
                        "Removed legacy 0.2.12 stored ViewDefinition objects from PostgreSQL: {removed}"
                    );
                }
                let remaining = present.tx2_labels().join(", ");
                return log_legacy_cleanup_error(&e, &remaining);
            }
        }
    }

    let removed = present.all_labels().join(", ");
    tracing::info!(
        "Removed legacy 0.2.12 stored ViewDefinition objects from PostgreSQL: {removed}"
    );
    LegacyCleanupStatus::Done
}

async fn unlock_migration_lock_or_discard(client: deadpool_postgres::Client) {
    if let Err(e) = client
        .execute("SELECT pg_advisory_unlock($1)", &[&MIGRATION_LOCK_KEY])
        .await
    {
        tracing::warn!(
            "Failed to release migration advisory lock after legacy stored-view cleanup ({e}); \
             discarding connection so the lock-holding session is not returned to the pool"
        );
        drop(deadpool_postgres::Object::take(client));
    }
}

/// Retries [`drop_legacy_stored_view_objects`] with exponential backoff
/// (doubling from `initial_interval` up to 15 minutes) until cleanup finishes,
/// a non-retryable error stops it, the database `schema_version` advances past
/// [`SCHEMA_VERSION`], the pool closes, or all owning backend handles are
/// dropped (`alive`).
pub(crate) fn spawn_legacy_stored_view_cleanup_retry(
    pool: deadpool_postgres::Pool,
    initial_interval: Duration,
    lock_timeout: Duration,
    running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    alive: std::sync::Weak<()>,
) {
    struct ClearOnDrop(std::sync::Arc<std::sync::atomic::AtomicBool>);
    impl Drop for ClearOnDrop {
        fn drop(&mut self) {
            self.0.store(false, std::sync::atomic::Ordering::Release);
        }
    }

    tokio::spawn(async move {
        let _guard = ClearOnDrop(running);
        let mut delay = initial_interval;
        loop {
            tokio::time::sleep(delay).await;
            if alive.upgrade().is_none() {
                return;
            }
            let mut client = match pool.get().await {
                Ok(client) => client,
                Err(deadpool_postgres::PoolError::Closed) => return,
                Err(e) => {
                    tracing::error!(
                        "Background cleanup of legacy 0.2.12 stored ViewDefinition objects \
                         could not acquire a PostgreSQL connection ({e}); will retry"
                    );
                    delay =
                        next_legacy_cleanup_backoff(delay, LEGACY_STORED_VIEW_RETRY_MAX_INTERVAL);
                    continue;
                }
            };
            let acquired: bool = match client
                .query_one("SELECT pg_try_advisory_lock($1)", &[&MIGRATION_LOCK_KEY])
                .await
            {
                Ok(row) => row.get(0),
                Err(e) => {
                    let candidates = all_legacy_candidate_labels();
                    if log_legacy_cleanup_error(&e, &candidates) == LegacyCleanupStatus::Done {
                        return;
                    }
                    delay =
                        next_legacy_cleanup_backoff(delay, LEGACY_STORED_VIEW_RETRY_MAX_INTERVAL);
                    continue;
                }
            };
            if !acquired {
                delay = next_legacy_cleanup_backoff(delay, LEGACY_STORED_VIEW_RETRY_MAX_INTERVAL);
                continue;
            }

            // Re-check schema_version under the advisory lock: another node may
            // have upgraded the database since startup.
            let recorded_version = client
                .query_opt(
                    "SELECT version FROM schema_version ORDER BY version DESC LIMIT 1",
                    &[],
                )
                .await
                .map(|row| row.map(|r| r.get::<_, i32>(0)));
            match recorded_version {
                Ok(Some(recorded)) if recorded > SCHEMA_VERSION => {
                    tracing::warn!(
                        "Stopping background cleanup of legacy 0.2.12 stored ViewDefinition \
                         objects: database schema_version {recorded} is newer than \
                         {SCHEMA_VERSION} supported by this HFS build"
                    );
                    unlock_migration_lock_or_discard(client).await;
                    return;
                }
                Ok(_) => {}
                Err(e) => {
                    let candidates = all_legacy_candidate_labels();
                    let status = log_legacy_cleanup_error(&e, &candidates);
                    unlock_migration_lock_or_discard(client).await;
                    if status == LegacyCleanupStatus::Done {
                        return;
                    }
                    delay =
                        next_legacy_cleanup_backoff(delay, LEGACY_STORED_VIEW_RETRY_MAX_INTERVAL);
                    continue;
                }
            }

            let status = drop_legacy_stored_view_objects(&mut client, lock_timeout).await;
            unlock_migration_lock_or_discard(client).await;
            if status == LegacyCleanupStatus::Done {
                return;
            }
            delay = next_legacy_cleanup_backoff(delay, LEGACY_STORED_VIEW_RETRY_MAX_INTERVAL);
        }
    });
}

/// Drops the fetch credentials (`fileRequestHeader` values, the
/// `fileEncryptionKey`) of every `$bulk-submit` manifest that is no longer
/// pending or processing (GHSA-g93p-8hm6-4f25).
///
/// A manifest now loses them as it reaches a terminal state. This clears the
/// rows that finished under an earlier build, where they stayed, in plain
/// JSON, for as long as the submission was retained. Run on every startup
/// rather than as a versioned migration, so it needs no `SCHEMA_VERSION` bump;
/// once clean it matches nothing.
async fn scrub_finished_manifest_fetch_secrets(
    client: &deadpool_postgres::Client,
) -> StorageResult<()> {
    let scrubbed = client
        .execute(
            "UPDATE bulk_manifests
             SET file_request_headers = NULL, file_encryption_key = NULL
             WHERE status NOT IN ('pending', 'processing')
               AND (file_request_headers IS NOT NULL OR file_encryption_key IS NOT NULL)",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("scrub finished manifest fetch credentials: {e}")))?;
    if scrubbed > 0 {
        tracing::info!(
            manifests = scrubbed,
            "Removed the stored file request headers and file encryption keys of finished $bulk-submit manifests"
        );
    }
    Ok(())
}

async fn acquire_migration_lock(client: &deadpool_postgres::Client) -> StorageResult<()> {
    loop {
        let acquired: bool = client
            .query_one("SELECT pg_try_advisory_lock($1)", &[&MIGRATION_LOCK_KEY])
            .await
            .map_err(|e| pg_error(format!("Failed to acquire migration lock: {e}")))?
            .get(0);
        if acquired {
            return Ok(());
        }

        tokio::time::sleep(MIGRATION_LOCK_RETRY_DELAY).await;
    }
}

async fn run_migrations(client: &mut deadpool_postgres::Client) -> StorageResult<()> {
    let current_version = get_schema_version(client).await?;
    // Its error returns before the `ensure_*` steps the caller runs after this.
    require_supported_schema_version(client, current_version).await?;

    if current_version == 0 {
        create_schema_v1(client).await?;
        set_schema_version(client, 1).await?;
        migrate_schema(client, 1, true).await?;
    } else if current_version < SCHEMA_VERSION {
        migrate_schema(client, current_version, false).await?;
    }

    Ok(())
}

/// Get the current schema version.
async fn get_schema_version(client: &deadpool_postgres::Client) -> StorageResult<i32> {
    client
        .execute(
            "CREATE TABLE IF NOT EXISTS schema_version (
                version INTEGER NOT NULL
            )",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Failed to create schema_version table: {}", e)))?;

    // Highest row, not an arbitrary one: the newer-schema refusal relies on this value.
    let row = client
        .query_opt(
            "SELECT version FROM schema_version ORDER BY version DESC LIMIT 1",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Failed to query schema version: {}", e)))?;

    Ok(row.map(|r| r.get::<_, i32>(0)).unwrap_or(0))
}

/// Records `version` unless the table already records it or a newer one, so a
/// write never lowers the recorded version (#2367).
///
/// One statement, so a crash cannot leave the table empty. Rows below `version`
/// are deleted and `version` inserted, which leaves one row as the earlier
/// DELETE + INSERT pair did. The `NOT EXISTS` reads the statement's snapshot, so
/// it still sees a row the CTE deletes; it therefore asks only for a row at
/// `version` or above, which the CTE never deletes. A write that finds one is a
/// no-op, not an error.
async fn set_schema_version<C>(client: &C, version: i32) -> StorageResult<()>
where
    C: GenericClient + ?Sized,
{
    client
        .execute(
            "WITH lower_versions AS (
                 DELETE FROM schema_version WHERE version < $1::integer
             )
             INSERT INTO schema_version (version)
             SELECT $1::integer
             WHERE NOT EXISTS (
                 SELECT 1 FROM schema_version WHERE version >= $1::integer
             )",
            &[&version],
        )
        .await
        .map_err(|e| pg_error(format!("Failed to set schema_version: {}", e)))?;

    Ok(())
}

/// Create the initial schema (version 1).
async fn create_schema_v1(client: &deadpool_postgres::Client) -> StorageResult<()> {
    // Main resources table
    client
        .execute(
            "CREATE TABLE IF NOT EXISTS resources (
                tenant_id TEXT NOT NULL,
                resource_type TEXT NOT NULL,
                id TEXT NOT NULL,
                version_id TEXT NOT NULL,
                data JSONB NOT NULL,
                last_updated TIMESTAMPTZ NOT NULL,
                is_deleted BOOLEAN NOT NULL DEFAULT FALSE,
                deleted_at TIMESTAMPTZ,
                PRIMARY KEY (tenant_id, resource_type, id)
            )",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Failed to create resources table: {}", e)))?;

    // Resource history table
    client
        .execute(
            "CREATE TABLE IF NOT EXISTS resource_history (
                tenant_id TEXT NOT NULL,
                resource_type TEXT NOT NULL,
                id TEXT NOT NULL,
                version_id TEXT NOT NULL,
                data JSONB NOT NULL,
                last_updated TIMESTAMPTZ NOT NULL,
                is_deleted BOOLEAN NOT NULL DEFAULT FALSE,
                PRIMARY KEY (tenant_id, resource_type, id, version_id)
            )",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Failed to create resource_history table: {}", e)))?;

    // Search index table
    client
        .execute(
            "CREATE TABLE IF NOT EXISTS search_index (
                id BIGSERIAL PRIMARY KEY,
                tenant_id TEXT NOT NULL,
                resource_type TEXT NOT NULL,
                resource_id TEXT NOT NULL,
                param_name TEXT NOT NULL,
                param_url TEXT,
                value_string TEXT,
                value_token_system TEXT,
                value_token_code TEXT,
                value_token_display TEXT,
                value_date TIMESTAMPTZ,
                value_date_precision TEXT,
                value_number DOUBLE PRECISION,
                value_quantity_value DOUBLE PRECISION,
                value_quantity_unit TEXT,
                value_quantity_system TEXT,
                value_reference TEXT,
                value_uri TEXT,
                composite_group INTEGER,
                value_identifier_type_system TEXT,
                value_identifier_type_code TEXT,
                value_reference_display TEXT,
                -- Slot-2 columns for the denormalized composite layout (#279).
                -- A composite instance is stored as ONE row carrying every
                -- component's value; 24 of the 46 R4 composites pair two
                -- components of the same type (almost all token+token, e.g.
                -- Observation.code-value-concept), which would otherwise
                -- collide. Slot 2 holds the second component of that type.
                -- Max observed per family is 2, so one extra slot suffices.
                value_token_system_2 TEXT,
                value_token_code_2 TEXT,
                value_number_2 DOUBLE PRECISION
                -- NOTE: there is deliberately no FOREIGN KEY to `resources`
                -- here. See `migrate_v23_to_v24` — every path that removes a
                -- resource row deletes this table's rows explicitly, and the
                -- constraint charged one extra SELECT plus a FOR KEY SHARE lock
                -- on the parent for every one of the ~39.5M index rows written.
            )",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Failed to create search_index table: {}", e)))?;

    // Create indexes
    create_indexes(client).await?;

    // Create FTS tables
    create_fts_tables(client).await?;

    Ok(())
}

/// Create indexes for efficient queries.
///
/// This is the version-1 index set, and it is deliberately left as written:
/// `create_schema_v1` is always followed by the whole migration chain, which
/// rebuilds, narrows or drops most of these against an empty table at no cost.
/// The chain is the single source of truth for the live index set — several
/// indexes named below (`idx_search_composite` in v27; `idx_search_reference`,
/// `idx_search_token_display` in v28) no longer exist by the time the schema is
/// current.
async fn create_indexes(client: &deadpool_postgres::Client) -> StorageResult<()> {
    let indexes = [
        // Resources table indexes
        "CREATE INDEX IF NOT EXISTS idx_resources_type ON resources(tenant_id, resource_type)",
        "CREATE INDEX IF NOT EXISTS idx_resources_updated ON resources(tenant_id, last_updated)",
        // History table indexes
        "CREATE INDEX IF NOT EXISTS idx_history_resource ON resource_history(tenant_id, resource_type, id)",
        "CREATE INDEX IF NOT EXISTS idx_history_updated ON resource_history(tenant_id, last_updated)",
        // Search index indexes
        "CREATE INDEX IF NOT EXISTS idx_search_string ON search_index(tenant_id, resource_type, param_name, value_string)",
        "CREATE INDEX IF NOT EXISTS idx_search_token ON search_index(tenant_id, resource_type, param_name, value_token_system, value_token_code)",
        "CREATE INDEX IF NOT EXISTS idx_search_date ON search_index(tenant_id, resource_type, param_name, value_date)",
        "CREATE INDEX IF NOT EXISTS idx_search_number ON search_index(tenant_id, resource_type, param_name, value_number)",
        "CREATE INDEX IF NOT EXISTS idx_search_quantity ON search_index(tenant_id, resource_type, param_name, value_quantity_value, value_quantity_unit)",
        "CREATE INDEX IF NOT EXISTS idx_search_reference ON search_index(tenant_id, resource_type, param_name, value_reference)",
        "CREATE INDEX IF NOT EXISTS idx_search_uri ON search_index(tenant_id, resource_type, param_name, value_uri)",
        "CREATE INDEX IF NOT EXISTS idx_search_composite ON search_index(tenant_id, resource_type, resource_id, param_name, composite_group)",
        // The denormalized composite layout (#279) answers "code = X AND value > Y"
        // from one row, so these two partial covering indexes serve the whole
        // composite surface: 19 of the 46 R4 composites are token+quantity (all
        // three benchmark shapes) and 20 are token+token. Both are restricted to
        // composite rows, which is a small slice of search_index.
        "CREATE INDEX IF NOT EXISTS idx_search_composite_token_quantity ON search_index
         (tenant_id, resource_type, param_name, value_token_code, value_quantity_value)
         INCLUDE (resource_id)
         WHERE composite_group IS NOT NULL",
        "CREATE INDEX IF NOT EXISTS idx_search_composite_token_token ON search_index
         (tenant_id, resource_type, param_name, value_token_code, value_token_code_2)
         INCLUDE (resource_id)
         WHERE composite_group IS NOT NULL",
        "CREATE INDEX IF NOT EXISTS idx_search_resource ON search_index(tenant_id, resource_type, resource_id)",
        "CREATE INDEX IF NOT EXISTS idx_search_token_display ON search_index(tenant_id, resource_type, param_name, value_token_display)",
        "CREATE INDEX IF NOT EXISTS idx_search_identifier_type ON search_index(tenant_id, resource_type, param_name, value_identifier_type_system, value_identifier_type_code)",
    ];

    for index_sql in &indexes {
        client
            .execute(*index_sql, &[])
            .await
            .map_err(|e| pg_error(format!("Failed to create index: {}", e)))?;
    }

    Ok(())
}

/// Create FTS (full-text search) tables using PostgreSQL tsvector/tsquery.
async fn create_fts_tables(client: &deadpool_postgres::Client) -> StorageResult<()> {
    // FTS table for resource narrative and full content
    client
        .execute(
            "CREATE TABLE IF NOT EXISTS resource_fts (
                resource_id TEXT NOT NULL,
                resource_type TEXT NOT NULL,
                tenant_id TEXT NOT NULL,
                narrative_text TEXT,
                full_content TEXT,
                narrative_tsvector TSVECTOR,
                content_tsvector TSVECTOR
                -- NOTE: there is deliberately no FOREIGN KEY to `resources`
                -- here. See `migrate_v27_to_v28`, and `migrate_v23_to_v24`
                -- for the same decision on `search_index`: every path that
                -- removes a resource row deletes this table's row explicitly,
                -- and the constraint charged one extra SELECT plus a
                -- `FOR KEY SHARE` lock on the parent for every full-text write.
            )",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Failed to create resource_fts table: {}", e)))?;

    // GIN indexes for tsvector columns
    client
        .execute(
            "CREATE INDEX IF NOT EXISTS idx_fts_narrative ON resource_fts USING GIN(narrative_tsvector)",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Failed to create narrative GIN index: {}", e)))?;

    client
        .execute(
            "CREATE INDEX IF NOT EXISTS idx_fts_content ON resource_fts USING GIN(content_tsvector)",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Failed to create content GIN index: {}", e)))?;

    // UNIQUE, not just an index: one resource has one full-text row. The write
    // path upserts on exactly these columns (`FTS_UPSERT_SQL`), which needs the
    // uniqueness to have somewhere to conflict, and `search_text` /
    // `search_content` join `resources` to this table, where a duplicate row
    // would return the same resource twice in a `_text` / `_content` page.
    client
        .execute(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_fts_lookup ON resource_fts(tenant_id, resource_type, resource_id)",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Failed to create FTS lookup index: {}", e)))?;

    // No `BEFORE INSERT` trigger derives the tsvectors here any more, and none
    // may be added back: the writer supplies them directly and leaves
    // `narrative_text` / `full_content` unbound, so a trigger reading those
    // columns would overwrite both vectors with the tsvector of an empty
    // string. See `migrate_v25_to_v26`.
    let _ = client
        .execute(
            "DROP TRIGGER IF EXISTS trg_update_fts_vectors ON resource_fts",
            &[],
        )
        .await;

    Ok(())
}

/// Run schema migrations from current version to latest.
///
/// `fresh` is true only when the version read under the migration lock was 0,
/// i.e. this ladder is creating the database. Steps that exist to protect data
/// or writers of an EXISTING database (v56's temporary trigger) skip themselves
/// on a fresh one. A fresh database interrupted mid-ladder restarts as an
/// existing one and gets them then, which is the safe direction.
async fn migrate_schema(
    client: &mut deadpool_postgres::Client,
    from_version: i32,
    fresh: bool,
) -> StorageResult<()> {
    let mut version = from_version;

    while version < SCHEMA_VERSION {
        match version {
            1 => migrate_v1_to_v2(client).await?,
            2 => migrate_v2_to_v3(client).await?,
            3 => migrate_v3_to_v4(client).await?,
            4 => migrate_v4_to_v5(client).await?,
            5 => migrate_v5_to_v6(client).await?,
            6 => migrate_v6_to_v7(client).await?,
            7 => migrate_v7_to_v8(client).await?,
            8 => migrate_v8_to_v9(client).await?,
            9 => migrate_v9_to_v10(client).await?,
            10 => migrate_v10_to_v11(client).await?,
            11 => migrate_v11_to_v12(client).await?,
            12 => migrate_v12_to_v13(client).await?,
            13 => migrate_v13_to_v14(client).await?,
            14 => migrate_v14_to_v15(client).await?,
            15 => migrate_v15_to_v16(client).await?,
            16 => migrate_v16_to_v17(client).await?,
            17 => migrate_v17_to_v18(client).await?,
            18 => migrate_v18_to_v19(client).await?,
            19 => migrate_v19_to_v20(client).await?,
            20 => migrate_v20_to_v21(client).await?,
            21 => migrate_v21_to_v22(client).await?,
            22 => migrate_v22_to_v23(client).await?,
            23 => migrate_v23_to_v24(client).await?,
            24 => migrate_v24_to_v25(client).await?,
            25 => migrate_v25_to_v26(client).await?,
            26 => migrate_v26_to_v27(client).await?,
            27 => migrate_v27_to_v28(client).await?,
            28 => migrate_v28_to_v29(client).await?,
            29 => migrate_v29_to_v30(client).await?,
            30 => migrate_v30_to_v31(client).await?,
            31 => migrate_v31_to_v32(client).await?,
            32 => migrate_v32_to_v33(client).await?,
            33 => migrate_v33_to_v34(client).await?,
            34 => migrate_v34_to_v35(client).await?,
            35 => migrate_v35_to_v36(client).await?,
            36 => {
                // The helper commits the v37 marker inside its transaction, so
                // the common loop must not stamp the same version again.
                migrate_v36_to_v37(client).await?;
                version += 1;
                continue;
            }
            37 => migrate_v37_to_v38(client).await?,
            38 => migrate_v38_to_v39(client).await?,
            39 => migrate_v39_to_v40(client).await?,
            40 => migrate_v40_to_v41(client).await?,
            41 => {
                // The helper writes the v42 marker inside its own transaction,
                // like v37, so the common loop must not stamp it again.
                migrate_v41_to_v42(client).await?;
                version += 1;
                continue;
            }
            // Not transactional: the marker is stamped by the common loop only
            // after every step (backfill, index builds, sweep) has finished.
            42 => migrate_v42_to_v43(client).await?,
            43 => {
                // The helper writes the v44 marker inside its own transaction,
                // like v42, so the common loop must not stamp it again.
                migrate_v43_to_v44(client).await?;
                version += 1;
                continue;
            }
            44 => {
                migrate_v44_to_v45(client).await?;
                version += 1;
                continue;
            }
            45 => migrate_v45_to_v46(client).await?,
            46 => {
                // The helper writes the v47 marker inside its own transaction,
                // like v44, so the common loop must not stamp it again.
                migrate_v46_to_v47(client).await?;
                version += 1;
                continue;
            }
            47 => {
                migrate_v47_to_v48(client).await?;
                version += 1;
                continue;
            }
            48 => migrate_v48_to_v49(client).await?,
            49 => migrate_v49_to_v50(client).await?,
            50 => {
                // Stamps the v51 marker inside its own transaction, like v48.
                migrate_v50_to_v51(client).await?;
                version += 1;
                continue;
            }
            51 => {
                // The helper writes the v52 marker inside its own transaction,
                // like v48, so the common loop must not stamp it again.
                migrate_v51_to_v52(client).await?;
                version += 1;
                continue;
            }
            52 => migrate_v52_to_v53(client).await?,
            53 => migrate_v53_to_v54(client).await?,
            // Not transactional: batched backfill and a concurrent index
            // build; the common loop stamps the marker after they finish.
            54 => migrate_v54_to_v55(client).await?,
            // Same shape as v55: column, batched backfill, concurrent indexes.
            55 => migrate_v55_to_v56(client, fresh).await?,
            56 => migrate_v56_to_v57(client).await?,
            57 => migrate_v57_to_v58(client).await?,
            58 => migrate_v58_to_v59(client).await?,
            // Not transactional: concurrent index build + swap; the common loop
            // stamps the v60 marker only after the new index is verified valid.
            59 => migrate_v59_to_v60(client).await?,
            _ => {
                return Err(pg_error(format!("Unknown schema version: {}", version)));
            }
        }
        version += 1;
        set_schema_version(client, version).await?;
    }

    Ok(())
}

/// v56 -> v57 (#2664): `bulk_manifests.attempts`, the claims a manifest has
/// used. A claim past `HFS_BULK_SUBMIT_MAX_ATTEMPTS` fails the manifest
/// instead of running it. The default is a constant, so the `ALTER` rewrites
/// nothing.
async fn migrate_v56_to_v57(client: &deadpool_postgres::Client) -> StorageResult<()> {
    client
        .batch_execute(
            "ALTER TABLE bulk_manifests
                 ADD COLUMN IF NOT EXISTS attempts INTEGER NOT NULL DEFAULT 0",
        )
        .await
        .map_err(|e| pg_error(format!("Migration v56->v57 failed: {e}")))?;
    Ok(())
}

/// The per-tenant SearchParameter epoch (v58): one row per tenant whose
/// `epoch` moves with every committed change to that tenant's
/// `SearchParameter` rows in `resources`. A write validates its cached overlay
/// by reading this one row instead of aggregating the tenant's ~1,400 seeded
/// SearchParameters (see `PostgresBackend::OVERLAY_FINGERPRINT_SQL`).
pub(crate) const SEARCH_PARAMETER_EPOCH_TABLE: &str = "search_parameter_epoch";

/// The row-trigger function that bumps a tenant's SearchParameter epoch.
const SP_EPOCH_FUNCTION: &str = "hfs_search_parameter_epoch_bump";
/// The statement-trigger function that bumps every epoch on `TRUNCATE`.
const SP_EPOCH_TRUNCATE_FUNCTION: &str = "hfs_search_parameter_epoch_truncated";

/// The epoch triggers on `resources`: name, event, `WHEN` clause. Each
/// `WHEN` limits the trigger to `SearchParameter` rows, so a write of any
/// other type queues no trigger event and calls no function. One trigger per
/// event because an `INSERT` trigger's `WHEN` cannot name `OLD`, nor a
/// `DELETE` trigger's `NEW`.
pub(crate) const SP_EPOCH_ROW_TRIGGERS: &[(&str, &str, &str)] = &[
    (
        "hfs_sp_epoch_insert",
        "INSERT",
        "NEW.resource_type = 'SearchParameter'",
    ),
    (
        "hfs_sp_epoch_update",
        "UPDATE",
        "OLD.resource_type = 'SearchParameter' OR NEW.resource_type = 'SearchParameter'",
    ),
    (
        "hfs_sp_epoch_delete",
        "DELETE",
        "OLD.resource_type = 'SearchParameter'",
    ),
];
/// The `TRUNCATE` trigger on `resources`.
pub(crate) const SP_EPOCH_TRUNCATE_TRIGGER: &str = "hfs_sp_epoch_truncate";

/// v57 -> v58: the SearchParameter epoch table and its triggers on
/// `resources`.
///
/// Before this every create and update validated the cached overlay with
/// `COUNT(*), MAX(last_updated)` over the tenant's live SearchParameters: an
/// index-only scan in name, but on a database autovacuum had not yet visited
/// every one of the ~1,400 index entries sent it to the heap, 2.1 ms a call
/// and two thirds of all statement time in the CRUD benchmark.
///
/// The epoch is maintained by the database, not by HFS, so it moves for every
/// writer of `resources` (another HFS process, an older build during a rolling
/// update, raw SQL), and it moves inside the writer's transaction: a reader
/// sees the new epoch exactly when it sees the changed row. That is the same
/// freshness the aggregate gave, and stricter in one case: a raw `UPDATE` of
/// a definition's body that leaves `last_updated` alone now moves it too.
///
/// The bump is an upsert of one row per tenant, so it row-locks that row until
/// commit. HFS already serializes a tenant's SearchParameter writes on the
/// exclusive tenant gate (`lock_protocol`), so no HFS writer waits on it that
/// was not already waiting.
///
/// Existing tenants with SearchParameters get a row at epoch 0, in the same
/// transaction as the triggers, so `TRUNCATE resources` (which bumps every
/// existing row; it cannot know which tenants the table held) moves them too.
/// A tenant with no row reads as epoch 0 and has no SearchParameter rows. The
/// probe also reads the row's `xmin`, so a row that is ever deleted and
/// re-created at a lower epoch still reads as a change.
///
/// `CREATE TRIGGER` takes `SHARE ROW EXCLUSIVE` on `resources`, which waits
/// for writers in flight; it runs under a short `lock_timeout` with retries,
/// like the v43 DDL, under the migration advisory lock. `DROP` + `CREATE
/// TRIGGER` in one transaction makes a replay leave exactly one of each.
async fn migrate_v57_to_v58(client: &mut deadpool_postgres::Client) -> StorageResult<()> {
    let ddl = search_parameter_epoch_ddl();
    let statements: Vec<&str> = ddl.iter().map(String::as_str).collect();
    run_short_ddl(client, "v57->v58", "search_parameter_epoch", &statements).await
}

/// The statements of [`migrate_v57_to_v58`], in order, each safe to repeat.
fn search_parameter_epoch_ddl() -> Vec<String> {
    let bump = |tenant: &str| {
        format!(
            "INSERT INTO {SEARCH_PARAMETER_EPOCH_TABLE} (tenant_id, epoch) VALUES ({tenant}, 1) \
             ON CONFLICT (tenant_id) DO UPDATE \
             SET epoch = {SEARCH_PARAMETER_EPOCH_TABLE}.epoch + 1;"
        )
    };
    let mut statements = vec![
        format!(
            "CREATE TABLE IF NOT EXISTS {SEARCH_PARAMETER_EPOCH_TABLE} (
                 tenant_id TEXT PRIMARY KEY,
                 epoch BIGINT NOT NULL
             )"
        ),
        format!(
            "CREATE OR REPLACE FUNCTION {SP_EPOCH_FUNCTION}() RETURNS trigger
             LANGUAGE plpgsql AS $fn$
             BEGIN
                 IF TG_OP IN ('UPDATE', 'DELETE') AND OLD.resource_type = 'SearchParameter' THEN
                     {old}
                 END IF;
                 IF TG_OP IN ('INSERT', 'UPDATE') AND NEW.resource_type = 'SearchParameter'
                    AND NOT (TG_OP = 'UPDATE'
                             AND OLD.resource_type = 'SearchParameter'
                             AND OLD.tenant_id = NEW.tenant_id) THEN
                     {new}
                 END IF;
                 RETURN NULL;
             END
             $fn$",
            old = bump("OLD.tenant_id"),
            new = bump("NEW.tenant_id"),
        ),
        format!(
            "CREATE OR REPLACE FUNCTION {SP_EPOCH_TRUNCATE_FUNCTION}() RETURNS trigger
             LANGUAGE plpgsql AS $fn$
             BEGIN
                 UPDATE {SEARCH_PARAMETER_EPOCH_TABLE} SET epoch = epoch + 1;
                 RETURN NULL;
             END
             $fn$"
        ),
    ];
    for (name, event, when) in SP_EPOCH_ROW_TRIGGERS {
        statements.push(format!(
            "DROP TRIGGER IF EXISTS {name} ON resources;
             CREATE TRIGGER {name} AFTER {event} ON resources
                 FOR EACH ROW WHEN ({when})
                 EXECUTE FUNCTION {SP_EPOCH_FUNCTION}()"
        ));
    }
    statements.push(format!(
        "DROP TRIGGER IF EXISTS {SP_EPOCH_TRUNCATE_TRIGGER} ON resources;
         CREATE TRIGGER {SP_EPOCH_TRUNCATE_TRIGGER} AFTER TRUNCATE ON resources
             FOR EACH STATEMENT EXECUTE FUNCTION {SP_EPOCH_TRUNCATE_FUNCTION}()"
    ));
    // Every tenant by a loose scan of the tenant-first `resources_pkey`
    // (`tenant_id, resource_type, id`; one probe per tenant, not a pass over
    // every row), keeping those that store any SearchParameter row.
    statements.push(format!(
        "WITH RECURSIVE tenant AS (
             SELECT min(tenant_id) AS tenant_id FROM resources
             UNION ALL
             SELECT (SELECT min(r.tenant_id) FROM resources r
                      WHERE r.tenant_id > tenant.tenant_id)
               FROM tenant WHERE tenant.tenant_id IS NOT NULL
         )
         INSERT INTO {SEARCH_PARAMETER_EPOCH_TABLE} (tenant_id, epoch)
         SELECT tenant.tenant_id, 0 FROM tenant
          WHERE tenant.tenant_id IS NOT NULL
            AND EXISTS (SELECT 1 FROM resources r
                         WHERE r.tenant_id = tenant.tenant_id
                           AND r.resource_type = 'SearchParameter')
         ON CONFLICT (tenant_id) DO NOTHING"
    ));
    statements
}

/// v58 -> v59 (#3021): `subscription_authority`, the authority of each
/// Subscription's last writer, kept outside the resource so no client write
/// can change it.
async fn migrate_v58_to_v59(client: &deadpool_postgres::Client) -> StorageResult<()> {
    client
        .batch_execute(super::subscription_authority::CREATE_TABLE_SQL)
        .await
        .map_err(|e| pg_error(format!("Migration v58->v59 failed: {e}")))?;
    Ok(())
}

/// v53 -> v54: index `bulk_submissions(updated_at)` for the expired-submission
/// sweep (#2280), which otherwise sorts the whole table on every pass.
async fn migrate_v53_to_v54(client: &deadpool_postgres::Client) -> StorageResult<()> {
    // One multi-statement simple query is one implicit transaction, so the
    // `SET LOCAL` covers the build without leaking a deployment-wide
    // `statement_timeout` into the session.
    client
        .batch_execute(
            "SET LOCAL statement_timeout = 0;
             CREATE INDEX IF NOT EXISTS idx_bulk_submissions_updated_at
                 ON bulk_submissions(updated_at);",
        )
        .await
        .map_err(|e| pg_error(format!("Migration v53->v54 failed: {}", e)))?;
    Ok(())
}

/// Name of the v55 partial index on `value_reference_target`.
const REFERENCE_TARGET_INDEX_NAME: &str = "idx_search_reference_target_v2";

/// Heap blocks per committed batch of the v55 backfill.
const REFERENCE_TARGET_BACKFILL_BLOCKS: u64 = 2_000;

/// Rows per statement of the v55 final sweep.
const REFERENCE_TARGET_SWEEP_ROWS: u64 = 10_000;

/// SQL expression deriving `value_reference_target` from the text expression
/// `value` (a column or a bound parameter), byte-for-byte equivalent to
/// [`crate::types::absolute_reference_target`]: for an absolute `http(s)`
/// reference `<base>/<Type>/<id>[/_history/<vid>][?query][#fragment]` it is
/// `Type/id`, otherwise `NULL`.
///
/// Steps, in the order the Rust function takes them: drop the scheme, cut at the
/// first `?` or `#`, cut at the first `/_history/`, then require a base segment
/// (any text, possibly empty, before a `/`) followed by a `Type` that starts
/// with an ASCII capital and continues alphanumeric, then an `id` of 1..=64
/// `[A-Za-z0-9.-]`. The single capture group is `Type/id`.
pub(crate) fn absolute_reference_target_sql(value: &str) -> String {
    format!(
        "(CASE WHEN {value} ~ '^https?://' THEN \
         substring(split_part(substring(regexp_replace({value}, '^https?://', '') \
         from '^[^?#]*'), '/_history/', 1) \
         from '^.*/([A-Z][A-Za-z0-9]*/[A-Za-z0-9.-]{{1,64}})$') END)"
    )
}

/// v54 -> v55: `value_reference_target`, the `Type/id` of a reference stored as
/// an absolute `http(s)` URL (#2394).
///
/// `value_reference` keeps the reference as written, so `Patient?_id=p1&
/// _revinclude=Provenance:target` and `subject=Patient/p1` never matched
/// `http://example.org/fhir/Patient/p1`. The writer now also stores the `Type/id`
/// in this column (the same value the MongoDB backend stores), and readers match
/// `value_reference_target = <Type/id>` as a second arm `OR`ed next to the
/// equality. A `UNION ALL` form was measured on 1.2M rows and was 145x slower for
/// a patient with 100k referrers (the sublink hides the `last_updated` order, so
/// the planner no longer stops early under `LIMIT`), so the `OR` stays. The
/// column is `NULL` for relative references, so the partial index stays small.
///
/// Steps, each safe to repeat: add the column in a short transaction under a
/// `lock_timeout`; backfill rows with an absolute `value_reference` in committed
/// batches of heap blocks selected by `ctid` range; build the partial index
/// `CONCURRENTLY` (an invalid leftover of an interrupted build is dropped
/// first); sweep rows written meanwhile by an instance that was not yet
/// upgraded. `statement_timeout` is disabled for the step and restored.
async fn migrate_v54_to_v55(client: &mut deadpool_postgres::Client) -> StorageResult<()> {
    let failed = |what: &str, e: &dyn std::fmt::Display| {
        pg_error(format!("Migration v54->v55 failed ({what}): {e}"))
    };
    let previous_timeout: String = client
        .query_one("SELECT current_setting('statement_timeout')", &[])
        .await
        .map_err(|e| failed("read statement_timeout", &e))?
        .get(0);
    client
        .batch_execute("SET statement_timeout = 0")
        .await
        .map_err(|e| failed("disable statement_timeout", &e))?;
    let result = build_reference_target(client).await;
    let restore = client
        .execute(
            "SELECT set_config('statement_timeout', $1, false)",
            &[&previous_timeout],
        )
        .await;
    result?;
    restore.map_err(|e| failed("restore statement_timeout", &e))?;

    // Best-effort, bounded like v43: the planner needs statistics on the new
    // column (and its partial index) before the first reference search.
    if let Err(e) =
        analyze_search_index_with_timeout(client, post_migration_analyze_timeout()).await
    {
        tracing::warn!(
            "Migration v54->v55: optional ANALYZE failed ({e}); the planner has no statistics on value_reference_target until autovacuum analyzes search_index"
        );
    }
    Ok(())
}

async fn build_reference_target(client: &mut deadpool_postgres::Client) -> StorageResult<()> {
    let failed = |what: &str, e: &dyn std::fmt::Display| {
        pg_error(format!("Migration v54->v55 failed ({what}): {e}"))
    };

    // 1. The column, behind a bounded lock wait, retried.
    const ATTEMPTS: u32 = 60;
    for attempt in 1..=ATTEMPTS {
        let outcome: Result<(), tokio_postgres::Error> = async {
            let tx = client.transaction().await?;
            tx.batch_execute("SET LOCAL lock_timeout = '2s'").await?;
            tx.batch_execute(
                "ALTER TABLE search_index ADD COLUMN IF NOT EXISTS value_reference_target TEXT",
            )
            .await?;
            tx.commit().await
        }
        .await;
        match outcome {
            Ok(()) => break,
            Err(e)
                if e.code() == Some(&tokio_postgres::error::SqlState::LOCK_NOT_AVAILABLE)
                    && attempt < ATTEMPTS =>
            {
                tracing::warn!(
                    "Migration v54->v55: waiting for a lock on search_index, attempt {attempt}"
                );
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Err(e) => return Err(failed("add column", &e)),
        }
    }

    // 2. Backfill by block range.
    let expr = absolute_reference_target_sql("value_reference");
    let batch_sql = |first_block: u64, block_count: u64| {
        format!(
            "UPDATE search_index SET value_reference_target = {expr} \
             WHERE value_reference ~ '^https?://' AND value_reference_target IS NULL \
             AND {expr} IS NOT NULL \
             AND ctid >= '({first_block},0)'::tid AND ctid < '({},0)'::tid",
            first_block + block_count
        )
    };
    let mut first_block = 0_u64;
    loop {
        let blocks: i64 = client
            .query_one(
                "SELECT pg_relation_size('search_index') / current_setting('block_size')::bigint",
                &[],
            )
            .await
            .map_err(|e| failed("table size", &e))?
            .get(0);
        if first_block >= blocks.max(0) as u64 {
            break;
        }
        let sql = batch_sql(first_block, REFERENCE_TARGET_BACKFILL_BLOCKS);
        client
            .execute(sql.as_str(), &[])
            .await
            .map_err(|e| failed("backfill", &e))?;
        first_block += REFERENCE_TARGET_BACKFILL_BLOCKS;
    }

    // 3. The index, built without blocking writers.
    let invalid: Option<bool> = client
        .query_opt(
            "SELECT NOT (i.indisvalid AND i.indisready) FROM pg_index i \
             JOIN pg_class c ON c.oid = i.indexrelid \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = current_schema() AND c.relname = $1",
            &[&REFERENCE_TARGET_INDEX_NAME],
        )
        .await
        .map_err(|e| failed("inspect index", &e))?
        .map(|row| row.get(0));
    if invalid == Some(true) {
        client
            .batch_execute(&format!(
                "DROP INDEX CONCURRENTLY IF EXISTS {REFERENCE_TARGET_INDEX_NAME}"
            ))
            .await
            .map_err(|e| failed("drop invalid index", &e))?;
    }
    if let Err(e) = client
        .batch_execute(&format!(
            "CREATE INDEX CONCURRENTLY IF NOT EXISTS {REFERENCE_TARGET_INDEX_NAME} \
             ON search_index (tenant_id, resource_type, param_name, value_reference_target) \
             WHERE value_reference_target IS NOT NULL"
        ))
        .await
    {
        if let Err(drop_error) = client
            .batch_execute(&format!(
                "DROP INDEX CONCURRENTLY IF EXISTS {REFERENCE_TARGET_INDEX_NAME}"
            ))
            .await
        {
            tracing::warn!(%drop_error, "Could not drop the invalid {REFERENCE_TARGET_INDEX_NAME}");
        }
        return Err(failed("create index", &e));
    }

    // 4. Rows written during the build by a not-yet-upgraded instance. The
    // `expr IS NOT NULL` conjunct makes the loop terminate: an `http(s)` value
    // that is not a FHIR reference never matches and is never selected.
    let sweep = format!(
        "UPDATE search_index SET value_reference_target = {expr} \
         WHERE ctid = ANY (ARRAY( \
             SELECT ctid FROM search_index \
             WHERE value_reference ~ '^https?://' AND value_reference_target IS NULL \
               AND {expr} IS NOT NULL \
             LIMIT {REFERENCE_TARGET_SWEEP_ROWS}))"
    );
    loop {
        let filled = client
            .execute(sweep.as_str(), &[])
            .await
            .map_err(|e| failed("sweep", &e))?;
        if filled == 0 {
            return Ok(());
        }
    }
}

/// Name of the TEMPORARY v56 trigger on `search_index`.
const QUANTITY_HIGH_TRIGGER: &str = "trg_search_index_quantity_high";

/// Name of the function the TEMPORARY v56 trigger runs.
const QUANTITY_HIGH_TRIGGER_FUNCTION: &str = "hfs_search_index_quantity_high";

/// TEMPORARY: protects rolling updates from builds older than #2602.
///
/// An old instance that keeps writing after the v56 backfill inserts quantity
/// rows with `value_quantity_high` NULL, and the filters compare on `high` with
/// no fallback, so such rows would silently stop matching `eq`/`gt`/`ge`/`eb`/
/// `ap`. This BEFORE INSERT trigger fills `high` (a point: high = value) when it
/// arrives NULL. Its `WHEN` clause means current writers, which always set
/// `high`, never invoke the function (zero cost); only an old writer pays
/// (~+10-50% on those inserts). A Range row (high already set) is untouched.
///
/// Created only when v56 UPGRADES an existing database (the ADD COLUMN
/// transaction). A database the migration ladder creates from scratch has no
/// older writer, so it gets no trigger and no function.
///
/// To be removed by migration v57 (`DROP TRIGGER IF EXISTS
/// trg_search_index_quantity_high ON search_index; DROP FUNCTION IF EXISTS
/// hfs_search_index_quantity_high();`) no earlier than the second release after
/// the one that ships #2602, and only once the upgrade notes forbid skipping
/// that release.
///
/// `DROP` + `CREATE TRIGGER` rather than `CREATE OR REPLACE TRIGGER`, which
/// needs PostgreSQL 14+; both run in the same transaction so a replay is
/// race-free and leaves exactly one trigger.
fn quantity_high_trigger_ddl() -> String {
    format!(
        "CREATE OR REPLACE FUNCTION {QUANTITY_HIGH_TRIGGER_FUNCTION}() RETURNS trigger \
         LANGUAGE plpgsql AS $fn$ \
         BEGIN \
           NEW.value_quantity_high := NEW.value_quantity_value; \
           NEW.value_quantity_canonical_high := COALESCE(NEW.value_quantity_canonical_high, NEW.value_quantity_canonical_value); \
           RETURN NEW; \
         END $fn$; \
         DROP TRIGGER IF EXISTS {QUANTITY_HIGH_TRIGGER} ON search_index; \
         CREATE TRIGGER {QUANTITY_HIGH_TRIGGER} BEFORE INSERT ON search_index \
         FOR EACH ROW WHEN (NEW.value_quantity_value IS NOT NULL AND NEW.value_quantity_high IS NULL) \
         EXECUTE FUNCTION {QUANTITY_HIGH_TRIGGER_FUNCTION}()"
    )
}

/// Heap blocks per committed batch of the v56 backfill.
const QUANTITY_HIGH_BACKFILL_BLOCKS: u64 = 2_000;

/// Rows per statement of the v56 final sweep.
const QUANTITY_HIGH_SWEEP_ROWS: u64 = 10_000;

/// The v56 indexes that lead with the upper bound of a quantity interval, as
/// `(name, CREATE INDEX body after the name)`. The first two serve `gt`/`ge`/`eb`
/// (and the `high` half of `eq`/`ne`) the way `idx_search_date_end` serves
/// dates. The last two hold ONLY proper Ranges (`high > value`), which a `Quantity`
/// or `Age` point never is, so they stay tiny; they answer the second group of
/// `ap` (`value < a AND high >= a AND high > value`), whose literal
/// `high > value` conjunct is what proves their predicate. No backfill: a Range
/// row never existed before #2602.
const QUANTITY_HIGH_INDEXES: [(&str, &str); 4] = [
    (
        "idx_search_quantity_high",
        "ON search_index (tenant_id, resource_type, param_name, value_quantity_high, value_quantity_value) \
         INCLUDE (resource_id, last_updated) \
         WHERE value_quantity_high IS NOT NULL",
    ),
    (
        "idx_search_quantity_canonical_high",
        "ON search_index (tenant_id, resource_type, param_name, value_quantity_canonical_unit, value_quantity_canonical_high, value_quantity_canonical_value) \
         WHERE value_quantity_canonical_high IS NOT NULL",
    ),
    (
        "idx_search_quantity_range",
        "ON search_index (tenant_id, resource_type, param_name, value_quantity_high, value_quantity_value) \
         INCLUDE (resource_id, last_updated) \
         WHERE value_quantity_high > value_quantity_value",
    ),
    (
        "idx_search_quantity_canonical_range",
        "ON search_index (tenant_id, resource_type, param_name, value_quantity_canonical_unit, value_quantity_canonical_high, value_quantity_canonical_value) \
         WHERE value_quantity_canonical_high > value_quantity_canonical_value",
    ),
];

/// The v20 newest-first quantity index, rebuilt by v56 so the fast path
/// (`Observation?value-quantity=gt100&_count=20`) keeps its early-terminating
/// scan after #2602.
///
/// v20 carried only `value_quantity_value` and was partial on it. After #2602
/// `gt`/`ge`/`eb` compare `value_quantity_high` alone, `ne` is `value < s OR
/// high >= e`: none of those implies `value_quantity_value IS NOT NULL`, so the
/// planner could not use the index and fell to `idx_search_quantity_high` plus a
/// sort of the whole match set (measured on 350k rows per type: broad `gt`
/// 0.12 ms -> 211-330 ms, `ne` 0.1 ms -> 430-530 ms). Every prefix's predicate is
/// strict in at least one of the two columns, so the partial predicate
/// `value_quantity_value IS NOT NULL OR value_quantity_high IS NOT NULL` is
/// provable for all of them, and both bounds ride in the payload so the scan
/// stays index-only. Same key and one more `double` per entry (+10% size, no
/// extra index to maintain on insert).
const QUANTITY_RECENT_INDEX: DateIndexSpec = DateIndexSpec {
    name: "idx_search_quantity_recent",
    temp_name: "idx_search_quantity_recent_v56_new",
    create: "(tenant_id, resource_type, param_name, last_updated DESC, resource_id ASC)
             INCLUDE (value_quantity_value, value_quantity_high, value_quantity_unit)
             WHERE value_quantity_value IS NOT NULL OR value_quantity_high IS NOT NULL",
    definition: "USING btree (tenant_id, resource_type, param_name, last_updated DESC, resource_id) INCLUDE (value_quantity_value, value_quantity_high, value_quantity_unit) WHERE ((value_quantity_value IS NOT NULL) OR (value_quantity_high IS NOT NULL))",
};

/// v55 -> v56: `value_quantity_high` and `value_quantity_canonical_high`, the
/// upper bound of a quantity interval (#2602).
///
/// A `Range` is indexed as the closed interval `[value_quantity_value,
/// value_quantity_high]`; a `Quantity` or `Age` is a point, so every existing row
/// gets `high = value` (and `canonical_high = canonical_value`) and keeps
/// matching exactly what it matched before. Stored `Range` values never produced
/// a row, so they become searchable only after `POST /$reindex`.
///
/// Steps, each safe to repeat, as in v55: add the columns under a `lock_timeout`;
/// backfill in committed batches of heap blocks selected by `ctid` range; build
/// the four partial indexes `CONCURRENTLY` (an invalid leftover is dropped
/// first; the two `*_range` ones need no backfill); rebuild
/// `idx_search_quantity_recent` with the upper bound in its payload
/// ([`QUANTITY_RECENT_INDEX`]); sweep rows written meanwhile by an instance that
/// was not yet upgraded. The temporary trigger is created in the first step on
/// an upgrade only, never on a database the ladder is creating (`fresh`).
/// `statement_timeout` is disabled for the step and restored.
async fn migrate_v55_to_v56(
    client: &mut deadpool_postgres::Client,
    fresh: bool,
) -> StorageResult<()> {
    let failed = |what: &str, e: &dyn std::fmt::Display| {
        pg_error(format!("Migration v55->v56 failed ({what}): {e}"))
    };
    let previous_timeout: String = client
        .query_one("SELECT current_setting('statement_timeout')", &[])
        .await
        .map_err(|e| failed("read statement_timeout", &e))?
        .get(0);
    client
        .batch_execute("SET statement_timeout = 0")
        .await
        .map_err(|e| failed("disable statement_timeout", &e))?;
    let result = build_quantity_high(client, fresh).await;
    let restore = client
        .execute(
            "SELECT set_config('statement_timeout', $1, false)",
            &[&previous_timeout],
        )
        .await;
    result?;
    restore.map_err(|e| failed("restore statement_timeout", &e))?;

    if let Err(e) =
        analyze_search_index_with_timeout(client, post_migration_analyze_timeout()).await
    {
        tracing::warn!(
            "Migration v55->v56: optional ANALYZE failed ({e}); the planner has no statistics on value_quantity_high until autovacuum analyzes search_index"
        );
    }
    Ok(())
}

async fn build_quantity_high(
    client: &mut deadpool_postgres::Client,
    fresh: bool,
) -> StorageResult<()> {
    let failed = |what: &str, e: &dyn std::fmt::Display| {
        pg_error(format!("Migration v55->v56 failed ({what}): {e}"))
    };

    // 1. The columns, behind a bounded lock wait, retried.
    const ATTEMPTS: u32 = 60;
    for attempt in 1..=ATTEMPTS {
        let outcome: Result<(), tokio_postgres::Error> = async {
            let tx = client.transaction().await?;
            tx.batch_execute("SET LOCAL lock_timeout = '2s'").await?;
            tx.batch_execute(
                "ALTER TABLE search_index \
                     ADD COLUMN IF NOT EXISTS value_quantity_high DOUBLE PRECISION, \
                     ADD COLUMN IF NOT EXISTS value_quantity_canonical_high DOUBLE PRECISION",
            )
            .await?;
            // Only an upgrade has older writers to protect; a database this
            // ladder is creating has none.
            if !fresh {
                tx.batch_execute(&quantity_high_trigger_ddl()).await?;
            }
            tx.commit().await
        }
        .await;
        match outcome {
            Ok(()) => break,
            Err(e)
                if e.code() == Some(&tokio_postgres::error::SqlState::LOCK_NOT_AVAILABLE)
                    && attempt < ATTEMPTS =>
            {
                tracing::warn!(
                    "Migration v55->v56: waiting for a lock on search_index, attempt {attempt}"
                );
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Err(e) => return Err(failed("add columns", &e)),
        }
    }

    // 2. Backfill by block range: a point's upper bound is its value.
    let batch_sql = |first_block: u64, block_count: u64| {
        format!(
            "UPDATE search_index SET value_quantity_high = value_quantity_value, \
                    value_quantity_canonical_high = value_quantity_canonical_value \
             WHERE value_quantity_value IS NOT NULL AND value_quantity_high IS NULL \
             AND ctid >= '({first_block},0)'::tid AND ctid < '({},0)'::tid",
            first_block + block_count
        )
    };
    let mut first_block = 0_u64;
    loop {
        let blocks: i64 = client
            .query_one(
                "SELECT pg_relation_size('search_index') / current_setting('block_size')::bigint",
                &[],
            )
            .await
            .map_err(|e| failed("table size", &e))?
            .get(0);
        if first_block >= blocks.max(0) as u64 {
            break;
        }
        let sql = batch_sql(first_block, QUANTITY_HIGH_BACKFILL_BLOCKS);
        client
            .execute(sql.as_str(), &[])
            .await
            .map_err(|e| failed("backfill", &e))?;
        first_block += QUANTITY_HIGH_BACKFILL_BLOCKS;
    }

    // 3. The indexes, built without blocking writers.
    for (name, body) in QUANTITY_HIGH_INDEXES {
        let invalid: Option<bool> = client
            .query_opt(
                "SELECT NOT (i.indisvalid AND i.indisready) FROM pg_index i \
                 JOIN pg_class c ON c.oid = i.indexrelid \
                 JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = current_schema() AND c.relname = $1",
                &[&name],
            )
            .await
            .map_err(|e| failed("inspect index", &e))?
            .map(|row| row.get(0));
        if invalid == Some(true) {
            client
                .batch_execute(&format!("DROP INDEX CONCURRENTLY IF EXISTS {name}"))
                .await
                .map_err(|e| failed("drop invalid index", &e))?;
        }
        if let Err(e) = client
            .batch_execute(&format!(
                "CREATE INDEX CONCURRENTLY IF NOT EXISTS {name} {body}"
            ))
            .await
        {
            if let Err(drop_error) = client
                .batch_execute(&format!("DROP INDEX CONCURRENTLY IF EXISTS {name}"))
                .await
            {
                tracing::warn!(%drop_error, "Could not drop the invalid {name}");
            }
            return Err(failed("create index", &e));
        }
    }

    // 3b. The newest-first index, rebuilt with the upper bound in its payload
    // and a predicate the `high`-only prefixes imply. Built under a temporary
    // name and swapped in, so the old one serves searches until the new is ready.
    rebuild_date_index(client, &QUANTITY_RECENT_INDEX, "v55->v56").await?;

    // 4. Rows written during the build by a not-yet-upgraded instance.
    let sweep = format!(
        "UPDATE search_index SET value_quantity_high = value_quantity_value, \
                value_quantity_canonical_high = value_quantity_canonical_value \
         WHERE ctid = ANY (ARRAY( \
             SELECT ctid FROM search_index \
             WHERE value_quantity_value IS NOT NULL AND value_quantity_high IS NULL \
             LIMIT {QUANTITY_HIGH_SWEEP_ROWS}))"
    );
    loop {
        let filled = client
            .execute(sweep.as_str(), &[])
            .await
            .map_err(|e| failed("sweep", &e))?;
        if filled == 0 {
            return Ok(());
        }
    }
}

/// v1 -> v2: Add new columns for enhanced search.
async fn migrate_v1_to_v2(client: &deadpool_postgres::Client) -> StorageResult<()> {
    let migrations = [
        "ALTER TABLE search_index ADD COLUMN IF NOT EXISTS param_url TEXT",
        "ALTER TABLE search_index ADD COLUMN IF NOT EXISTS value_date_precision TEXT",
        "ALTER TABLE search_index ADD COLUMN IF NOT EXISTS value_quantity_system TEXT",
        "ALTER TABLE search_index ADD COLUMN IF NOT EXISTS composite_group INTEGER",
    ];

    for sql in &migrations {
        client
            .execute(*sql, &[])
            .await
            .map_err(|e| pg_error(format!("Migration v1->v2 failed: {}", e)))?;
    }

    let indexes = [
        "CREATE INDEX IF NOT EXISTS idx_search_quantity ON search_index(tenant_id, resource_type, param_name, value_quantity_value, value_quantity_unit)",
        "CREATE INDEX IF NOT EXISTS idx_search_composite ON search_index(tenant_id, resource_type, resource_id, param_name, composite_group)",
        "CREATE INDEX IF NOT EXISTS idx_search_resource ON search_index(tenant_id, resource_type, resource_id)",
    ];

    for index_sql in &indexes {
        client
            .execute(*index_sql, &[])
            .await
            .map_err(|e| pg_error(format!("Migration v1->v2 index creation failed: {}", e)))?;
    }

    Ok(())
}

/// v2 -> v3: Add FTS support.
async fn migrate_v2_to_v3(client: &deadpool_postgres::Client) -> StorageResult<()> {
    create_fts_tables(client).await
}

/// v3 -> v4: Add token display and identifier type columns.
async fn migrate_v3_to_v4(client: &deadpool_postgres::Client) -> StorageResult<()> {
    let migrations = [
        "ALTER TABLE search_index ADD COLUMN IF NOT EXISTS value_token_display TEXT",
        "ALTER TABLE search_index ADD COLUMN IF NOT EXISTS value_identifier_type_system TEXT",
        "ALTER TABLE search_index ADD COLUMN IF NOT EXISTS value_identifier_type_code TEXT",
    ];

    for sql in &migrations {
        client
            .execute(*sql, &[])
            .await
            .map_err(|e| pg_error(format!("Migration v3->v4 failed: {}", e)))?;
    }

    let indexes = [
        "CREATE INDEX IF NOT EXISTS idx_search_token_display ON search_index(tenant_id, resource_type, param_name, value_token_display)",
        "CREATE INDEX IF NOT EXISTS idx_search_identifier_type ON search_index(tenant_id, resource_type, param_name, value_identifier_type_system, value_identifier_type_code)",
    ];

    for index_sql in &indexes {
        client
            .execute(*index_sql, &[])
            .await
            .map_err(|e| pg_error(format!("Migration v3->v4 index creation failed: {}", e)))?;
    }

    Ok(())
}

/// v4 -> v5: No-op for PostgreSQL (FTS triggers handled at creation time).
async fn migrate_v4_to_v5(_client: &deadpool_postgres::Client) -> StorageResult<()> {
    // PostgreSQL FTS triggers are created in create_fts_tables and handle
    // all fields including token display. No migration needed.
    Ok(())
}

/// v5 -> v6: Add bulk export and bulk submit tables.
async fn migrate_v5_to_v6(client: &deadpool_postgres::Client) -> StorageResult<()> {
    // Bulk Export tables
    client
        .execute(
            "CREATE TABLE IF NOT EXISTS bulk_export_jobs (
                id TEXT PRIMARY KEY,
                tenant_id TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'accepted',
                level TEXT NOT NULL,
                group_id TEXT,
                request_json TEXT NOT NULL,
                transaction_time TIMESTAMPTZ NOT NULL,
                started_at TIMESTAMPTZ,
                completed_at TIMESTAMPTZ,
                error_message TEXT,
                current_type TEXT,
                created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
            )",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Failed to create bulk_export_jobs table: {}", e)))?;

    client
        .execute(
            "CREATE INDEX IF NOT EXISTS idx_export_jobs_tenant ON bulk_export_jobs(tenant_id, status)",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Failed to create idx_export_jobs_tenant: {}", e)))?;

    client
        .execute(
            "CREATE TABLE IF NOT EXISTS bulk_export_progress (
                job_id TEXT NOT NULL,
                resource_type TEXT NOT NULL,
                total_count INTEGER,
                exported_count INTEGER DEFAULT 0,
                error_count INTEGER DEFAULT 0,
                cursor_state TEXT,
                PRIMARY KEY (job_id, resource_type),
                FOREIGN KEY (job_id) REFERENCES bulk_export_jobs(id) ON DELETE CASCADE
            )",
            &[],
        )
        .await
        .map_err(|e| {
            pg_error(format!(
                "Failed to create bulk_export_progress table: {}",
                e
            ))
        })?;

    client
        .execute(
            "CREATE TABLE IF NOT EXISTS bulk_export_files (
                id BIGSERIAL PRIMARY KEY,
                job_id TEXT NOT NULL,
                resource_type TEXT NOT NULL,
                file_type TEXT NOT NULL DEFAULT 'output',
                file_path TEXT NOT NULL,
                resource_count INTEGER DEFAULT 0,
                byte_count BIGINT DEFAULT 0,
                created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                FOREIGN KEY (job_id) REFERENCES bulk_export_jobs(id) ON DELETE CASCADE
            )",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Failed to create bulk_export_files table: {}", e)))?;

    client
        .execute(
            "CREATE INDEX IF NOT EXISTS idx_export_files_job ON bulk_export_files(job_id)",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Failed to create idx_export_files_job: {}", e)))?;

    // Bulk Submit tables
    client
        .execute(
            "CREATE TABLE IF NOT EXISTS bulk_submissions (
                tenant_id TEXT NOT NULL,
                submitter TEXT NOT NULL,
                submission_id TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'in-progress',
                created_at TIMESTAMPTZ NOT NULL,
                updated_at TIMESTAMPTZ NOT NULL,
                completed_at TIMESTAMPTZ,
                metadata JSONB,
                PRIMARY KEY (tenant_id, submitter, submission_id)
            )",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Failed to create bulk_submissions table: {}", e)))?;

    client
        .execute(
            "CREATE INDEX IF NOT EXISTS idx_bulk_submissions_status ON bulk_submissions(tenant_id, status)",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Failed to create idx_bulk_submissions_status: {}", e)))?;

    client
        .execute(
            "CREATE TABLE IF NOT EXISTS bulk_manifests (
                tenant_id TEXT NOT NULL,
                submitter TEXT NOT NULL,
                submission_id TEXT NOT NULL,
                manifest_id TEXT NOT NULL,
                manifest_url TEXT,
                replaces_manifest_url TEXT,
                status TEXT NOT NULL DEFAULT 'pending',
                added_at TIMESTAMPTZ NOT NULL,
                total_entries INTEGER DEFAULT 0,
                processed_entries INTEGER DEFAULT 0,
                failed_entries INTEGER DEFAULT 0,
                PRIMARY KEY (tenant_id, submitter, submission_id, manifest_id),
                FOREIGN KEY (tenant_id, submitter, submission_id)
                    REFERENCES bulk_submissions(tenant_id, submitter, submission_id) ON DELETE CASCADE
            )",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Failed to create bulk_manifests table: {}", e)))?;

    client
        .execute(
            "CREATE TABLE IF NOT EXISTS bulk_entry_results (
                tenant_id TEXT NOT NULL,
                submitter TEXT NOT NULL,
                submission_id TEXT NOT NULL,
                manifest_id TEXT NOT NULL,
                file_url TEXT NOT NULL DEFAULT '',
                line_number INTEGER NOT NULL,
                resource_type TEXT NOT NULL,
                resource_id TEXT,
                created BOOLEAN,
                outcome TEXT NOT NULL,
                operation_outcome JSONB,
                PRIMARY KEY (tenant_id, submitter, submission_id, manifest_id, file_url, line_number),
                FOREIGN KEY (tenant_id, submitter, submission_id, manifest_id)
                    REFERENCES bulk_manifests(tenant_id, submitter, submission_id, manifest_id) ON DELETE CASCADE
            )",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Failed to create bulk_entry_results table: {}", e)))?;

    // #457 migration for pre-existing tables: line numbers restart per output
    // file, so the file belongs in the key — without it every file after the
    // first collided on its first entry. Pre-migration rows keep ''.
    client
        .execute(
            "ALTER TABLE bulk_entry_results ADD COLUMN IF NOT EXISTS file_url TEXT NOT NULL DEFAULT ''",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Failed to add bulk_entry_results.file_url: {}", e)))?;
    client
        .execute(
            "DO $$
             BEGIN
               IF NOT EXISTS (
                 SELECT 1 FROM information_schema.key_column_usage
                 WHERE table_name = 'bulk_entry_results'
                   AND constraint_name = 'bulk_entry_results_pkey'
                   AND column_name = 'file_url'
               ) THEN
                 ALTER TABLE bulk_entry_results DROP CONSTRAINT bulk_entry_results_pkey;
                 ALTER TABLE bulk_entry_results ADD PRIMARY KEY
                   (tenant_id, submitter, submission_id, manifest_id, file_url, line_number);
               END IF;
             END $$",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Failed to rekey bulk_entry_results: {}", e)))?;

    client
        .execute(
            "CREATE INDEX IF NOT EXISTS idx_bulk_entry_results_outcome
             ON bulk_entry_results(tenant_id, submitter, submission_id, manifest_id, outcome)",
            &[],
        )
        .await
        .map_err(|e| {
            pg_error(format!(
                "Failed to create idx_bulk_entry_results_outcome: {}",
                e
            ))
        })?;

    client
        .execute(
            "CREATE TABLE IF NOT EXISTS bulk_submission_changes (
                tenant_id TEXT NOT NULL,
                submitter TEXT NOT NULL,
                submission_id TEXT NOT NULL,
                change_id TEXT NOT NULL,
                manifest_id TEXT NOT NULL,
                change_type TEXT NOT NULL,
                resource_type TEXT NOT NULL,
                resource_id TEXT NOT NULL,
                previous_version TEXT,
                new_version TEXT NOT NULL,
                previous_content JSONB,
                changed_at TIMESTAMPTZ NOT NULL,
                PRIMARY KEY (tenant_id, submitter, submission_id, change_id),
                FOREIGN KEY (tenant_id, submitter, submission_id)
                    REFERENCES bulk_submissions(tenant_id, submitter, submission_id) ON DELETE CASCADE
            )",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Failed to create bulk_submission_changes table: {}", e)))?;

    client
        .execute(
            "CREATE INDEX IF NOT EXISTS idx_bulk_changes_resource
             ON bulk_submission_changes(tenant_id, resource_type, resource_id)",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Failed to create idx_bulk_changes_resource: {}", e)))?;

    Ok(())
}

/// v6 -> v7: Add FHIR version tracking.
async fn migrate_v6_to_v7(client: &deadpool_postgres::Client) -> StorageResult<()> {
    let migrations = [
        "ALTER TABLE resources ADD COLUMN IF NOT EXISTS fhir_version TEXT NOT NULL DEFAULT '4.0'",
        "ALTER TABLE resource_history ADD COLUMN IF NOT EXISTS fhir_version TEXT NOT NULL DEFAULT '4.0'",
    ];

    for sql in &migrations {
        client
            .execute(*sql, &[])
            .await
            .map_err(|e| pg_error(format!("Migration v6->v7 failed: {}", e)))?;
    }

    client
        .execute(
            "CREATE INDEX IF NOT EXISTS idx_resources_fhir_version ON resources(tenant_id, fhir_version)",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Migration v6->v7 index creation failed: {}", e)))?;

    Ok(())
}

/// v7 -> v8: Add bulk-export worker/lease support.
async fn migrate_v7_to_v8(client: &deadpool_postgres::Client) -> StorageResult<()> {
    let migrations = [
        "ALTER TABLE bulk_export_jobs ADD COLUMN IF NOT EXISTS worker_id TEXT",
        "ALTER TABLE bulk_export_jobs ADD COLUMN IF NOT EXISTS lease_expiry TIMESTAMPTZ",
        "ALTER TABLE bulk_export_jobs ADD COLUMN IF NOT EXISTS fencing_token BIGINT NOT NULL DEFAULT 0",
        "ALTER TABLE bulk_export_jobs ADD COLUMN IF NOT EXISTS heartbeat_at TIMESTAMPTZ",
        "ALTER TABLE bulk_export_jobs ADD COLUMN IF NOT EXISTS owner_subject TEXT",
        "ALTER TABLE bulk_export_jobs ADD COLUMN IF NOT EXISTS request_url TEXT NOT NULL DEFAULT ''",
        "ALTER TABLE bulk_export_jobs ADD COLUMN IF NOT EXISTS fhir_version TEXT NOT NULL DEFAULT '4.0'",
        "ALTER TABLE bulk_export_files ADD COLUMN IF NOT EXISTS part_index INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE bulk_export_files ADD COLUMN IF NOT EXISTS fencing_token BIGINT NOT NULL DEFAULT 0",
    ];
    for sql in &migrations {
        client
            .execute(*sql, &[])
            .await
            .map_err(|e| pg_error(format!("Migration v7->v8 failed: {}", e)))?;
    }

    // Backfill part_index: 0-based sequential per (job_id, file_type, resource_type).
    client
        .execute(
            "UPDATE bulk_export_files SET part_index = sub.rn FROM (
                SELECT id, ROW_NUMBER() OVER (
                    PARTITION BY job_id, file_type, resource_type ORDER BY id
                ) - 1 AS rn FROM bulk_export_files
             ) sub WHERE bulk_export_files.id = sub.id",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Migration v7->v8 backfill failed: {}", e)))?;

    let indexes = [
        "CREATE INDEX IF NOT EXISTS idx_export_jobs_claim
         ON bulk_export_jobs(tenant_id, status, lease_expiry)",
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_export_files_part
         ON bulk_export_files(job_id, file_type, resource_type, part_index)",
    ];
    for sql in &indexes {
        client
            .execute(*sql, &[])
            .await
            .map_err(|e| pg_error(format!("Migration v7->v8 index failed: {}", e)))?;
    }

    Ok(())
}

/// Migrate from schema version 8 to version 9.
///
/// Adds the async Bulk Data Submit worker layer on top of the existing
/// synchronous bulk-submit ingestion tables (mirrors the SQLite v8->v9 migration).
async fn migrate_v8_to_v9(client: &deadpool_postgres::Client) -> StorageResult<()> {
    add_bulk_submit_worker_schema(client, "Migration v8->v9").await
}

async fn add_bulk_submit_worker_schema(
    client: &deadpool_postgres::Client,
    migration_label: &str,
) -> StorageResult<()> {
    let migrations = [
        // bulk_submissions: REST status + auth columns.
        "ALTER TABLE bulk_submissions ADD COLUMN IF NOT EXISTS owner_subject TEXT",
        "ALTER TABLE bulk_submissions ADD COLUMN IF NOT EXISTS poll_token TEXT",
        "ALTER TABLE bulk_submissions ADD COLUMN IF NOT EXISTS transaction_time TIMESTAMPTZ",
        "ALTER TABLE bulk_submissions ADD COLUMN IF NOT EXISTS requires_access_token BOOLEAN",
        "ALTER TABLE bulk_submissions ADD COLUMN IF NOT EXISTS request_url TEXT",
        // bulk_manifests: worker lease/fencing + kickoff parameters + resume cursor.
        "ALTER TABLE bulk_manifests ADD COLUMN IF NOT EXISTS worker_id TEXT",
        "ALTER TABLE bulk_manifests ADD COLUMN IF NOT EXISTS lease_expiry TIMESTAMPTZ",
        "ALTER TABLE bulk_manifests ADD COLUMN IF NOT EXISTS fencing_token BIGINT NOT NULL DEFAULT 0",
        "ALTER TABLE bulk_manifests ADD COLUMN IF NOT EXISTS fhir_base_url TEXT",
        "ALTER TABLE bulk_manifests ADD COLUMN IF NOT EXISTS output_format TEXT",
        "ALTER TABLE bulk_manifests ADD COLUMN IF NOT EXISTS file_request_headers TEXT",
        "ALTER TABLE bulk_manifests ADD COLUMN IF NOT EXISTS oauth_metadata_urls TEXT",
        "ALTER TABLE bulk_manifests ADD COLUMN IF NOT EXISTS file_encryption_key TEXT",
        "ALTER TABLE bulk_manifests ADD COLUMN IF NOT EXISTS last_processed_line BIGINT NOT NULL DEFAULT 0",
        "ALTER TABLE bulk_manifests ADD COLUMN IF NOT EXISTS import_directives TEXT",
        "ALTER TABLE bulk_manifests ADD COLUMN IF NOT EXISTS submission_metadata TEXT",
        "ALTER TABLE bulk_manifests ADD COLUMN IF NOT EXISTS bytes_processed BIGINT NOT NULL DEFAULT 0",
        "ALTER TABLE bulk_manifests ADD COLUMN IF NOT EXISTS bytes_total BIGINT NOT NULL DEFAULT 0",
        // Pre-ingest phase hint (#953). `phase` is nullable because a manifest
        // has none until a worker claims it, and an unrecognized string decodes
        // back to `None` rather than failing the read.
        "ALTER TABLE bulk_manifests ADD COLUMN IF NOT EXISTS phase TEXT",
        "ALTER TABLE bulk_manifests ADD COLUMN IF NOT EXISTS files_done BIGINT NOT NULL DEFAULT 0",
        "ALTER TABLE bulk_manifests ADD COLUMN IF NOT EXISTS files_total BIGINT NOT NULL DEFAULT 0",
    ];
    for sql in &migrations {
        client
            .execute(*sql, &[])
            .await
            .map_err(|e| pg_error(format!("{} failed: {}", migration_label, e)))?;
    }

    client
        .execute(
            "CREATE TABLE IF NOT EXISTS bulk_submit_files (
                id BIGSERIAL PRIMARY KEY,
                tenant_id TEXT NOT NULL,
                submitter TEXT NOT NULL,
                submission_id TEXT NOT NULL,
                manifest_url TEXT,
                file_type TEXT NOT NULL,
                resource_type TEXT,
                part_index INTEGER NOT NULL DEFAULT 0,
                fencing_token BIGINT NOT NULL DEFAULT 0,
                file_path TEXT NOT NULL,
                line_count BIGINT NOT NULL DEFAULT 0,
                byte_count BIGINT NOT NULL DEFAULT 0,
                count_severity TEXT,
                created_at TIMESTAMPTZ NOT NULL,
                FOREIGN KEY (tenant_id, submitter, submission_id)
                    REFERENCES bulk_submissions(tenant_id, submitter, submission_id) ON DELETE CASCADE
            )",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Failed to create bulk_submit_files: {}", e)))?;

    let indexes = [
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_bulk_submissions_poll_token
         ON bulk_submissions(poll_token)",
        "CREATE INDEX IF NOT EXISTS idx_bulk_manifests_claim
         ON bulk_manifests(tenant_id, status, lease_expiry)",
        "CREATE INDEX IF NOT EXISTS idx_bulk_submit_files_submission
         ON bulk_submit_files(tenant_id, submitter, submission_id)",
    ];
    for sql in &indexes {
        client
            .execute(*sql, &[])
            .await
            .map_err(|e| pg_error(format!("{} index failed: {}", migration_label, e)))?;
    }

    Ok(())
}

/// v9 -> v10: reference display, UCUM-canonical quantity columns,
/// and case/accent-folded string column.
async fn migrate_v9_to_v10(client: &deadpool_postgres::Client) -> StorageResult<()> {
    let stmts = [
        "ALTER TABLE search_index ADD COLUMN IF NOT EXISTS value_reference_display TEXT",
        "CREATE INDEX IF NOT EXISTS idx_search_reference_display
         ON search_index(tenant_id, resource_type, param_name, value_reference_display)",
        "ALTER TABLE search_index ADD COLUMN IF NOT EXISTS value_quantity_canonical_value DOUBLE PRECISION",
        "ALTER TABLE search_index ADD COLUMN IF NOT EXISTS value_quantity_canonical_unit TEXT",
        "ALTER TABLE search_index ADD COLUMN IF NOT EXISTS value_string_folded TEXT",
        "CREATE INDEX IF NOT EXISTS idx_search_quantity_canonical
         ON search_index(tenant_id, resource_type, param_name, value_quantity_canonical_unit, value_quantity_canonical_value)",
        "CREATE INDEX IF NOT EXISTS idx_search_string_folded
         ON search_index(tenant_id, resource_type, param_name, value_string_folded)",
    ];
    for sql in stmts {
        client
            .execute(sql, &[])
            .await
            .map_err(|e| pg_error(format!("Migration v9->v10 failed: {}", e)))?;
    }
    Ok(())
}

/// v10 -> v11: Add columns supporting `_contained` search. Index rows extracted
/// from a container's `contained[]` entries are flagged `is_contained = TRUE`
/// and carry the contained resource's type and local id; the row's
/// `resource_type` / `resource_id` continue to identify the container.
async fn migrate_v10_to_v11(client: &deadpool_postgres::Client) -> StorageResult<()> {
    let stmts = [
        "ALTER TABLE search_index ADD COLUMN IF NOT EXISTS is_contained BOOLEAN NOT NULL DEFAULT FALSE",
        "ALTER TABLE search_index ADD COLUMN IF NOT EXISTS contained_type TEXT",
        "ALTER TABLE search_index ADD COLUMN IF NOT EXISTS contained_local_id TEXT",
        "CREATE INDEX IF NOT EXISTS idx_search_contained
         ON search_index(tenant_id, contained_type, is_contained, param_name)",
    ];
    for sql in stmts {
        client
            .execute(sql, &[])
            .await
            .map_err(|e| pg_error(format!("Migration v10->v11 failed: {}", e)))?;
    }
    Ok(())
}

/// v11 -> v12: add async Bulk Data Submit worker schema for databases that
/// reached v11 through main before this feature branch was merged.
async fn migrate_v11_to_v12(client: &deadpool_postgres::Client) -> StorageResult<()> {
    add_bulk_submit_worker_schema(client, "Migration v11->v12").await
}

/// v12 -> v13: Add the `user_settings` table backing the per-user UI settings
/// store (theme, default tenant, active FHIR version, recent queries, …).
///
/// One opaque JSONB document is stored per user, keyed by `user_key`, with a
/// monotonic `version` for optimistic locking. This table is independent of the
/// FHIR `resources` table so UI preferences never leak into FHIR machinery.
async fn migrate_v12_to_v13(client: &deadpool_postgres::Client) -> StorageResult<()> {
    client
        .execute(
            "CREATE TABLE IF NOT EXISTS user_settings (
                user_key   TEXT PRIMARY KEY,
                data       JSONB NOT NULL,
                version    BIGINT NOT NULL DEFAULT 1,
                updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
            )",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Migration v12->v13 failed: {}", e)))?;
    Ok(())
}

/// The layout of `search_index`, recorded once at the v17 -> v18 migration.
///
/// v18 denormalizes the pagination sort key (`last_updated`) onto every index
/// row so that `ORDER BY last_updated DESC LIMIT n` can be answered from
/// `search_index` alone. Only the write path can populate it — the value belongs
/// to the resource, and a resource has many index rows — so an existing table
/// cannot be backfilled by SQL and its rows keep `last_updated IS NULL`.
///
/// The marker records which case a database is in, so the read path can use the
/// denormalized key only where every row actually has one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexLayout {
    /// Every `search_index` row carries `last_updated`.
    Denormalized,
    /// Rows predate v18 and have no sort key; read paths must use the v16 form.
    Legacy,
}

/// Reads the recorded layout. Databases that never ran the v18 migration, and
/// any database whose marker is unreadable, are treated as [`IndexLayout::Legacy`]
/// — the conservative direction, since it selects the query form that works
/// against both layouts.
pub async fn read_index_layout(client: &deadpool_postgres::Client) -> IndexLayout {
    match client
        .query_opt("SELECT layout FROM search_index_layout LIMIT 1", &[])
        .await
    {
        Ok(Some(row)) if row.get::<_, String>(0) == "denormalized" => IndexLayout::Denormalized,
        Ok(_) => IndexLayout::Legacy,
        Err(e) => {
            tracing::warn!(
                "Could not read search_index layout marker, assuming legacy: {}",
                e
            );
            IndexLayout::Legacy
        }
    }
}

/// v16 -> v17: Add the provider-side Bulk Submit store (#772) - the
/// submissions the Bulk Import workspace sends, previously misfiled in the
/// per-user user_settings document. One opaque JSONB document per
/// (tenant, submission), whole-document writes under a monotonic version.
async fn migrate_v16_to_v17(client: &deadpool_postgres::Client) -> StorageResult<()> {
    client
        .execute(
            "CREATE TABLE IF NOT EXISTS bulk_provider_submissions (
                tenant_id  TEXT NOT NULL,
                id         TEXT NOT NULL,
                data       JSONB NOT NULL,
                version    BIGINT NOT NULL DEFAULT 1,
                updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                PRIMARY KEY (tenant_id, id)
            )",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Migration v16->v17 failed: {}", e)))?;
    Ok(())
}

/// v17 -> v18: denormalize the pagination sort key onto `search_index`.
///
/// Every search ends `ORDER BY last_updated DESC, id ASC LIMIT n`, and that key
/// lived only on `resources`. For a filter that matches many rows the planner
/// therefore had to join every match before it could sort: measured on the
/// benchmark dataset, `Encounter?date=gt2010-01-01` joined 42,927 whole
/// resources (214,635 buffers, ~1.7 GB) to return 21 — 3,517 ms, of which the
/// index scan was 228 ms.
///
/// Extended statistics fixed the equivalent problem for token search in v15, but
/// they cannot fix this one: `value_date` selectivity is conditional on
/// `param_name`, and a range predicate is not expressible as an MCV entry. So
/// this removes the planner from the critical path instead of trying to inform
/// it — with the sort key on the index row, the top-n is resolved before
/// `resources` is touched at all.
///
/// Only the write path can populate the column, so an existing table is left
/// alone and marked `legacy`: it keeps the v16 query form and behaves exactly as
/// before. A fresh database is marked `denormalized`. (Promoting a populated
/// database, by re-extracting under `$reindex` and flipping the marker, is not
/// implemented here.)
async fn migrate_v17_to_v18(client: &deadpool_postgres::Client) -> StorageResult<()> {
    client
        .execute(
            "ALTER TABLE search_index ADD COLUMN IF NOT EXISTS last_updated TIMESTAMPTZ",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Migration v17->v18 failed: {}", e)))?;

    client
        .execute(
            "CREATE TABLE IF NOT EXISTS search_index_layout (layout TEXT NOT NULL)",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Migration v17->v18 failed: {}", e)))?;

    // A fresh database runs every migration in sequence against an empty table,
    // so emptiness here is exactly "no row predates the column".
    let populated = client
        .query_one("SELECT EXISTS (SELECT 1 FROM search_index LIMIT 1)", &[])
        .await
        .map_err(|e| pg_error(format!("Migration v17->v18 failed: {}", e)))?
        .get::<_, bool>(0);

    let layout = if populated { "legacy" } else { "denormalized" };

    client
        .execute("DELETE FROM search_index_layout", &[])
        .await
        .map_err(|e| pg_error(format!("Migration v17->v18 failed: {}", e)))?;
    client
        .execute(
            "INSERT INTO search_index_layout (layout) VALUES ($1)",
            &[&layout],
        )
        .await
        .map_err(|e| pg_error(format!("Migration v17->v18 failed: {}", e)))?;

    if populated {
        tracing::info!(
            "search_index predates v18; keeping the v16 search form. Existing \
             deployments are unaffected and see no change in behaviour."
        );
        return Ok(());
    }

    // Carry the sort key in the index payload so the top-n is index-only. These
    // rebuild instantly here — the table is empty by definition of this branch.
    let index_stmts = [
        "DROP INDEX IF EXISTS idx_search_date",
        "CREATE INDEX IF NOT EXISTS idx_search_date
         ON search_index (tenant_id, resource_type, param_name, value_date)
         INCLUDE (resource_id, last_updated)
         WHERE value_date IS NOT NULL",
        "DROP INDEX IF EXISTS idx_search_token_code",
        "CREATE INDEX IF NOT EXISTS idx_search_token_code
         ON search_index (tenant_id, resource_type, param_name, value_token_code, value_token_system)
         INCLUDE (resource_id, last_updated)
         WHERE value_token_code IS NOT NULL",
        "DROP INDEX IF EXISTS idx_search_quantity",
        "CREATE INDEX IF NOT EXISTS idx_search_quantity
         ON search_index (tenant_id, resource_type, param_name, value_quantity_value, value_quantity_unit)
         INCLUDE (resource_id, last_updated)",
        // The denormalized composite indexes (#279) carry the key too, so a
        // composite page is resolved the same way.
        "DROP INDEX IF EXISTS idx_search_composite_token_quantity",
        "CREATE INDEX IF NOT EXISTS idx_search_composite_token_quantity ON search_index
         (tenant_id, resource_type, param_name, value_token_code, value_quantity_value)
         INCLUDE (resource_id, last_updated)
         WHERE composite_group IS NOT NULL",
        "DROP INDEX IF EXISTS idx_search_composite_token_token",
        "CREATE INDEX IF NOT EXISTS idx_search_composite_token_token ON search_index
         (tenant_id, resource_type, param_name, value_token_code, value_token_code_2)
         INCLUDE (resource_id, last_updated)
         WHERE composite_group IS NOT NULL",
    ];

    for sql in index_stmts {
        client
            .execute(sql, &[])
            .await
            .map_err(|e| pg_error(format!("Migration v17->v18 failed: {}", e)))?;
    }

    Ok(())
}

/// v22 -> v23: stop paying for a surrogate key and a composite index nobody
/// asks about on rows that have no composite.
///
/// Search is now 1.6x off the best published server while import is 11.1x off,
/// so the remaining work is on the write path. Both changes here remove work
/// from every inserted row without changing what any query can find.
///
/// **`search_index.id BIGSERIAL PRIMARY KEY`.** Nothing reads it — no query in
/// the backend selects, filters, orders by, joins on, or returns it; rows are
/// addressed by (tenant_id, resource_type, resource_id), which is what the FK
/// cascade used too (the FK itself is gone as of v24). `ROW_COLUMNS` in the writer never mentions it. It is a surrogate
/// key that exists because the table was written with one by habit, and on run
/// 33013229956 its index was **963 MB with 0 scans** — as it was in every run
/// today. Each inserted row pays a sequence `nextval()`, a btree insert into
/// that 963 MB index, and 8 bytes of heap, roughly 60M times over an import.
/// Dropping the column drops all three. The table is left without a primary
/// key, which is correct here: the write path deletes a resource's rows and
/// reinserts them, so there is no uniqueness to enforce, and no logical
/// replication depends on a replica identity.
///
/// **`idx_search_composite` becomes partial.** It is
/// (tenant_id, resource_type, resource_id, param_name, composite_group) with no
/// predicate, so all ~60M rows are indexed and every insert pays into 3796 MB —
/// but `composite_group` is NULL for every row that is not part of a composite.
/// `build_composite_condition` emits `composite_group IS NOT NULL` literally
/// (query_builder.rs, asserted in its tests), so the planner can prove the
/// partial index usable for exactly the queries that want it. Non-composite
/// rows stop paying for it entirely.
///
/// Anything still probing this index *without* constraining `composite_group`
/// falls back to `idx_search_resource` (tenant_id, resource_type, resource_id),
/// a column prefix of it that v15 documents as the hottest index in the schema
/// — 289,929 scans on that run. So the fallback is an index scan, not a seq
/// scan.
///
/// Deliberately NOT dropped: `idx_search_composite_token_token`, 1571 MB at 0
/// scans in every run today. It is already partial on `composite_group`, and it
/// serves token-token composites that this benchmark never issues but real
/// callers do. Same rule as `idx_search_string` in v19 — zero scans here means
/// the benchmark misses the shape, not that nobody needs it.
async fn migrate_v22_to_v23(client: &deadpool_postgres::Client) -> StorageResult<()> {
    let stmts = [
        // Drops the PRIMARY KEY constraint, its 963 MB index, and the sequence
        // with it.
        "ALTER TABLE search_index DROP COLUMN IF EXISTS id",
        "DROP INDEX IF EXISTS idx_search_composite",
        "CREATE INDEX IF NOT EXISTS idx_search_composite
         ON search_index (tenant_id, resource_type, resource_id, param_name, composite_group)
         WHERE composite_group IS NOT NULL",
    ];

    for sql in stmts {
        client
            .execute(sql, &[])
            .await
            .map_err(|e| pg_error(format!("Migration v22->v23 failed: {}", e)))?;
    }

    Ok(())
}

/// v24 -> v25: give `idx_search_token` the payload and the sort key that every
/// other token index already has, and make the folded-string pattern index
/// reachable.
///
/// ## The `system|code` token form is 22% of all Postgres execution in search
///
/// Run 33029355759, per-shape client latency (`search-points.json`, n=9707 each):
///
/// ```text
/// shape                        total     p50    p90     p99      max
/// token Encounter class        426.7s   10.9   75.4   461.8   3600.8
/// token Encounter status       104.6s    7.7   24.2    41.5     80.7
/// ```
///
/// `class` is 11.9% of the whole suite's latency against a 4.2% fair share, and
/// its distribution is not a shifted copy of `status`'s — it is bimodal.
/// **9.43% of `class` requests exceed 100 ms; 0.30% of `status` requests exceed
/// 50 ms and none exceeds 100.** 9.43% is 1/10.6, and `class` has 11 values in
/// `k6/searchConfig.js`: exactly one value is pathological, uniformly across the
/// whole two-minute window (the per-10s buckets are flat, so this is not a plan
/// flip part-way through the run).
///
/// The two parameters live in the same table, with the same slice shape and the
/// same index family. The only difference between them is the values the
/// benchmark sends:
///
/// ```text
/// status: finished | in-progress | planned | arrived | cancelled | ...  (all bare codes)
/// class:  AMB | EMER | ... | http://terminology.hl7.org/CodeSystem/v3-ActCode|AMB
///                          | http://terminology.hl7.org/CodeSystem/v3-ActCode|EMER
///                          | missing|class-code
/// ```
///
/// `status` has no system-qualified value. `class` has three, and one of them —
/// `v3-ActCode|AMB` — matches roughly two thirds of all Encounters.
///
/// A `system|code` value builds `value_token_system = $n AND value_token_code = $m`
/// (see `build_token_condition`), and that is the only predicate shape in the
/// benchmark strict in `value_token_system`, so it is the only one that can
/// reach this index. `pg_stat_statements` and `pg_stat_user_indexes` from the
/// same run agree on the consequence:
///
/// ```text
/// exec_s  calls   mean_ms   rows     (the top statement of the search suite)
///  314.5   6254    50.286   90027
///
/// index                          scans   tuples_read
/// idx_search_token                4321    58,376,095   -> 13,510 tuples per scan
/// idx_search_token_code          33325       332,061   ->     10 tuples per scan
/// idx_search_token_code_recent   12175     4,055,875   ->    333 tuples per scan
/// ```
///
/// 6254 calls is the expected count of every `system|code` request in the run
/// (`category` 2157 + `code` 1494 + `class` 2647 = 6298; pg_stat_statements
/// normalises the inlined `param_name` literal, so all three share one entry).
/// 4321 scans is the subset of those that reached this index, and 58.4M tuples
/// over 4321 scans reconciles to within 2% as `class|AMB` (~40k rows) +
/// `class|EMER` + the two `code|<loinc>` values, with `class|AMB` alone
/// contributing ~35M.
///
/// ## Why it costs ~330 ms
///
/// `idx_search_token` is `(tenant_id, resource_type, param_name,
/// value_token_system, value_token_code)` with **no payload and no sort key** —
/// the one token index v20 never rebuilt. So the fast path's
///
/// ```sql
/// SELECT DISTINCT resource_id, last_updated FROM search_index
/// WHERE ... AND (value_token_system = $3 AND value_token_code = $4)
/// ORDER BY last_updated DESC, resource_id ASC LIMIT 22
/// ```
///
/// cannot be index-only: `resource_id` and `last_updated` are not in the index,
/// so every matching row costs a heap fetch into a 6 GB heap, and the whole
/// match set must be sorted before the LIMIT can take 22. For `class|AMB` that
/// is ~40,000 random heap fetches and a 40,000-row sort to return 22 rows.
///
/// The planner chooses it because it believes the conjunction is selective:
/// `value_token_system` and `value_token_code` are estimated independently, and
/// a code all but determines its system, so `sel(code='AMB') *
/// sel(system='…v3-ActCode')` under-estimates by orders of magnitude, after
/// which a 40,000-row scan is costed as a handful of rows. The same arithmetic
/// explains why `Observation?category=<system>|laboratory` is *fast*: its slice
/// is 689,080 rows rather than 61,751, the same under-estimate still lands above
/// the crossover, and the planner picks `idx_search_token_code_recent` instead.
///
/// ## The fix, and why it does not depend on the planner
///
/// Add `last_updated DESC, resource_id ASC` as **key** columns — not `INCLUDE`,
/// which is payload and cannot satisfy an ORDER BY (v20). Every column ahead of
/// them is bound by equality in this predicate, so the remaining key order is
/// exactly the order the fast path asks for: the scan becomes index-only,
/// `DISTINCT` becomes a streaming `Unique`, and the LIMIT stops it at 22
/// however many rows the value actually matches. `class|AMB` goes from ~40,000
/// index tuples + ~40,000 heap fetches + a 40,000-row sort to ~22 index tuples
/// and no heap fetch.
///
/// This is deliberately *not* a statistics fix. An extended statistic on
/// (value_token_system, value_token_code) would correct the estimate and let the
/// planner move to `idx_search_token_code`, but it would leave the cliff in
/// place for every value whose estimate is still wrong. Making the index the
/// planner already prefers cheap removes the cliff instead of steering around
/// it.
///
/// **Write-side cost.** The row set is unchanged — the index stays partial on
/// `value_token_system IS NOT NULL`, ~1.6M of the 39.5M index rows (157 MB at
/// ~92 bytes per entry). Import already pays one insert per such row; what
/// changes is the entry width, +8 bytes for `last_updated` and ~40 for
/// `resource_id`, so ~157 MB -> ~240 MB. That is +83 MB against 20 GB of
/// indexes and no new index insert for the other ~37.9M rows. For scale, v22
/// re-added 5.6 GB.
///
/// ## Second change: the folded-string pattern index was unreachable
///
/// From the same run:
///
/// ```text
/// idx_search_string_folded          38694 scans   142,058,567 tuples   372 MB
/// idx_search_string_folded_pattern      0 scans             0 tuples    25 MB
/// ```
///
/// 3,671 tuples read per scan, and the statement they belong to is the second
/// most expensive in the suite (199.7 s over 29,121 calls, 14% of search
/// execution). String search matches
/// `COALESCE(value_string_folded, lower(value_string)) LIKE 'x%'`, and only
/// `idx_search_string_folded_pattern` can serve that as a range — the other
/// index is keyed on the bare column, so it can supply the
/// `(tenant_id, resource_type, param_name)` prefix and nothing more, then filter
/// the whole slice.
///
/// The pattern index went unused because it is partial on
/// `WHERE value_string IS NOT NULL` and nothing in the query implied that
/// predicate — the exact hazard v23's docstring flags as the reason *not* to put
/// a predicate on `idx_search_string_folded`. `build_string_condition` now emits
/// `value_string IS NOT NULL AND …` explicitly, which is sound because the
/// writer only ever sets `value_string_folded` alongside `value_string`
/// (`writer.rs`), so the added conjunct excludes no row the COALESCE could have
/// matched. `INCLUDE (resource_id, last_updated)` keeps the fast path's scan
/// index-only once it can seek.
///
/// `idx_search_string_folded` is **kept**: if the planner declines the pattern
/// index this change is a no-op rather than a collapse, and it is the only index
/// that can serve an ORDER BY on a string parameter. The wider payload is paid
/// on ~250k rows — the size of the partial set, inferred from the 25 MB
/// footprint — i.e. tens of megabytes.
async fn migrate_v24_to_v25(client: &deadpool_postgres::Client) -> StorageResult<()> {
    let index_stmts = [
        "DROP INDEX IF EXISTS idx_search_token",
        "CREATE INDEX IF NOT EXISTS idx_search_token
         ON search_index (tenant_id, resource_type, param_name, value_token_system,
                          value_token_code, last_updated DESC, resource_id ASC)
         WHERE value_token_system IS NOT NULL",
        "DROP INDEX IF EXISTS idx_search_string_folded_pattern",
        "CREATE INDEX IF NOT EXISTS idx_search_string_folded_pattern
         ON search_index (tenant_id, resource_type, param_name,
                          (COALESCE(value_string_folded, lower(value_string))) text_pattern_ops)
         INCLUDE (resource_id, last_updated)
         WHERE value_string IS NOT NULL",
    ];

    for sql in index_stmts {
        client
            .execute(sql, &[])
            .await
            .map_err(|e| pg_error(format!("Migration v24->v25 failed: {}", e)))?;
    }

    Ok(())
}

/// v25 -> v26: stop storing the text `resource_fts` only ever indexed.
///
/// `resource_fts` held four columns for two questions. `narrative_text` and
/// `full_content` carried the raw strings — the latter being every string value
/// in the resource, concatenated — and a `BEFORE INSERT` trigger derived
/// `narrative_tsvector` and `content_tsvector` from them. Only the two vectors
/// are ever read: `_text` and `_content` compile to
/// `narrative_tsvector @@ plainto_tsquery(...)` and `content_tsvector @@ ...`,
/// and nothing anywhere selects, filters or returns the text columns.
///
/// So every write stored the resource's text a second time — heap, TOAST
/// compression and WAL for it — purely to hand it to a trigger in the same
/// statement. `pg_stat_statements` for the crud suite of run 33029355759 puts
/// that insert at 793 s over 254,970 calls (2.8 ms mean), 11.5% of the suite's
/// entire Postgres time, second only to the search index inserts themselves.
///
/// The writer now computes both vectors inline —
/// `to_tsvector('english', $4)` — and binds nothing to the text columns. The
/// tokenising work is unchanged, and so is everything `_text` and `_content`
/// can find; what goes away is storing the input to it.
///
/// The trigger has to go with it, not merely become redundant: it assigns
/// `to_tsvector('english', COALESCE(NEW.full_content, ''))`, so left in place
/// against an unbound `full_content` it would overwrite the supplied vector
/// with the tsvector of an empty string and silently empty out `_content`
/// search.
///
/// The columns themselves are deliberately left in the table, on the same
/// reasoning as `param_url` in v23: `DROP COLUMN` runs against real databases
/// and cannot be undone, and unbound they cost one bit each in the null bitmap.
/// Rows written before this keep their text; nothing reads it either way.
async fn migrate_v25_to_v26(client: &deadpool_postgres::Client) -> StorageResult<()> {
    client
        .execute(
            "DROP TRIGGER IF EXISTS trg_update_fts_vectors ON resource_fts",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Migration v25->v26 failed: {}", e)))?;
    let _ = client
        .execute("DROP FUNCTION IF EXISTS update_fts_vectors()", &[])
        .await;

    Ok(())
}

/// v26 -> v27: stop indexing rows the index in question can never answer for.
///
/// `search_index` is one wide table holding every parameter of every resource
/// type, and the write path is where the whole benchmark lives: 79% of the
/// import suite's Postgres time and 63% of crud's is `INSERT INTO search_index`
/// (run 33029355759). That cost is per row, not per statement — the 13 batch
/// widths in that capture range from 12 to 128 rows per call and all land
/// between 130 and 210 µs per row — and `pg_stat_database` says where it goes:
/// 1.55 billion buffer hits for 39.5M inserted rows, **~39 buffer accesses per
/// row**, which is a heap insert plus roughly five btree descents. The lever is
/// therefore the *number of index insertions per row*, and the three indexes
/// below take one from rows they can never be read for.
///
/// ## Why not `PARTITION BY LIST (resource_type)`
///
/// Considered and rejected. It would remove no index insertion at all: a row
/// still enters the same number of indexes, each merely one or two levels
/// shallower, and the upper levels are the pages that are always cached. It also
/// does not hold up on its own premise —
/// `build_contained_condition` filters `contained_type`, not `resource_type`,
/// and the `:identifier` chain's inner `EXISTS` binds only `tenant_id` and
/// `param_name` — so those shapes would fan out to every partition. The main
/// path binds `resource_type = $2`, which prunes at execution time but still
/// takes a lock on every partition of the cached plan; ~150 R4 types times the
/// ~20 indexes here is ~3,000 relations per statement against a default
/// `max_locks_per_transaction` of 64. And converting a populated table is a
/// rewrite: 6 GB of heap plus 20 GB of index rebuilt inside
/// `initialize_schema`'s advisory lock, at startup, with every instance sharing
/// the database blocked behind it. Partial indexes get the same "one query
/// never sees the other population's rows" effect with no rewrite, no lock, and
/// no policy for resource types that appear at runtime.
///
/// ## 1. `idx_search_string_folded` becomes partial
///
/// It and `idx_search_resource` were the only two indexes on `search_index`
/// with no predicate, so all ~32M rows insert into it — while its
/// `text_pattern_ops` sibling, `idx_search_string_folded_pattern`, is partial on
/// `value_string IS NOT NULL` and measured **25 MB**. That is the size of the
/// set that actually has a value; the rest is ~32M index entries for rows whose
/// `value_string_folded` is NULL, one insert each, so that a string search on
/// `Patient.name` can find the ~250k that are not.
///
/// The predicate is reachable because v25 already made it so: it changed
/// `build_string_condition` to emit `value_string IS NOT NULL AND …` explicitly
/// (for the pattern index's benefit), and every remaining site that touches the
/// folded column does the same or uses a strict operator on `value_string`
/// (`:exact` is `value_string = $n`). Composite rows are the one case where
/// `value_string` is set and `value_string_folded` is not — `IndexRow::from_composite`
/// deliberately skips the folded column — and they stay in the index under this
/// predicate, exactly as they are today.
///
/// ## 2. The two composite covering indexes get their family's predicate
///
/// `idx_search_composite_token_quantity` and `idx_search_composite_token_token`
/// are partial on `composite_group IS NOT NULL` alone, so **every** composite
/// row inserts into **both** — 1738 MB and 1596 MB — although each serves one
/// family. 19 of the 46 R4 composites are token+quantity and 20 are token+token;
/// no row is both, so one of the two inserts each composite row pays is for an
/// index that cannot match it.
///
/// Adding the family column's `IS NOT NULL` keeps each index reachable without
/// touching the query builder, because `build_composite_component` already emits
/// predicates that imply it. A quantity component is always
/// `value_quantity_value <op> $n` and `<op>` is strict, and `predtest.c` proves
/// `x IS NOT NULL` from any strict operator clause over `x`. A token component
/// in slot 2 is `value_token_code_2 = $n`, or `value_token_system_2 = $n` for
/// the `system|` form, so that index's predicate is the disjunction of the two —
/// an OR predicate is proven when the clause implies either arm. The
/// disjunction selects the same rows as `value_token_code_2 IS NOT NULL` would
/// (`CompositeRow::place` never sets the system without the code); it is written
/// as an OR only so the `system|` spelling keeps the index.
///
/// The composite families with no covering index of their own — token+date,
/// token+string, token+number — are unaffected: they are served by
/// `idx_search_token_code`, which is partial on `value_token_code IS NOT NULL`
/// and is deliberately *not* narrowed here, so it remains the catch-all for
/// every composite shape as well as every plain token shape.
///
/// ## 3. `idx_search_composite` is dropped
///
/// v23 made it partial on `composite_group IS NOT NULL` and recorded the reason
/// it could be: anything probing it without constraining `composite_group`
/// "falls back to `idx_search_resource` (tenant_id, resource_type,
/// resource_id), a column prefix of it". That fallback is the whole story. After
/// v23 the index holds only composite rows, and its key still leads
/// `(tenant_id, resource_type, resource_id, …)`, so the only predicate that can
/// seek it is one that seeks `idx_search_resource` too — which is smaller, has
/// no predicate to prove, and is already the hottest index in the schema.
/// `build_composite_condition` seeks on `param_name`, the *fourth* column here,
/// so the composite search this index is named for cannot use it either. It has
/// **0 scans in every run on record** and 945 MB, and every composite row pays
/// an insert into it.
///
/// ## 4. `search_index` stops being auto-analyzed on every 10% of growth
///
/// v15 set `value_token_code`'s statistics target to 4000 (v16 raised it there
/// from 2000) to fix the token misestimate in #281. `ANALYZE` samples
/// `300 × statistics_target` rows, so 1.2M — more than the table has *blocks*,
/// which makes every analyze of `search_index` a full read of it. At the default
/// `autovacuum_analyze_scale_factor = 0.1` that fires on every 10% of growth, so
/// an import that grows the table from empty to 32M rows triggers on the order
/// of a hundred of them, each one reading a table that is on average a third of
/// its final size — an amount of buffer traffic comparable to the import's whole
/// 10.9M-block `blks_read`, on a 4 CPU / 11 GB host, competing with the inserts
/// that are the point of the exercise.
///
/// 0.4 keeps automatic statistics maintenance and cuts that to a handful. It
/// cannot affect plan quality for the measured suites: the benchmark runs an
/// explicit `VACUUM (ANALYZE)` after the load and before any search, and crud
/// changes 0.4% of a 32M-row table, which is under the threshold either way. The
/// statistics target itself is deliberately left at 4000 — lowering it is a
/// planner change, not a physical-design one, and #281 is why it is high.
///
/// ## What this costs a real database
///
/// Three of the four statements below are `DROP INDEX` and one `ALTER TABLE …
/// SET`, all catalog-only. The cost is the three `CREATE INDEX`es, each a full
/// scan of the ~6 GB heap holding a `SHARE` lock, so writes to `search_index`
/// block for the duration — minutes on a 32M-row table, and it happens at
/// startup under `initialize_schema`'s advisory lock. That is a real outage
/// window and is stated here rather than hidden; it is also the reason the
/// partitioned layout was rejected, since that variant is the same outage with a
/// 26 GB rewrite inside it instead of three scans. `CREATE INDEX CONCURRENTLY`
/// is not used, for the reason v15 gives: a process death mid-build leaves an
/// INVALID index that a later `IF NOT EXISTS` skips forever.
///
/// A pre-v18 database is left completely alone. Every predicate above is stated
/// in terms of the denormalized composite layout — one row per composite
/// instance — and a legacy database stores one row per *component*, where
/// `build_composite_condition_legacy` reads the base value columns of rows that
/// these predicates would exclude. Such a database keeps the v26 index set and
/// behaves exactly as before.
async fn migrate_v26_to_v27(client: &deadpool_postgres::Client) -> StorageResult<()> {
    if read_index_layout(client).await != IndexLayout::Denormalized {
        tracing::info!(
            "search_index predates v18; keeping the v26 index set. Existing \
             deployments are unaffected and see no change in behaviour."
        );
        return Ok(());
    }

    let stmts = [
        // 1. Only rows that have a string value can answer a string search.
        //    v25 made `build_string_condition` emit `value_string IS NOT NULL`.
        "DROP INDEX IF EXISTS idx_search_string_folded",
        "CREATE INDEX IF NOT EXISTS idx_search_string_folded
         ON search_index (tenant_id, resource_type, param_name, value_string_folded)
         WHERE value_string IS NOT NULL",
        // 2. One composite row belongs to one family; it should insert into one
        //    family's index.
        "DROP INDEX IF EXISTS idx_search_composite_token_quantity",
        "CREATE INDEX IF NOT EXISTS idx_search_composite_token_quantity ON search_index
         (tenant_id, resource_type, param_name, value_token_code, value_quantity_value)
         INCLUDE (resource_id)
         WHERE composite_group IS NOT NULL AND value_quantity_value IS NOT NULL",
        "DROP INDEX IF EXISTS idx_search_composite_token_token",
        "CREATE INDEX IF NOT EXISTS idx_search_composite_token_token ON search_index
         (tenant_id, resource_type, param_name, value_token_code, value_token_code_2)
         INCLUDE (resource_id)
         WHERE composite_group IS NOT NULL
           AND (value_token_code_2 IS NOT NULL OR value_token_system_2 IS NOT NULL)",
        // 3. Superseded by its own column prefix, `idx_search_resource`.
        "DROP INDEX IF EXISTS idx_search_composite",
        // 4. A full-table ANALYZE per 10% of growth is not statistics
        //    maintenance, it is a second workload.
        "ALTER TABLE search_index SET (autovacuum_analyze_scale_factor = 0.4)",
    ];

    for sql in stmts {
        client
            .execute(sql, &[])
            .await
            .map_err(|e| pg_error(format!("Migration v26->v27 failed: {}", e)))?;
    }

    Ok(())
}

/// v27 -> v28: give the composite covering indexes the fast path's sort key —
/// as KEY columns — and give them back the payload v27 took away.
///
/// ## The regression this repairs
///
/// Composite is the search suite's remaining outlier. On run 33086933938
/// `pg_stat_statements` puts the two composite statements at 396.2 s / 22,190
/// calls (17.85 ms mean) and 116.4 s / 7,767 calls (14.99 ms) — a mean ~3x the
/// next shape and ~14x the reference shape. The two entries are the two
/// spellings `build_composite_component` emits for the token component:
/// `value_token_code = $n` for a bare code, and
/// `value_token_system = $n AND value_token_code = $m` for the `system|code`
/// form, which is why they are separate texts with a ~3:1 call split — exactly
/// the 21:6 bare:qualified split of the composite values in
/// `k6/searchConfig.js`.
///
/// Worse, `composite Observation combo-code-value-quantity` p99 went **88 ms ->
/// 114 ms** between runs 33029355759 (v26) and 33086933938 (v27), in absolute
/// terms, against an environment 1.58x friendlier. v27 is the only schema
/// change between them, and the cause is in its diff rather than its reasoning:
///
/// ```text
/// v18:  INCLUDE (resource_id, last_updated)   WHERE composite_group IS NOT NULL
/// v27:  INCLUDE (resource_id)                 WHERE composite_group IS NOT NULL
///                                               AND value_quantity_value IS NOT NULL
/// ```
///
/// v27's docstring argues only about the predicate; it never mentions the
/// payload. The `INCLUDE (resource_id)` text was copied from `create_indexes`
/// (the v1 shape) instead of from `migrate_v17_to_v18` (the shape actually in
/// the database), so `last_updated` was dropped silently. A single-parameter
/// composite search takes the v18 fast path —
/// `build_composite_condition` emits exactly one `id IN (SELECT resource_id
/// FROM search_index WHERE tenant_id = $1 AND resource_type = $2 AND …)`, which
/// `single_index_predicate` extracts (pinned by
/// `the_composite_fast_path_predicate_is_extractable`) — and that path runs
///
/// ```sql
/// SELECT DISTINCT resource_id, last_updated FROM search_index
/// WHERE tenant_id = $1 AND resource_type = $2 AND param_name = '…'
///   AND composite_group IS NOT NULL
///   AND (value_token_code = $3) AND (value_quantity_value > $4)
/// ORDER BY last_updated DESC, resource_id ASC LIMIT 21
/// ```
///
/// `last_updated` is in that target list. Without it in the index the scan
/// cannot be index-only, so every matching row costs a heap fetch into the
/// ~6 GB heap — and a composite parameter's rows are scattered across a 22.6M
/// row table, so that is close to one random page per row. That is the 88 ->
/// 114 ms.
///
/// **So round 2 was half wrong, and only half.** Its predicate argument holds
/// and is kept verbatim below: `build_composite_component` emits
/// `value_quantity_value <op> $n` for every quantity spelling it has —
/// including the three-part `value|unit` form, which only adds a conjunct — and
/// `<op>` is always strict, so `predtest.c` proves `value_quantity_value IS NOT
/// NULL`; the token+token predicate is the disjunction of the two slot-2
/// spellings, and an OR predicate is proven from either arm. Verified for
/// `combo-code-value-quantity` specifically: all seven of its benchmark values
/// are `code$<op><number>`, so all seven emit a strict quantity operator. The
/// payload change that rode along with it is what regressed, and it is undone
/// here.
///
/// ## The general fix: stop sorting the match set
///
/// Restoring `last_updated` to `INCLUDE` would undo the regression and leave
/// the shape where v26 had it — still 17.85 ms, because payload is not
/// ordering. This is trap 6 and v20's own finding: **`INCLUDE` columns are
/// payload, not key columns, and cannot satisfy an `ORDER BY`.** With the sort
/// key only in the payload the plan must read *every* matching index row and
/// sort it to find 21. `code-value-quantity=8302-2$gt170` (body height over
/// 170 cm) matches a large fraction of a code slice that is tens of thousands
/// of rows; the LIMIT buys nothing.
///
/// v21 settled how to fix that for an equality predicate: put the value ahead
/// of the sort key and you get both — the scan seeks straight to the one value,
/// and *within* that value the rows are already in `last_updated DESC,
/// resource_id ASC` order, so `DISTINCT` becomes a streaming `Unique` and the
/// `LIMIT` stops the scan whatever the value's selectivity. A composite
/// token+quantity search is an equality on the token component and a range on
/// the quantity component, so the token component leads the key and the
/// quantity column moves to the payload, where the scan filters it without
/// touching the heap — the identical trade v21 made for `value_token_system` on
/// `idx_search_token_code`, and the reason that column is proven to work as an
/// index-only filter here.
///
/// `value_token_system` joins it in the payload, which is what fixes the second
/// statement (7,767 calls): the `system|code` form adds
/// `value_token_system = $n`, and with the column in the index that stays
/// index-only instead of falling back to a heap fetch per candidate row.
///
/// token+token gets the same treatment with *both* equality columns ahead of
/// the sort key. The benchmark never issues that family — 20 of the 46 R4
/// composites are in it and real callers do — so this is not measured here; it
/// is the same defect (v27 dropped its `last_updated` too) and the same repair.
///
/// ## The trade, stated plainly
///
/// Keying on the token value instead of on `(value_token_code,
/// value_quantity_value)` gives up the ability to seek past rows the quantity
/// range excludes. A value that matches a *large* code slice but almost none of
/// its rows — `29463-7$lt5` (body weight under 5 kg) or `2339-0$gt140` — now
/// walks that code's slice index-only rather than seeking to an empty range.
/// That is bounded: a code slice here is tens of thousands of entries, an
/// index-only walk of which is milliseconds, and it is bounded *better* than
/// what it replaces, because the value-first index sorts its whole match set on
/// every broad value — which is the common case and the measured 17.85 ms. The
/// worst case of the new shape is cheaper than the typical case of the old one,
/// which is why this replaces the index rather than adding a second one
/// alongside it.
///
/// Keeping both was considered and rejected on that arithmetic plus the write
/// side. It would also not work as intended: `value_quantity_value`'s histogram
/// is pooled across every parameter and every code in the table, so the planner
/// estimates `> 100` identically for every composite value and would pick one
/// plan for all of them regardless. There is no per-code selectivity for it to
/// choose on. Plan sections AM-AQ measure both regimes so the next round has
/// the numbers rather than this argument.
///
/// ## Write-side cost
///
/// **No new index and no new index insert.** Both indexes keep exactly the row
/// set v27 gave them — the same partial predicates, unchanged — so the number
/// of btree insertions per imported row is identical. What changes is the width
/// of an entry in two indexes that between them hold roughly 2.3M of the 22.6M
/// index rows (`combo-code-value-quantity` alone is 1,149,190):
///
/// - token+quantity: `+last_updated` 8 bytes as a key column, `resource_id`
///   moves from payload to key at the same width, `+value_quantity_value` 8
///   bytes and `+value_token_system` ~16 bytes of payload. ~+32 bytes on an
///   entry of ~100, so that index grows by roughly a third — tens of megabytes
///   against a 20 GB index set.
/// - token+token: `+last_updated` 8 bytes, `+value_token_system_2` payload,
///   `value_token_code_2` promoted from key position 5 to the same key at the
///   same width.
///
/// Neither index deduplicates today (btree deduplication is disabled for any
/// index with `INCLUDE` columns), so no compression is lost either. For scale,
/// v25 accepted +83 MB for the same shape of change on the token index and v22
/// re-added 5.6 GB.
///
/// The migration cost on a real database is two `CREATE INDEX`es over the
/// partial row sets, holding a `SHARE` lock on `search_index` — writes block
/// for their duration, at startup, under `initialize_schema`'s advisory lock.
/// That is smaller than v27's three full-heap builds because both are partial
/// over a ~10% slice, but it is an outage window and is stated rather than
/// hidden. `CREATE INDEX CONCURRENTLY` is not used, for v15's reason: a process
/// death mid-build leaves an INVALID index that a later `IF NOT EXISTS` skips
/// forever.
///
/// A pre-v18 database is left alone, exactly as v27 leaves it: every predicate
/// here is stated in terms of the denormalized one-row-per-composite-instance
/// layout, and `build_composite_condition_legacy` reads columns of rows these
/// predicates exclude.
async fn migrate_v27_to_v28(client: &deadpool_postgres::Client) -> StorageResult<()> {
    if read_index_layout(client).await != IndexLayout::Denormalized {
        tracing::info!(
            "search_index predates v18; keeping the v27 index set. The composite \
             fast path does not run against a legacy layout."
        );
        return Ok(());
    }

    let stmts = [
        // Equality on the token component leads; the fast path's sort key
        // follows as KEY columns so the scan terminates at the LIMIT; the range
        // column and the system column are payload the same scan filters on.
        "DROP INDEX IF EXISTS idx_search_composite_token_quantity",
        "CREATE INDEX IF NOT EXISTS idx_search_composite_token_quantity
         ON search_index (tenant_id, resource_type, param_name, value_token_code,
                          last_updated DESC, resource_id ASC)
         INCLUDE (value_quantity_value, value_token_system)
         WHERE composite_group IS NOT NULL AND value_quantity_value IS NOT NULL",
        // Both components are equalities here, so both lead the sort key.
        "DROP INDEX IF EXISTS idx_search_composite_token_token",
        "CREATE INDEX IF NOT EXISTS idx_search_composite_token_token
         ON search_index (tenant_id, resource_type, param_name, value_token_code,
                          value_token_code_2, last_updated DESC, resource_id ASC)
         INCLUDE (value_token_system, value_token_system_2)
         WHERE composite_group IS NOT NULL
           AND (value_token_code_2 IS NOT NULL OR value_token_system_2 IS NOT NULL)",
    ];

    for sql in stmts {
        client
            .execute(sql, &[])
            .await
            .map_err(|e| pg_error(format!("Migration v27->v28 failed: {}", e)))?;
    }

    Ok(())
}

/// v28 -> v29: four indexes on `search_index` that no predicate the query
/// builder emits can seek, and that a surviving index already covers.
///
/// After v27 the write path is still 85% of the import suite's Postgres time —
/// 2,603.6 s of 3,063.8 s over 22,565,546 rows, 0.115 ms per row (run
/// 33086933938). Batching is finished (1,679 rows per statement; statement
/// count fell 42,875,393 -> 56,610), and rows per resource already fell
/// 24.2 -> 13.9. What is left is arithmetic: rows x indexes-each-row-enters x
/// cost per btree insert. v27 attacked the middle factor with partial
/// predicates. This attacks it again, by removing indexes outright — and
/// unlike v27 it is a catalog-only migration, because every drop is proved
/// against a surviving index rather than replaced by a rebuilt one.
///
/// The standard used here is the one v19 and v23 set and v27 restated: a
/// zero-scan index in this benchmark means the benchmark misses that shape,
/// not that nobody needs it. So none of the four below is dropped for being
/// cold. Each is dropped because the SQL this backend emits **cannot seek
/// it**, and the (tenant_id, resource_type, param_name) slice it would still
/// be scanned for is served by another index over a superset of its rows.
///
/// ## Index entries per row, before and after
///
/// Derived from `IndexRow::from_extracted` / `from_composite` (which columns a
/// row of each kind populates) crossed with every surviving index predicate.
///
/// ```text
/// row kind                     v27  v28
/// reference, with display        4    2
/// reference, no display          3    2
/// string                         4    3
/// token, with display            4    3
/// token, no display              3    3
/// composite token+string         6    5
/// date / quantity / uri / number      unchanged
/// composite token+token / +quantity   unchanged
/// ```
///
/// Reference rows are the largest single class left. The two changes that
/// deflated the table between them — dropping the duplicated
/// `CodeableConcept.text` row and keeping code-less text tokens out of the
/// composite cross-product — cut token and composite rows by a factor of two
/// to four and left reference rows untouched, and `_id` / `_lastUpdated` went
/// to zero. On the last full census `Provenance | target` alone is 1,626,336
/// rows, 1,626 per resource, all of them reference rows that carry no display:
/// 3 index entries each today, 2 after this.
///
/// ## 1. `idx_search_reference` — subsumed by `idx_search_reference_pattern`
///
/// The two indexes are the same key columns
/// (tenant_id, resource_type, param_name, value_reference) over the same
/// partial predicate (`value_reference IS NOT NULL`). The *only* difference is
/// the operator class on the last column: default `text_ops` here,
/// `text_pattern_ops` on the pattern index.
///
/// `text_pattern_ops` carries `=` at BTEqualStrategyNumber — text equality is
/// `texteq`, which is byte equality for any deterministic collation and is
/// therefore shared by both families. So every equality this backend emits on
/// `value_reference` (`value_reference = $n`, the `IN (subquery)` of
/// `_revinclude`) seeks the pattern index
/// exactly as it seeks this one.
///
/// The converse does not hold, which is why the pattern index is the survivor:
/// `build_reference_condition` emits `value_reference LIKE $n || '/_history/%'`
/// (and the native chain builder, removed since in #1341, emitted
/// `value_reference LIKE 'Patient/%'`), and Postgres can only turn a prefix `LIKE` into index bounds (`~>=~` / `~<~`)
/// inside the `text_pattern_ops` family. Dropping the pattern index instead
/// would strand those; dropping this one strands nothing.
///
/// What is genuinely given up is the collation ordering, which only a
/// MIN/MAX-to-index transform could have used — `sort_expression` emits
/// `(SELECT MIN(value_reference) … WHERE si.resource_id = resources.id AND
/// si.param_name = '…')`. That transform is a plan we do not want: the
/// correlated `resource_id` is not a key column here, so taking the minimum in
/// value order means walking the parameter's whole slice per outer row, where
/// `idx_search_resource` (tenant_id, resource_type, resource_id) answers the
/// same subquery with a three-column equality seek. Nothing else compares
/// `value_reference` with an ordering operator: there is no `ORDER BY`, no
/// range predicate and no merge condition on it anywhere in the backend.
///
/// ## 2. `idx_search_reference_display` and 3. `idx_search_token_display`
///
/// Every predicate this backend emits on either display column is `ILIKE`:
/// `value_reference_display ILIKE $n || '%'` and `… ILIKE '%' || $n || '%'`
/// (`build_reference_condition`), `value_token_display ILIKE $n` for `:text`
/// and `:code-text` (`build_token_condition`). A btree in the default operator
/// class cannot serve `ILIKE` at all — `match_pattern_prefix` derives bounds
/// for a case-insensitive pattern only when the fixed prefix contains no
/// letter, and even then only into a `text_pattern_ops` family, which neither
/// of these indexes has. Two of the three call sites additionally build the
/// pattern as `$n || '%'`, an `OpExpr` rather than a `Const`, so no prefix can
/// be read off them at all. These indexes have never been seekable and cannot
/// become so without a code change.
///
/// That leaves them as scanners of their leading (tenant_id, resource_type,
/// param_name) slice with the `ILIKE` as a filter, and for that the writer
/// gives a strict superset to scan instead:
///
/// - `IndexValue::Reference` sets `value_reference` whenever it sets
///   `value_reference_display`, and `from_composite` sets the reference without
///   a display, so every row of the display index is a row of
///   `idx_search_reference_pattern`, which shares its first three key columns.
/// - `IndexValue::Token` sets `value_token_code` unconditionally
///   (`Some(code.clone())`) and `from_composite` never sets a display, so every
///   row of the token-display index is a row of `idx_search_token_code`
///   (partial on `value_token_code IS NOT NULL`), which shares its first three
///   key columns.
///
/// So the `:text` / `:code-text` and reference-display shapes keep an index
/// scan over the same parameter slice; what they lose is one candidate for it.
///
/// ## 4. `idx_search_string_folded` — a key column nothing reads
///
/// `value_string_folded` appears in exactly one place in the emitted SQL:
/// inside `FOLDED_STRING_EXPR`, `COALESCE(value_string_folded,
/// lower(value_string))`. There is no bare predicate on the column anywhere —
/// not in the query builder, the chain builder, the contained path or
/// `sort_value_column`, which maps `String` to `value_string`. An index keyed
/// on the bare column cannot match a predicate on that COALESCE (v15 says so
/// about the reverse direction), so its fourth key column is unreachable by
/// construction.
///
/// Its first three key columns and its v27 predicate (`value_string IS NOT
/// NULL`) are identical to `idx_search_string_folded_pattern`'s, and that index
/// is both the one the string predicate actually seeks — v25 made it reachable
/// by having `build_string_condition` emit the `value_string IS NOT NULL`
/// conjunct — and strictly better for the scan, since v25 gave it
/// `INCLUDE (resource_id, last_updated)` and the fast path needs exactly those
/// two columns. `:exact` is unaffected: it emits `value_string = $n` against
/// the bare column and is served by `idx_search_string`, which v19 kept for
/// that reason and this does not touch.
///
/// ## Read-side risk, and how it is bounded
///
/// The one shape that changes plan rather than merely losing a redundant
/// candidate is a `_sort` on a reference parameter, discussed above, where the
/// alternative is the better plan. Everything else keeps an index whose leading
/// columns and population are a superset. No query loses a seek; no query falls
/// back to a sequential scan of `search_index`.
///
/// `.github/scripts/pg-search-plans.sql` proves this on real data rather than
/// on this argument: section S drops each index inside a transaction and
/// re-EXPLAINs the shape it served, so a run shows the actual plan with and
/// without it, and rolls back.
///
/// ## What this costs a real database
///
/// Four `DROP INDEX`, no `CREATE INDEX`. This is the first index migration
/// here that builds nothing: it is catalog-only, so there is no `SHARE` lock
/// held for the minutes a 22M-row index build takes and no full heap scan. Each
/// `DROP INDEX` does take a brief `ACCESS EXCLUSIVE` lock on `search_index`,
/// which waits behind any query already scanning the table and blocks new ones
/// while it waits — but it runs at startup under `initialize_schema`'s advisory
/// lock, before this instance serves traffic, and completes in milliseconds
/// once it has the lock. The space the four indexes occupied is returned to the
/// filesystem immediately rather than left as bloat.
///
/// Unlike v27 this is applied to a legacy (pre-v18) `search_index` too. Every
/// argument above is about which operator classes and which columns the emitted
/// SQL can use, and `build_composite_condition_legacy` shares
/// `build_composite_component` with the denormalized form — its string
/// component is the same non-sargable `value_string ILIKE $n`, and it reads no
/// display column and no folded column. Nothing here depends on the row layout.
async fn migrate_v28_to_v29(client: &deadpool_postgres::Client) -> StorageResult<()> {
    let stmts = [
        // 1. Same key columns, same predicate, and `text_pattern_ops` carries
        //    `=`. The pattern index additionally serves the prefix `LIKE`s that
        //    this one never could.
        "DROP INDEX IF EXISTS idx_search_reference",
        // 2-3. `ILIKE` against a default-opclass btree is not sargable; the
        //    populations are strict subsets of indexes with identical leading
        //    columns.
        "DROP INDEX IF EXISTS idx_search_reference_display",
        "DROP INDEX IF EXISTS idx_search_token_display",
        // 4. Its fourth key column appears in no emitted predicate outside the
        //    COALESCE that only its `text_pattern_ops` sibling can match.
        "DROP INDEX IF EXISTS idx_search_string_folded",
    ];

    for sql in stmts {
        client
            .execute(sql, &[])
            .await
            .map_err(|e| pg_error(format!("Migration v28->v29 failed: {}", e)))?;
    }

    Ok(())
}

/// v29 -> v30: make one resource's full-text row unique, and stop charging a
/// foreign-key check for writing it.
///
/// `INSERT INTO resource_fts` was the second-largest statement in the crud
/// suite on run 33086933938 — 4,225.7 s of Postgres execution time over 385,650
/// calls, **10.96 ms to insert a single row** — and it was preceded on every
/// update by a `DELETE FROM resource_fts` costing another 227.3 s. Neither the
/// delete nor the constraint has to be there.
///
/// ## `idx_fts_lookup` becomes UNIQUE
///
/// The table had no key, so a rewrite had to clear the old row before inserting
/// the new one. With a unique key the write becomes
/// `INSERT … ON CONFLICT (tenant_id, resource_type, resource_id) DO UPDATE`,
/// which replaces the row in place: one statement and one round trip instead of
/// two, on all 192,825 updates a 5-minute crud run performs. Measured locally
/// against Postgres 18 over 20,000 update-shaped operations on a preloaded
/// table, delete-then-insert took 2,947 ms and the upsert 2,158 ms — 27% less.
///
/// The index already existed on exactly these three columns, so uniqueness adds
/// no maintenance: the same b-tree, the same size, plus a check the insert's own
/// descent already pays for. It also closes a real hole. `search_text` and
/// `search_content` (`search_impl.rs`) `INNER JOIN resources` to
/// `resource_fts`, so a duplicated row returned the same resource twice in a
/// `_text` / `_content` page; nothing prevented one, because nothing ever
/// asserted a resource has one full-text row.
///
/// Duplicates are therefore deleted first — a database that has any cannot get
/// the unique index built otherwise. `ctid` picks the survivor: it is the
/// physical row identity, so `a.ctid < b.ctid` keeps exactly one row per key
/// without needing a column to order by.
///
/// ## `fk_fts_resource` goes
///
/// The same trade `migrate_v23_to_v24` made for `search_index`, for the same
/// reason: Postgres enforces a FK with a per-row `AFTER INSERT` trigger that
/// runs `SELECT 1 FROM ONLY resources … FOR KEY SHARE`, so every full-text write
/// paid an extra index probe, a `FOR KEY SHARE` lock on the parent row, and the
/// WAL record that lock writes. Measured locally, dropping it took 20,000
/// update-shaped operations from 6.5 to 5.5 WAL records each.
///
/// What the constraint bought — a full-text row cannot outlive its resource —
/// is upheld by code, exactly as `search_index`'s is. `resources` rows are hard
/// deleted in precisely three places (`purge`, `purge_all`,
/// `purge_tenant_data`), and all three already delete this table's rows first;
/// the `ON DELETE CASCADE` never had anything left to cascade to. A new deletion
/// path that skipped it would leave stale rows, which is why those call sites
/// carry the obligation in a comment.
///
/// ## What this costs a real database
///
/// A `DELETE` of duplicate rows (normally none), then a `DROP INDEX` and a
/// `CREATE UNIQUE INDEX` over one row per resource — a fraction of the
/// `search_index` rebuilds v27 performs — and a catalog-only
/// `ALTER TABLE … DROP CONSTRAINT`. It runs at startup under
/// `initialize_schema`'s advisory lock.
///
/// Rows written before v28 keep the lexemes they were built with, including the
/// ids and references `collect_strings` no longer indexes. That is a superset of
/// what the new writer produces, so nothing that used to be findable stops being
/// findable without a rewrite; `$reindex` rebuilds them on the narrower rule.
async fn migrate_v29_to_v30(client: &deadpool_postgres::Client) -> StorageResult<()> {
    let stmts = [
        // 1. One row per resource, so the unique index can be built.
        "DELETE FROM resource_fts a
           USING resource_fts b
          WHERE a.ctid < b.ctid
            AND a.tenant_id = b.tenant_id
            AND a.resource_type = b.resource_type
            AND a.resource_id = b.resource_id",
        // 2. The upsert's conflict target.
        "DROP INDEX IF EXISTS idx_fts_lookup",
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_fts_lookup
         ON resource_fts (tenant_id, resource_type, resource_id)",
        // 3. A per-row trigger for a guarantee the deletion paths already give.
        "ALTER TABLE resource_fts DROP CONSTRAINT IF EXISTS fk_fts_resource",
    ];

    for sql in stmts {
        client
            .execute(sql, &[])
            .await
            .map_err(|e| pg_error(format!("Migration v29->v30 failed: {}", e)))?;
    }

    Ok(())
}

/// v30 -> v31: the token family is 62% of the index footprint and one of its
/// three indexes is 2,283 MB of redundancy.
///
/// ## The regime this is trying to change
///
/// Run 33128380492, the Postgres arm of the FHIR benchmark, on the shared
/// 11 GB / 4 CPU Docker host:
///
/// ```text
/// all_indexes = 12 GB     heap = 3682 MB     search_index = 18.2M live rows (22.8M inserted)
/// ```
///
/// A ~15.7 GB working set on an 11 GB host is served from disk, end to end. It
/// is also the write path's whole bill: import is 84% one statement
/// (`INSERT INTO search_index`, 2,396.9 s over 22,565,546 rows = 0.106 ms/row),
/// and that cost is `rows x indexes-each-row-enters x cost per btree insert`.
/// Nothing else on the list is close: the three token indexes are 7,474 MB of
/// the 11.9 GB, 62% of the whole set.
///
/// ```text
/// index                          scans   tuples_read    size    tuples/scan
/// idx_search_token               16,869      152,092   2283 MB          9.0
/// idx_search_token_code          33,947      361,913   2945 MB         10.7
/// idx_search_token_code_recent   20,246    6,644,050   2246 MB          328
/// ```
///
/// ## What each of the three uniquely serves
///
/// `build_token_condition` emits exactly four predicate shapes, and `:not`
/// wraps the whole sublink in `NOT (...)` (no index either way):
///
/// ```text
/// S1  value_token_code = $n                                bare code, and the `|code` form
/// S2  value_token_system = $n                              the `system|` form
/// S3  (value_token_system = $s AND value_token_code = $c)   the `system|code` form
/// S4  value_token_display ILIKE $n                         :text / :code-text (index dropped in v28)
/// ```
///
/// Traced to the LIVE definitions — v21's for `idx_search_token_code`, v22's
/// for `idx_search_token_code_recent`, v25's for `idx_search_token`, NOT the v1
/// shapes in `create_indexes`, which is the mistake that cost v27 a 26 ms
/// regression:
///
/// - **S1** implies `value_token_code IS NOT NULL`, so it reaches both
///   code-partial indexes and neither system-partial one.
/// - **S2** implies `value_token_system IS NOT NULL` and nothing else. It is
///   the *only* shape that can prove `idx_search_token`'s predicate, and the
///   only one that cannot prove the other two indexes' predicate — so today it
///   has exactly one candidate.
/// - **S3** implies both predicates, so all three are candidates.
///
/// **S3 does not need a system-first index.** `idx_search_token_code` is
/// `(tenant_id, resource_type, param_name, value_token_code, last_updated DESC,
/// resource_id ASC) INCLUDE (value_token_system)`, and v21 built that payload
/// for precisely this: the scan seeks the code, the remaining key columns are
/// the fast path's `ORDER BY` so `DISTINCT` is a streaming `Unique` and the
/// `LIMIT` stops it, and the system is filtered from the payload without
/// touching the heap. Measured on a 4M-row local replica, `system|code` for a
/// pair that occurs:
///
/// ```text
/// today (idx_search_token):        Index Only Scan, 6 buffers, 22 rows, Heap Fetches 0
/// after (idx_search_token_code):   Index Only Scan, 6 buffers, 22 rows, Heap Fetches 0
///                                  Filter: value_token_system = $n, Rows Removed: 21
/// ```
///
/// Identical work. So `idx_search_token` earns its 2,283 MB on S2 alone.
///
/// ## Except it never actually served S2 well
///
/// `idx_search_token` is
/// `(tenant_id, resource_type, param_name, value_token_system, value_token_code,
/// last_updated DESC, resource_id ASC)`. v25 added the last two as KEY columns
/// and argued — correctly, for S3 — that "every column ahead of them is bound
/// by equality in this predicate". For **S2** that is false: `value_token_code`
/// sits at key position 5 and S2 does not bind it, so the sort key is not
/// reachable and the scan cannot be ordered. Measured, same replica, a `system|`
/// matching 66,667 rows:
///
/// ```text
/// Limit -> Sort (top-N heapsort) -> Index Only Scan using idx_search_token
///          rows=66667 scanned to return 22, 1074 buffers, 45.8 ms
/// ```
///
/// The whole match set is read and sorted. That is the exact pathology v25 was
/// written to remove, still present in the one shape this index exists for.
///
/// ## 1. `idx_search_token` is replaced by a seek-only index
///
/// ```text
/// idx_search_token_system (tenant_id, resource_type, param_name, value_token_system)
///                          WHERE value_token_system IS NOT NULL
/// ```
///
/// Same leading columns, same predicate, same rows — S2 keeps an exact seek on
/// the system. What goes is the payload and the sort key S2 could never use,
/// and dropping them is what makes the index small: with no `INCLUDE` column
/// and no `resource_id` in the key, every row of a
/// (tenant, type, param, system) group is a *duplicate key*, so btree
/// deduplication collapses the group to one key plus a posting list of 6-byte
/// TIDs. (`INCLUDE` disables deduplication outright, which is why the v21/v22
/// shapes get none of this.)
///
/// Measured on the replica — 4M token rows, 3.1M with a system (the 77.5% ratio
/// the real `idx_search_token`:`idx_search_token_code` size ratio implies),
/// realistic system URLs averaging 31 bytes, 36-char UUID `resource_id`. The
/// replica reproduces the three real indexes' relative geometry to within 5%
/// (real T1/T3 1.016 vs 1.021, real T2/T3 1.311 vs 1.252), so its ratios carry:
///
/// ```text
/// idx_search_token          (v25 shape)                445 MB
/// idx_search_token_system   (this)                      22 MB   = 4.9%
/// idx_search_token minus only value_token_code         416 MB   = 93.5%  (rejected, below)
/// ```
///
/// 2,283 MB x 4.9% = **~113 MB, a ~2,170 MB reduction**, 18% of the whole index
/// set. Deduplication degrades gracefully rather than cliff-edging: forced to
/// 1,000,420 distinct key groups over 3.1M rows — 3.1 rows per group, an absurd
/// worst case for a code system URI — the same index is 119 MB, still 27% of
/// what it replaces. Real terminology has a handful of systems per parameter.
///
/// **Narrowing instead of replacing was measured and rejected.** Removing only
/// `value_token_code` from the key (so S3 stops preferring this index but S2
/// keeps its streaming scan) is 416 MB against 445 — a 6.5% saving, because the
/// entry is dominated by the leading TEXT triple, the system URI and the 37-byte
/// `resource_id`, not by the code.
///
/// ## 2. The `system|` form gains the recent-first index as a second regime
///
/// A seek-only index means S2 heap-fetches every matching row and sorts them.
/// For a *selective* system that is the right plan and better than today
/// (measured: 300 matching rows, 15 buffers vs today's 25). For a *broad* one it
/// is not: the same 66,667-row query costs 60,064 buffers because every match is
/// a random heap fetch.
///
/// `build_token_condition` therefore now emits `value_token_code IS NOT NULL`
/// alongside the system equality for the `system|` form. That is the same device
/// v25 used to make `idx_search_string_folded_pattern` reachable, and it makes
/// `idx_search_token_code_recent` — `(tenant_id, resource_type, param_name,
/// last_updated DESC, resource_id ASC) INCLUDE (value_token_code)`, partial on
/// `value_token_code IS NOT NULL` — a legal candidate for S2. That index scans
/// the parameter slice already in the fast path's order, so the `LIMIT` stops it
/// at 22 matches whatever the system's selectivity:
///
/// ```text
/// broad system| (66,667 matches)   today: 1074 buffers / 45.8 ms   after: 26 buffers / 0.14 ms
/// rare  system| (300 matches)      today:   25 buffers            after: 15 buffers
/// ```
///
/// Both regimes are covered and the planner chooses: seek the system when it is
/// selective, stream recent-first when it is not — the division v20 and v22
/// established for date, quantity and token-code.
///
/// **Soundness of the added conjunct.** It excludes a row only if some row has
/// `value_token_system` set and `value_token_code` NULL. No such row can exist.
/// `IndexValue::Token` declares `code: String`, not `Option<String>`, and both
/// writer paths set the column unconditionally from it —
/// `IndexRow::from_extracted` (`row.value_token_code = Some(code.clone())`,
/// beside `row.value_token_system = system.clone()`) and `CompositeRow::place`
/// for both slots. An empty code is still a non-NULL empty string. The type
/// makes this true of every row any release of this backend has ever written,
/// which is why no data check accompanies the change.
///
/// ## The worst case, stated
///
/// After this, S3 is served by `idx_search_token_code`, which seeks the *code*
/// and filters the system. When the requested pair does not co-occur — a code
/// that is common under a different system than the one asked for — the scan
/// walks that code's whole slice instead of seeking to an empty range. Measured
/// on the replica for a 66,666-row code slice with no matching system: 999
/// buffers, 12.9 ms, index-only, no heap fetch. It is bounded by one code slice
/// and it costs no random I/O. That is the price of the 2,170 MB, and it is paid
/// only by a system/code combination that returns (nearly) nothing.
///
/// ## Write side
///
/// Every row that pays an insert today still pays one — the replacement is
/// partial on the same predicate — but it is a much cheaper insert, into an
/// index 20x smaller whose pages are posting lists rather than one entry per
/// row. A/B on the replica, 500,000 rows inserted (387,500 with a system) into a
/// table carrying only the old index and then only the new one:
///
/// ```text
/// v25 idx_search_token       535 MB WAL   5,245 ms
/// idx_search_token_system    390 MB WAL   3,834 ms      -27% both
/// ```
///
/// Both figures include the heap's own WAL and time, identical in both arms, so
/// the index's share of the saving is larger than 27%.
///
///
/// ## Entry width — measured, and deliberately NOT done here
///
/// The other half of the 12 GB is not redundancy, it is repetition. Every entry
/// in every index on `search_index` repeats the leading TEXT triple
/// `(tenant_id, resource_type, param_name)` — ~29 bytes for `default` /
/// `Observation` / `category` — and most of them carry `resource_id` as a
/// 36-char UUID **string**, 37 bytes, either in the key or in the payload. Both
/// were measured on the same replica rather than estimated:
///
/// ```text
/// idx_search_token_code with a TEXT resource_id           547 MB
///   … with a BIGINT surrogate instead                     423 MB   -22.7%
/// idx_search_token_code_recent with a TEXT resource_id    436 MB
///   … with a BIGINT surrogate instead                     304 MB   -30.3%
/// idx_search_token_code with a TEXT value_token_system    547 MB
///   … with a SMALLINT system id in the payload            431 MB   -21.2%
/// ```
///
/// After this migration the indexes carrying `resource_id` total ~8,503 MB
/// (`token_code` 2945 + `token_code_recent` 2246 + `string_folded_pattern` 495
/// + `quantity_recent` 482 + `resource` 473 + `date_recent` 452 + `quantity` 432
/// + `date` 386 + `composite_token_quantity` 357 + `composite_token_token` 235).
/// At the measured ~25% that surrogate is worth **~2.1 GB of index** plus ~530 MB
/// of heap (18.2M rows x 29 bytes) — the single largest remaining lever, larger
/// than this migration. Interning `value_token_system` is worth ~740 MB (~21% of
/// the ~3,537 MB that carry it) over a much smaller blast radius.
///
/// Neither is done here, and the reason is scope rather than doubt. A
/// `resource_id` surrogate has to be threaded through the writer (which must
/// learn each resource's surrogate before it can insert its index rows), every
/// `id IN (SELECT resource_id FROM search_index …)` sublink in the query builder
/// and the chain builder, the #279 fast path's
/// `SELECT DISTINCT resource_id, last_updated`, the `sort_expression`
/// subqueries that correlate `si.resource_id = resources.id`, the correlated
/// `EXISTS` in `build_reference_identifier_condition`, `delete_search_index`,
/// and the three purge paths — and a call site missed there returns silently
/// wrong results rather than an error. On an existing database it is also a full
/// rewrite of a 22M-row table with every index rebuilt behind it, which is a
/// different class of migration from the two catalog statements below. It is
/// written down here with its arithmetic so the next round can cost it honestly
/// instead of re-deriving it.
/// ## What this costs a real database
///
/// One `DROP INDEX` (catalog-only, returning 2,283 MB to the filesystem
/// immediately) and one `CREATE INDEX` over the `value_token_system IS NOT NULL`
/// slice. The build takes a `SHARE` lock on `search_index`, so writes block for
/// its duration — but it is the smallest index build in the chain's history by
/// an order of magnitude, and it runs at startup under `initialize_schema`'s
/// advisory lock, before the instance serves traffic. `CREATE INDEX
/// CONCURRENTLY` is not used, for the reason v15 gives: a process death
/// mid-build leaves an INVALID index that a later `IF NOT EXISTS` skips forever.
///
/// Unlike v27 and v28 this is applied to a legacy (pre-v18) `search_index` too.
/// All three token indexes were created or rebuilt by ungated migrations (v19,
/// v20, v21, v22, v25), so both layouts hold the identical token family, and the
/// writer invariant the new conjunct rests on is a property of `IndexValue`
/// rather than of the row layout.
async fn migrate_v30_to_v31(client: &deadpool_postgres::Client) -> StorageResult<()> {
    let stmts = [
        // Its only unique shape is `system|`, and it never gave that shape the
        // sort key: `value_token_code` sits between the system and
        // `last_updated`, so the fast path sorted the whole match set anyway.
        "DROP INDEX IF EXISTS idx_search_token",
        // The seek `system|` actually uses, over the same rows. No INCLUDE and
        // no per-row key column, so btree deduplication collapses each
        // (tenant, type, param, system) group to a posting list.
        "CREATE INDEX IF NOT EXISTS idx_search_token_system
         ON search_index (tenant_id, resource_type, param_name, value_token_system)
         WHERE value_token_system IS NOT NULL",
    ];

    for sql in stmts {
        client
            .execute(sql, &[])
            .await
            .map_err(|e| pg_error(format!("Migration v30->v31 failed: {}", e)))?;
    }

    Ok(())
}

/// v31 -> v32: v31's replacement index became an attractive nuisance, and the
/// recent-first token index cannot answer a `system|code` predicate without the
/// heap.
///
/// ## What v31 got right, and what it got wrong
///
/// Run 33176893776 against run 33128380492, same runner (`github-agent1`), so
/// the comparison is same-hardware:
///
/// ```text
///                 baseline      v31      ratio
/// all_indexes      12 GB      9605 MB    -2,395 MB   <- the point of v31
/// heap_only        3682 MB    3682 MB     unchanged
/// import           3.1 RPS    3.4 RPS     1.09x
/// crud             3629 RPS   3933 RPS    1.08x
/// search           2989 RPS   2541 RPS    0.85x      <- this migration
/// ```
///
/// The footprint claim landed slightly better than predicted:
/// `idx_search_token_system` measured **96 MB** against a predicted ~113 MB,
/// replacing 2,283 MB. The run's own census says why the deduplication estimate
/// held: 7,511,154 of 9,605,846 code-bearing rows carry a system (78.2%, against
/// the 77.5% the replica assumed) across **76 distinct
/// (resource_type, param_name, value_token_system) groups**, i.e. ~99,000 rows
/// per posting list. The write-side prediction landed too — import and crud
/// moved +9% and +8% together, which is one fewer btree insert per token row.
///
/// What v31 got wrong is one sentence of its own docstring: "S3 is served by
/// `idx_search_token_code`". It *can* be, and sections AD, AE and AF of the plan
/// capture show it being served exactly that way — `Index Only Scan using
/// idx_search_token_code`, `Heap Fetches: 0`, 5 buffers. But v31 never asked
/// whether the planner would *choose* it, and for one parameter it does not:
///
/// ```text
/// shape                        base p99   v31 p99
/// token Encounter class            26 ms    358 ms
/// ```
///
/// ## The measured mechanism
///
/// `pg_stat_user_indexes` from the v31 run:
///
/// ```text
/// index                          scans   tuples_read    size     tuples/scan
/// idx_search_token_system         5,334    80,089,347    96 MB      15,015
/// idx_search_token_code          39,003       415,842  2906 MB          10.7
/// idx_search_token_code_recent   17,516     3,361,223  2253 MB         191
/// ```
///
/// A 96 MB index with **no payload and no sort key** read 80 million tuples.
/// The only predicate shapes strict in `value_token_system` are `system|` (which
/// this benchmark never sends) and `system|code`, so those 5,334 scans are
/// `system|code` — a shape `idx_search_token_system` cannot answer without a
/// heap fetch for `value_token_code` on every row it returns, followed by a sort
/// of the whole match set, because it carries neither the code nor the fast
/// path's sort key.
///
/// Section AF2 of the same capture measures that plan directly, and prints the
/// reason the planner chooses it:
///
/// ```text
/// Index Scan using idx_search_token_system  (cost=0.56..110.84 rows=210)
///                                           (actual rows=67692) 67,651 buffers
/// -> Sort (top-N heapsort)                                      808 ms
/// ```
///
/// **rows=210 estimated, 67,692 actual — a 322x under-estimate.** That is the
/// same (system, code) independence error v25 documented; v25 neutralised it by
/// making the index the planner preferred *cheap*, at a cost of 2,283 MB, and
/// v31 removed that index without removing the error. `Encounter.class` is where
/// it bites because the parameter has ~10 distinct codes over one system, so
/// seeking the system alone returns essentially the whole slice. The p50 stayed
/// at 8 ms and only the p99 moved, which is the signature: the plan is fine when
/// the requested value is the common one and catastrophic when it is not.
///
/// Section AA shows the second-worst plan, chosen for `class=v3-ActCode|AMB`:
/// `Index Scan using idx_search_token_code_recent` with `Filter:
/// (value_token_system = ... AND value_token_code = ...)`. That index carries
/// `value_token_code` as payload but **not `value_token_system`**, so it is a
/// plain `Index Scan`, not an `Index Only Scan`: every candidate row costs a
/// random heap fetch into a 3.7 GB heap scattered across 22.6M rows just to
/// evaluate the system.
///
/// ## The fix: leave no reachable plan that touches the heap
///
/// Steering the planner was rejected. An extended statistic on
/// (`value_token_system`, `value_token_code`) would correct the 322x estimate,
/// but it is a bet on an estimate rather than a property of the schema, and v25
/// already recorded the objection: it "would leave the cliff in place for every
/// value whose estimate is still wrong". Instead, both changes below make the
/// *reachable* plans safe, so the estimate stops mattering.
///
/// **1. `idx_search_token_system` is dropped.** v31 created it one migration ago
/// and it is dropped here on its own measurement. It exists for `system|`, but
/// it is seekable by `system|code` too — both forms are strict in
/// `value_token_system` and there is no predicate that separates them — and for
/// `system|code` it is the worst plan in the family. Its 96 MB is not the point;
/// the 80 million heap-fetched tuples are.
///
/// This meets the drop rule v19/v23/v27/v29 set. The slice `system|` seeks it
/// for is served by `idx_search_token_code_recent` over a **superset** of its
/// rows: that index is partial on `value_token_code IS NOT NULL`, and every row
/// with a system has a code (`IndexValue::Token` declares `code: String`; pinned
/// by `a_token_row_never_has_a_system_without_a_code`), it shares the identical
/// leading three key columns, and change 2 below puts the system in its payload
/// so the scan is index-only. v31's `value_token_code IS NOT NULL` conjunct in
/// `build_token_condition` is what makes that index provable for the `system|`
/// form, and it becomes load-bearing here rather than merely helpful: without
/// it, `system|` would have no index at all.
///
/// **2. `idx_search_token_code_recent` gets `value_token_system` in its
/// payload.** Traced to its LIVE definition — v22's, verified against
/// `pg_indexes` on a database migrated through the whole chain, *not* the v1
/// shape in `create_indexes`:
///
/// ```text
/// (tenant_id, resource_type, param_name, last_updated DESC, resource_id ASC)
/// INCLUDE (value_token_code)  WHERE value_token_code IS NOT NULL
/// ```
///
/// The key is untouched. `last_updated DESC, resource_id ASC` are already KEY
/// columns and stay KEY columns — this migration adds a second `INCLUDE` column
/// and nothing else, so the streaming property v20 established and v28 had to
/// restore is not at risk here. Only the payload changes, and payload is exactly
/// what an index-only filter needs.
///
/// After both changes every predicate `build_token_condition` emits has only
/// index-only, LIMIT-terminating plans available:
///
/// ```text
/// shape        candidate                      plan
/// code=$c      idx_search_token_code          seek code, stream sort key, index-only
///              _code_recent                   stream, filter code from payload, index-only
/// system|code  idx_search_token_code          seek code, stream, filter system from payload
///              _code_recent                   stream, filter BOTH from payload  <- change 2
/// system|      _code_recent                   stream, filter system from payload  <- change 2
/// ```
///
/// Measured on a replica built to the run's real distribution — the
/// `Encounter/class` slice at full size (67,500 rows against the run's 67,692),
/// ~10 codes over one system, `value_token_code` at the production statistics
/// target of 4000:
///
/// ```text
///                              v31                          v32
/// system|code class|AMB    Index Scan token_system,      Index Only Scan token_code
///                          22,500 heap rows + Sort,      Heap Fetches 0, 5 buffers
///                          1,478 buffers
/// system|code class|EMER   same shape                    Index Only Scan, 5 buffers
/// system|code class|OBSENC same shape                    Index Only Scan, 5 buffers
/// broad system|            Index Scan + Sort,            Index Only Scan _code_recent,
///                          1,478 buffers                 Heap Fetches 0, 5 buffers
/// recent-first FORCED,     Index Scan, 407 heap          Index Only Scan,
///   class|EMER             fetches for the filter        Heap Fetches 0
/// ```
///
/// ## What this costs, and what it gives back
///
/// The `system|` form loses its exact seek. A system that matches little or
/// nothing now walks its parameter's slice instead of seeking to an empty range
/// — index-only, no heap, no random I/O, bounded by one `(resource_type,
/// param_name)` slice. On the replica that is 1,419 buffers and 14 ms for a
/// zero-match `class` system, against 4 buffers under v31. That is the honest
/// price, it is paid by a shape this benchmark does not send, and it is an order
/// of magnitude better than the 808 ms the index cost when the planner pointed
/// `system|code` at it.
///
/// Footprint: -96 MB for the drop, plus the width of `value_token_system` on
/// every row of a 2,253 MB index. The replica puts that at +27.9% (435 ->
/// 557 MB), but its entries are 115 bytes against the real index's 246, and the
/// added column is a fixed ~32 bytes either way, so the real growth is between
/// +13% (+293 MB) and the replica's +28% (+628 MB) — call it ~+360 MB. Net
/// against the 12 GB baseline this branch started from: still **-1.9 to
/// -2.2 GB**. Section AF4 of the plan capture prints the real number, and it now
/// prints `idx_search_token_code_recent`'s definition alongside it so the next
/// round can check the key columns from the artifact instead of from
/// `create_indexes`.
///
/// The write path keeps most of what v31 bought: the dropped index removes one
/// btree insert per system-bearing row, exactly as before, and change 2 widens
/// entries in an index those rows already entered rather than adding a new one.
///
/// ## What this migration deliberately does NOT touch
///
/// `quantity Observation value-quantity` also regressed on that run (27 ->
/// 261 ms p99). It is not this branch's. `pg-search-plans.sql` documents the
/// same shape alternating on identical code since run 33077075313, where it
/// normalised to 0.20x against this run's 0.12x; the AM1/AM2 captures are the
/// same index and the same node types in both runs with costs within 0.2%
/// (1327.71 vs 1327.01); `value_quantity_rows` is 512,311 and `table_rows`
/// 22,644,934 in **both**; and `param_name`'s `n_distinct` is 107 in both with
/// top frequencies equal to three decimal places. Every untouched index holds
/// its tuples-per-scan across the two runs to within 1% (string 3,119 vs 3,119,
/// composite 2,287 vs 2,299, reference 134.6 vs 135.3) — the sole exception
/// being `idx_search_quantity_recent`. Nothing in this branch writes a different
/// row or changes a statistic, so there is no mechanism by which it could move
/// that estimate. It is the documented instability and it is left alone.
///
/// ## What this costs a real database
///
/// One catalog-only `DROP INDEX` and one `DROP`/`CREATE` pair over the
/// `value_token_code IS NOT NULL` slice. The build takes a `SHARE` lock on
/// `search_index`, so writes block for its duration; it runs at startup under
/// `initialize_schema`'s advisory lock, before the instance serves traffic.
/// `CREATE INDEX CONCURRENTLY` is not used, for the reason v15 gives: a process
/// death mid-build leaves an INVALID index that a later `IF NOT EXISTS` skips
/// forever.
///
/// Applied to a legacy (pre-v18) layout too, for v31's reason: both token
/// indexes here were created by ungated migrations (v20, v21, v22), so both
/// layouts hold the identical shapes.
async fn migrate_v31_to_v32(client: &deadpool_postgres::Client) -> StorageResult<()> {
    let stmts = [
        // 1. Seekable by `system|code`, which it cannot answer without a heap
        //    fetch per row and a sort. 5,334 scans, 80,089,347 tuples read.
        "DROP INDEX IF EXISTS idx_search_token_system",
        // 2. v22's key verbatim — `last_updated DESC, resource_id ASC` stay KEY
        //    columns — with `value_token_system` added to the payload so a
        //    `system|code` or `system|` filter is evaluated from the index
        //    instead of from the heap.
        "DROP INDEX IF EXISTS idx_search_token_code_recent",
        "CREATE INDEX IF NOT EXISTS idx_search_token_code_recent
         ON search_index (tenant_id, resource_type, param_name, last_updated DESC, resource_id ASC)
         INCLUDE (value_token_code, value_token_system)
         WHERE value_token_code IS NOT NULL",
    ];

    for sql in stmts {
        client
            .execute(sql, &[])
            .await
            .map_err(|e| pg_error(format!("Migration v31->v32 failed: {}", e)))?;
    }

    Ok(())
}

/// v32 -> v33: store `value_reference` in its version-agnostic base form, and
/// delete the `LIKE` that existed only because it was not.
///
/// `build_reference_condition` emitted, for the `Type/id` form that is every
/// reference search the benchmark sends:
///
/// ```text
/// value_reference = $3 OR value_reference LIKE $4 ESCAPE '\'      -- $4 = 'Patient/<id>/\_history/%'
/// ```
///
/// On run 33128380492 that statement is the second-largest of the search suite —
/// **159.2 s of the ~885 s of real k6-window Postgres execution, 18%**, over
/// 109,981 calls at 1.447 ms, plus a three-value variant at 16.9 s / 5,304 calls
/// / 3.190 ms. The `LIKE` arm returned **one tuple in the entire run**.
///
/// ## Why the arm existed
///
/// `search/writer.rs` stored `Reference.reference` verbatim, so a resource
/// carrying `{"reference": "Patient/123/_history/4"}` put that whole string in
/// the column. FHIR reference search is version-agnostic, so a search for
/// `Patient/123` has to find it — and equality cannot, hence the pattern.
///
/// The search *value* was already normalized (`strip_reference_version`), and
/// has been since the parameter was written. This makes the other end match: the
/// writer stores the base, and the read becomes one equality. There is no third
/// form to cover, because the version suffix is the only thing the two ends
/// disagreed about.
///
/// ## What the arm cost, measured
///
/// A 3.4M-row local replica calibrated to the real slice geometry — 1,340,000
/// `Observation.subject` rows over 10,000 patients, i.e. the run's own 134
/// tuples per scan — on PostgreSQL 18.6, 300 searches over random patients,
/// warm cache, three repeats:
///
/// ```text
/// = OR LIKE (today)   1.496  1.525  1.510 ms/call
/// = only  (v33)       0.479  0.494  0.418 ms/call        -3.1x
/// ```
///
/// The saving is not the extra index descent, which is ~4 buffers of ~149. It
/// is the plan shape. An `OR` is index-usable only as a `BitmapOr`, so the whole
/// statement became `BitmapOr -> Bitmap Heap Scan`, which builds a bitmap and
/// then **re-checks the full disjunction on every heap tuple it visits** — a
/// `LIKE` match per row, 134 rows, to return 22:
///
/// ```text
/// Bitmap Heap Scan  Recheck Cond: ((… value_reference = '…') OR (… ~~ '…/\_history/%'))
///                   Filter: ((value_reference = '…') OR (value_reference ~~ '…'))
///                   Heap Blocks: exact=135
///   BitmapOr
///     Bitmap Index Scan on idx_search_reference_pattern   rows=134
///     Bitmap Index Scan on idx_search_reference_pattern   rows=1
/// ```
///
/// With one equality it is a plain `Index Scan`, no bitmap, no re-check. The
/// replica reproduces the run's per-call cost for this shape to within 4%
/// (1.50 ms vs 1.447 ms); it does **not** reproduce the three-value variant
/// (0.40 ms vs 3.190 ms), so the transferable quantity is the ratio between the
/// two arms on identical data, not the absolute number. The ratio is CPU-side,
/// and the benchmark host is 4 CPUs at ~43x concurrency.
///
/// Applying the ratio to the measured statement: 159.2 s -> ~51 s, about
/// **12% of the search suite's Postgres time**. That is a prediction, not a
/// result.
///
/// ## The generic-plan trap, which is real and is *not* what this run hit
///
/// A prefix `LIKE` against a bind parameter seeks a `text_pattern_ops` index
/// only under a **custom** plan. Under a generic plan Postgres derives no bounds
/// from `$n`, and because an `OR` needs every arm indexable, it loses the
/// *equality* arm too. Measured, same replica, same statement:
///
/// ```text
/// force_custom_plan    BitmapOr, 149 buffers                         2.89 ms
/// force_generic_plan   Bitmap Index Scan on (tenant, type, param)
///                      only, Filter removes 446,688 rows/worker,
///                      29,862 buffers                              193.58 ms   67x
/// ```
///
/// This backend does not hit that today: the search query builder emits
/// `format!`-built SQL through `client.query(&str, …)`, which re-prepares and
/// drops the statement every call, so every execution is a custom plan. The run
/// confirms it — 135,454 scans reading 1 tuple *total* is a working seek that
/// finds nothing, whereas a generic-plan fall-off would have read billions.
///
/// It is a landmine rather than a live defect, and the direction of travel walks
/// into it: `postgres/cached.rs` exists to route fixed SQL through
/// `prepare_cached`, and documents its own second rule as "only where a generic
/// plan is the plan anyway". A single equality satisfies that rule — measured,
/// the generic plan keeps the full four-column `Index Cond` — and the
/// disjunction never could.
///
/// ## Three readers that a stored version silently broke
///
/// This is not only a performance change. Every other consumer of
/// `value_reference` already assumed the base form and got the wrong answer for
/// a versioned one:
///
/// - `_revinclude` (`search_impl.rs`) builds `si.value_reference IN ($3, $4, …)`
///   from `format!("{}/{}", type, id)`. A stored `Patient/123/_history/4` never
///   matched, so a versioned reference was invisible to `_revinclude`.
/// - The native chain builder (removed since, #1341) linked on
///   `si.value_reference IN (SELECT '{type}/' || resource_id …)` and extracted
///   the target with `SUBSTRING(value_reference FROM POSITION('/' IN
///   value_reference) + 1)`, which yields
///   `123/_history/4` — matching no resource id.
/// - `build_reference_identifier_condition` uses the same `SUBSTRING`, with the
///   same result.
///
/// The SQLite backend reaches the same place from the other side: its
/// `build_identifier_condition` carries a `CASE WHEN INSTR(value_reference,
/// '/_history/') …` to strip the suffix at *read* time, and there is a test
/// pinning that `:identifier` must match a stored
/// `Patient/pat-shared/_history/1`. Postgres had no such device anywhere.
///
/// ## The data migration, and what happens to a database that skips it
///
/// One `UPDATE` over the rows that carry a suffix. It is a sequential scan of
/// `search_index` — `strpos(value_reference, '/_history/') > 0` has no usable
/// index bounds and never could, since the pattern is not anchored — so it is
/// one full read of the heap plus a row rewrite for each match. Measured on the
/// replica: **1.06 s over 3.4M rows / 561 MB**, ~530 MB/s, which puts the
/// benchmark's 3,682 MB heap at roughly 7 s. That is a one-off cost inside
/// `initialize_schema`'s advisory lock, an order of magnitude below the
/// `CREATE INDEX`es v15/v19/v25/v27 already take there, and on the benchmark it
/// is free: migrations run against an empty database before the import.
///
/// It is deliberately *not* limited to the denormalized layout — this is a
/// column value, not a row shape, and `build_composite_condition_legacy` reads
/// the same column.
///
/// The unmigrated combinations are all safe, in both directions:
///
/// - **v32 data, v33 code** cannot happen. `initialize_schema` runs the chain
///   under an advisory lock before the instance serves traffic, and a failure
///   aborts startup rather than continuing.
/// - **v33 data, v32 code** (a binary rollback) is safe because the pre-v33
///   predicate is a strict superset of the post-v33 one:
///   `= OR LIKE '<base>/\_history/%'` still matches a row holding `<base>`.
/// - A v33 database written by a *later* rollback to a pre-v33 writer would
///   store suffixes again, and a v33 reader would stop matching those rows.
///   That is the one lossy direction and it requires downgrading the binary,
///   writing, then upgrading; `set_schema_version` leaves the recorded version
///   at 32, so the `UPDATE` does not run again. It is called out here rather
///   than guarded against, because guarding it means keeping the `LIKE` arm,
///   which is the thing being removed.
///
/// ## The index is deliberately left alone
///
/// The obvious follow-through is to give `idx_search_reference_pattern` the fast
/// path's sort key, as v25 did for the token indexes: with the `OR` gone the
/// value predicate is a clean equality, so `(…, value_reference, last_updated
/// DESC, resource_id ASC)` would make `DISTINCT` a streaming `Unique`, stop the
/// scan at the `LIMIT`, and read 22 index tuples with **zero** heap fetches
/// instead of 134 index tuples plus 134 heap blocks.
///
/// It was measured and rejected. The reference index is small precisely because
/// it has no per-row column: `(tenant_id, resource_type, param_name,
/// value_reference)` repeats a value once per resource that references it, and
/// btree deduplication collapses each group to one key plus a posting list.
/// Adding `last_updated`/`resource_id` makes every key unique and turns
/// deduplication off. Measured on the replica, per-slice, same rows:
///
/// ```text
/// slice                      rows       dup    seek-only   with sort key
/// Observation.subject   1,340,000   134:1     7.9 B/row      160.4 B/row    20.3x
/// Observation.performer   500,000  1000:1     8.4 B/row      160.4 B/row    19.2x
/// Provenance.target       600,000     1:1   105.4 B/row      160.2 B/row     1.5x
/// whole reference set   2,440,200               76 MB           382 MB       5.0x
/// ```
///
/// The live index is 550 MB. The bound that follows from the two extreme
/// bytes-per-row figures is 5.5M-18.2M reference rows, so the sort-key shape
/// would be **880 MB to 2,912 MB** — between +330 MB and +2.4 GB on an 11 GB
/// host whose whole index set is 12 GB and where v31 has just spent a migration
/// recovering 2.2 GB. The upper half of that range gives back more than v31
/// gained, and nothing available here narrows it: the row census the run
/// captures would, and this seat did not have one.
///
/// `INCLUDE (resource_id, last_updated)` is the same trade, not a cheaper one —
/// 366 MB vs 382 MB on the replica, because included columns disable
/// deduplication as surely as key columns do, and it gives up the ordering as
/// well. Neither is done here.
async fn migrate_v32_to_v33(client: &deadpool_postgres::Client) -> StorageResult<()> {
    // `left(v, strpos(v, '/_history/') - 1)` rather than a `LIKE`/`substring`
    // pair: no escape character to get wrong (LIKE's default escape is the
    // backslash, so the pattern would have to be `'%/\_history/%'` for the
    // underscore to stay literal), and the predicate and the assignment then
    // share one function call.
    client
        .execute(
            "UPDATE search_index \
                SET value_reference = left(value_reference, strpos(value_reference, '/_history/') - 1) \
              WHERE value_reference IS NOT NULL \
                AND strpos(value_reference, '/_history/') > 0",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Migration v32->v33 failed: {}", e)))?;

    Ok(())
}

/// v33 -> v34: make FHIR `string` search seek instead of scan.
///
/// String search was the single most expensive statement of run 33128380492:
/// **268.2 s of ~885 s** of k6-window Postgres execution — 30% of all search
/// work — over 45,150 calls at 5.94 ms mean, to return 125,551 rows. 2.8 rows
/// per call. `string Patient` is the worst published category we have: p99
/// **47 ms** against aidbox 23, microsoft 15, medplum 68, hapi 89.
///
/// `index-usage.txt` for the same run says where it went:
///
/// ```text
/// idx_search_string_folded_pattern    |      0 scans |           0 tuples | 495 MB
/// idx_search_string                   |  44931 scans | 140,153,204 tuples |  50 MB
/// ```
///
/// 3,120 tuples read per scan through a generic index, and the 495 MB index
/// `migrate_v24_to_v25` built *for this query* had zero scans for the third run
/// running. v29 dropped its competitor `idx_search_string_folded` on the theory
/// that the planner was merely preferring the smaller sibling; that did not
/// move it either. It has been pure write cost since v25.
///
/// ## Two independent reasons, both reproduced
///
/// Measured on a local 22.6M-row `search_index` built to the run's proportions
/// (110k rows with a string value, `(Patient, address)` slice 5,000 rows,
/// `(Patient, name)` 3,542 — the artifact's own numbers), with the v30 index set
/// and the index set as of v30 (this seat's baseline; the migration is
/// renumbered to v34 in the round-4 merge) and the v15/v16 extended statistics.
///
/// ### 1. The `IS NOT NULL` conjunct destroys the row estimate
///
/// v25 added `value_string IS NOT NULL` to `build_string_condition` so the
/// pattern index — partial on exactly that — could be *proved* usable, since
/// `COALESCE(a, b) LIKE …` does not imply it (COALESCE is not strict). That
/// reasoning was right, and the conjunct did make the index legal. But it is
/// also a selectivity factor, and the planner multiplies it in as if it were
/// independent of `param_name` when it is entirely determined by it:
///
/// ```text
/// EXPLAIN … WHERE resource_type='Patient' AND param_name='address'
///   ->  rows=5171          (truth 5000 — stx_search_type_param already fixes this pair)
/// EXPLAIN … same, AND value_string IS NOT NULL
///   ->  rows=23            (truth 5000 — x 0.0049, the table-wide non-null fraction)
/// ```
///
/// On a 25-row estimate every candidate looks free, the `LIMIT` looks instantly
/// satisfied, and the planner takes the physically smallest index that can
/// supply the `(tenant, type, param)` prefix — `idx_search_string`, 50 MB — and
/// filters. That is exactly the production plan (`search-plans.txt` section AI):
/// `cost=0.42..2.65 rows=1`, `Rows Removed by Filter: 4978`,
/// `Buffers: shared hit=4997 read=28`. ~40 MB of buffers touched to return 22
/// rows, 45,150 times in a five-minute window, on an 11 GB host — which is also
/// why this shape hurts every other category: it evicts their pages.
///
/// No extended statistics object fixes this. `(mcv, dependencies)` on
/// `resource_type, param_name, (value_string IS NOT NULL)` was built and
/// ANALYZEd at statistics targets 100 and 10000: the estimate went 23 -> 27.
/// Dependencies are equality-only, and an MCV list cannot help a range or
/// `LIKE` predicate over a high-cardinality value column.
///
/// So the conjunct is removed from the emitted SQL instead, and the index is
/// rebuilt with a predicate the *operator* implies: `~>=~` is strict, so
/// `COALESCE(…) ~>=~ $n` proves `COALESCE(…) IS NOT NULL` by itself. The
/// population is unchanged — `writer.rs` sets `value_string_folded` only
/// together with `value_string`, so `COALESCE(value_string_folded,
/// lower(value_string)) IS NOT NULL` and `value_string IS NOT NULL` select the
/// same rows. What changes is that the query no longer *mentions* the factor
/// the planner was mis-multiplying.
///
/// It also removes `idx_search_string` from the competition for this shape:
/// nothing in the new predicate implies *its* `value_string IS NOT NULL`
/// predicate, because COALESCE is not strict in `value_string`. `:exact`
/// (`value_string = $n`, strict) still reaches it, unchanged.
///
/// ### 2. A parameterized `LIKE` can never seek, at any estimate
///
/// `match_pattern_prefix` (`indxpath.c`) turns `LIKE` into an index range only
/// when it can see the pattern as a `Const`. The live statement binds it:
/// `… LIKE $3 ESCAPE $5`. Under a generic plan the whole predicate survives
/// rewriting as `~~ like_escape($1, '\')` — a function call on a parameter —
/// and no prefix exists to extract. Forced generic, same table, same index:
///
/// ```text
/// Index Cond: (tenant_id = … AND resource_type = … AND param_name = …)
/// Filter: (COALESCE(value_string_folded, lower(value_string)) ~~ like_escape($1, '\'))
/// Rows Removed by Filter: 4978          Buffers: shared hit=1667 read=53
/// ```
///
/// This is a latent hazard rather than today's plan: `search_impl.rs` calls
/// `client.query(&sql, …)` with a `&str`, and `ToStatementType::Query` routes
/// that to `prepare::prepare` — a fresh statement per call, closed on drop — so
/// the plan cache's custom-plan counter never reaches the five executions that
/// would switch it to generic. Reason 1 above is what is biting now. But that
/// is a property of one driver call site, not of the query, and `deadpool`'s
/// `prepare_cached` — used elsewhere in this backend, and the obvious thing to
/// reach for when trimming planning time — is one line away from turning the
/// latent case into the live one. `build_string_condition` therefore computes the bound in
/// Rust and emits the range itself: `FOLDED_STRING_EXPR ~>=~ $lo AND … ~<~ $hi`.
/// `~>=~`/`~<~` are the `text_pattern_ops` operators — bytewise, collation-free,
/// the same ones the planner generates — and UTF-8 byte order is code-point
/// order, so the range holds exactly the values with that prefix. Default FHIR
/// `string` semantics are starts-with, so this is the whole modifier.
///
/// ## Measured, paired, same database, after VACUUM ANALYZE
///
/// ```text
/// shape                                  before (v30 base)          after
/// Patient?address=Springfield (22)   1,709 buffers 1.07ms      25 buffers 0.09ms
/// Patient?name=Zzz       (0 matches) 1,183 buffers 1.15ms       4 buffers 0.10ms
/// Patient?family=Smith (whole slice)   725 buffers 1.79ms     733 buffers 1.65ms
/// Patient?address:contains=…         1,709 buffers 1.07ms   1,709 buffers (unchanged)
/// Patient?name:exact=…                   4 buffers          unchanged
/// ```
///
/// 68x and 296x fewer buffers on the two selective shapes, and the plan holds
/// under `plan_cache_mode = force_generic_plan`, which no `LIKE` form does.
///
/// The third row is the shape that gains nothing: a prefix matching the whole
/// parameter slice reads the same rows either way, just through a wider index.
/// It lands at parity *provided the index is compact* — repeated against a
/// deliberately bloated copy (fillfactor 10, 86 MB for the same 110k entries)
/// it is 1,012 buffers / 4.66 ms, a real regression. That is an argument for
/// the rebuild below, not against the seek.
///
/// Execution cost alone, 500 iterations inside a plpgsql loop so the plan is
/// cached and no client round trip or planning is counted: **513 ms -> 54 ms**,
/// 1.03 ms -> 0.11 ms per call. End to end through the wire with planning
/// included (pgbench, simple protocol, 4 clients, prefixes mixed 22-row /
/// 500-row / 0-row): 1,537 -> 2,186 tps. The gap between 9.5x and 1.4x is
/// planning and round trip on a box where the whole index is in RAM; the
/// benchmark host has 11 GB against a 15.7 GB working set, where the buffers
/// this stops touching are the point.
///
/// `:contains`/`:text` deliberately keep the old form. A leading `%` cannot
/// seek, so all the conjunct's removal would do is move an unavoidable
/// full-slice scan from the 50 MB index onto the wide covering one: measured
/// 1,709 -> 2,169 buffers, a 27% regression. It stays where it is. A trigram
/// GIN would be the real answer and is not affordable here — the benchmark host
/// has 11 GB of RAM against a 15.7 GB working set.
///
/// ## What this costs a real database
///
/// One `DROP INDEX` and one `CREATE INDEX` over the rows that have a string
/// value — 205,918 of 22,644,934 in the reference database (0.9%), the count
/// `search-plans.txt` section AL reports. Same key columns, same payload, same
/// population; only the predicate is reworded. The rebuild takes a `SHARE` lock
/// and runs at startup under `initialize_schema`'s advisory lock, before this
/// instance serves traffic, as v15/v18/v19/v25/v27 all do.
///
/// It also reclaims the index. 205,918 entries of ~130 bytes is ~27 MB; the run
/// measured **495 MB**, ~18x, which is churn bloat on an index that has never
/// been read and so has never had a scan clean anything up. The rebuild returns
/// that to the filesystem.
///
/// ## Measured on the real dataset: run 33179839720
///
/// The index is alive for the first time since v25 built it:
///
/// ```text
///                                    scans    tuples_read  tuples/scan
/// idx_search_string_folded_pattern  25,111         65,742          2.6   (was 0 / 0)
/// idx_search_string                 24,731     77,515,711        3,135   (was 44,931 / 140,153,204)
/// ```
///
/// `search-plans.txt` section AG went from 3,118 buffers / 35.5 ms to **4
/// buffers / 0.80 ms**; AI from 5,025 to 26 buffers. The `LIKE` statement fell
/// from 268.2 s over 45,150 calls to 101.2 s over 24,865, and the range
/// statement that replaced it does not appear in the top 15 at all.
///
/// ## The half that remains is `:contains`, and it is irreducible here
///
/// `idx_search_string` still took 24,731 scans at 3,135 tuples each, and the
/// shape p99 did not move (address 52 vs 51 ms). That is not a fallback and not
/// a missed case. `searchConfig.js` in the pinned benchmark repo
/// (HealthSamurai/fhir-server-performance-benchmark) declares
/// `"modifiers": ["", ":contains"]` for all three string shapes — `Patient.name`,
/// `Patient.address`, `Organization.name` — and `search.js` picks one per
/// request with `pickRand`. So **half of every string request is `:contains`**:
/// 50,112 string iterations x 0.5 = 25,056 expected, 24,865 observed, 0.8%
/// apart. p99 over a population that is half substring search is set entirely
/// by the substring half.
///
/// A leading `%` cannot seek a btree. The answer is a trigram GIN, and the
/// first version of this docstring dismissed one on size — sized, wrongly,
/// against a 22.6M-row table. It is built over the **205,918 rows that have a
/// string value**, and it is small:
///
/// ```text
/// gin_trgm_ops, 205,918 rows shaped like the real population    5,992 kB
/// same, plus btree_gin on (tenant_id, resource_type, param_name) 3,216 kB
/// adversarial upper bound: 205,918 all-distinct 65-char values     37 MB
/// idx_search_string, same rows, for scale                        8,200 kB
/// ```
///
/// It is smaller than the btree indexes it sits beside. The measurement that
/// mattered was never taken.
///
/// ## The trigram index, and why `:contains` also loses the conjunct
///
/// Adding the index is not enough — the planner ignored it, for exactly the
/// reason section 1 gives. With the conjunct still in place the btree slice scan
/// is costed at 8.45 (rows=1) against the GIN path's 8,573, so the trigram index
/// sat unused just as the pattern index had. Two changes make it reachable:
///
/// - **Drop the conjunct here too.** `~~` is strict in the COALESCE, so it
///   proves both this index's predicate and the btree pattern index's, exactly
///   as `~>=~` does for starts-with.
/// - **`btree_gin` for the three scalar columns.** With `tenant_id`,
///   `resource_type` and `param_name` inside the GIN index, the whole predicate
///   becomes one Index Cond and the scan costs **108** instead of 8,573 —
///   the difference between chosen and merely available.
///
/// Measured on the 22.6M-row reproduction, `Patient?address:contains=Springfield`:
///
/// ```text
///                                       buffers    time
/// before (btree slice scan)               1,709   1.03 ms
/// v34    (trigram bitmap scan)              58   0.41 ms
/// zero-match term ("NON-EXISTS")             28   0.25 ms   (was 1,709)
/// broad term matching the whole slice        93   (warm)    (was 725)
/// 2-character term (no full trigram)      1,715             unchanged, correctly
/// ```
///
/// Run 33179839720 measured the pre-v34 shape at 5,138 buffers / 10.5 ms on the real
/// dataset (section AJ), against 1,709 / 1.03 ms locally, so the local ratios
/// understate what the host should see.
///
/// ## What the trigram index costs to write
///
/// This is the axis the round has been fighting, so it is measured rather than
/// argued. 206,000 string index rows inserted in 500-row batches, median of
/// three runs, against the rest of this round's index set:
///
/// ```text
/// without the trigram index                    2.10 s
/// with it, fastupdate = on (the default)       3.38 s   +1.28 s
/// with it, fastupdate = off                   11.92 s   5.7x — never do this
/// ```
///
/// **+6.2 microseconds per string index row**, and only string rows pay it:
/// 205,918 of 22,644,934, **0.9%**. The other 99.1% never touch this index,
/// because the partial predicate keeps them out. Against run 33179839720's
/// import suite — 1,000 bundles in **8m34s** — the whole added cost is 1.28 s,
/// **+0.25%**. `fastupdate = on` is set explicitly on the index rather than left
/// to the default, because the 5.7x cliff is too expensive to leave to a
/// server-wide setting somebody may change.
///
/// ## When `pg_trgm` is not available
///
/// Both extensions are `trusted = true` in PostgreSQL 13+, so a database owner
/// installs them without superuser, and the benchmark's `postgres:18` image
/// ships both as contrib. A locked-down deployment can still refuse. That path
/// is warned about and skipped, not fatal: the substring form's strict `~~` also
/// proves `idx_search_string_folded_pattern`'s predicate, so it degrades to a
/// parameter-slice scan measured at 1,709 buffers — the pre-v34 plan exactly.
/// A search parameter shorter than one full trigram degrades the same way, which
/// PostgreSQL decides for itself (measured above at 1,715 buffers for `%bo%`).
///
/// ## Why the v25 `INCLUDE (resource_id, last_updated)` is dropped
///
/// v25 added it to keep "the fast path's scan index-only once it can seek". It
/// can now seek, and the scan is still not index-only — in run 33179839720
/// (sections AG and AI), and locally on a table whose visibility map is 100%
/// all-visible. It is not a costing preference: with `enable_indexscan`,
/// `enable_bitmapscan` and `enable_seqscan` all off, so an index-only scan
/// would win by default, the planner still emits a plain `Index Scan` marked
/// `Disabled: true`.
///
/// The reason is structural. `check_index_only` collects the table attributes
/// the query needs with `pull_varattnos`, and a restriction clause on
/// `COALESCE(value_string_folded, lower(value_string))` pulls **both underlying
/// columns**. An expression index column contributes nothing to the set of
/// attributes an index can return (`indexkeys[i] == 0`), so the needed set can
/// never be a subset of the returnable set. Any expression index whose
/// expression appears in a `WHERE` clause is disqualified from index-only scans
/// by construction — which is exactly this index's only job.
///
/// So the payload is unreachable, and it is not free. `INCLUDE` columns disable
/// btree deduplication outright. Measured on a 205,918-row table shaped like the
/// real string population (half repetitive given/family/city values, half
/// near-unique street addresses and organization names):
///
/// ```text
/// with INCLUDE (resource_id, last_updated)   17 MB
/// without                                  8200 kB
/// idx_search_string, same rows             8200 kB
/// ```
///
/// 2.1x, and without it the index lands exactly at its sibling's size. On the
/// 22.6M-row reproduction the seek is unaffected: 31 vs 25 buffers on the narrow
/// shape, 3 vs 4 on the zero-match shape, 719 vs 733 on the whole-slice shape —
/// the difference is heap fetches the plan was already paying. The run measured
/// this index at 467 MB against `idx_search_string`'s 47 MB for the same
/// 205,918 rows, so most of that 467 MB is churn bloat rather than payload; but
/// bloat is proportional to the pages there are to bloat, and this halves them.
///
/// Rolling deploys are safe in both directions. An old binary's SQL —
/// `value_string IS NOT NULL AND COALESCE(…) LIKE $n` — still proves the new
/// predicate, via the strict `~~`, so it keeps working against the new index
/// exactly as it does today (verified: same plan, same 1,709 buffers). A new
/// binary against an un-migrated database is not reachable: migrations complete
/// under the advisory lock before the instance serves.
async fn migrate_v33_to_v34(client: &deadpool_postgres::Client) -> StorageResult<()> {
    let stmts = [
        // Same key columns and same population as v25 built. Two things
        // change: the predicate is reworded onto the expression the query
        // actually compares, so a strict operator on it — `~>=~`, `~<~`, `~~` —
        // proves the index usable with no help from a separate conjunct; and
        // v25's `INCLUDE (resource_id, last_updated)` goes, because an
        // index-only scan over this index is impossible by construction (see
        // the docstring) and the payload's real cost is that it disables btree
        // deduplication.
        "DROP INDEX IF EXISTS idx_search_string_folded_pattern",
        "CREATE INDEX IF NOT EXISTS idx_search_string_folded_pattern
         ON search_index (tenant_id, resource_type, param_name,
                          (COALESCE(value_string_folded, lower(value_string))) text_pattern_ops)
         WHERE COALESCE(value_string_folded, lower(value_string)) IS NOT NULL",
    ];

    for sql in stmts {
        client
            .execute(sql, &[])
            .await
            .map_err(|e| pg_error(format!("Migration v33->v34 failed: {}", e)))?;
    }

    // The trigram index for `:contains` / `:text`. Best-effort as a unit: both
    // extensions are `trusted = true` in PostgreSQL 13+, so a database owner can
    // install them without superuser, but a locked-down deployment may still
    // refuse — and `pg_trgm` failing makes the `CREATE INDEX` fail too. Where
    // that happens the substring form falls back to `idx_search_string_folded_pattern`,
    // which its strict `~~` also proves, at parity with the pre-v34 plan
    // (measured: 1,709 buffers either way). Search stays correct; only
    // `:contains` stays slow.
    //
    // `btree_gin` is what makes the planner willing: with the three scalar
    // columns in the index, the whole predicate is one Index Cond and the scan
    // costs 108 instead of 8,573, which is the difference between the trigram
    // path being chosen and being available-but-ignored.
    //
    // `fastupdate` is set explicitly rather than left to the default. It is the
    // default today, and it must stay on: the same 206k inserts take 3.38 s with
    // it and 11.92 s without — 5.7x, on the write path this whole round has been
    // fighting.
    let trigram_stmts = [
        "CREATE EXTENSION IF NOT EXISTS pg_trgm",
        "CREATE EXTENSION IF NOT EXISTS btree_gin",
        "CREATE INDEX IF NOT EXISTS idx_search_string_trgm
         ON search_index USING gin (tenant_id, resource_type, param_name,
                                    (COALESCE(value_string_folded, lower(value_string))) gin_trgm_ops)
         WITH (fastupdate = on)
         WHERE COALESCE(value_string_folded, lower(value_string)) IS NOT NULL",
    ];
    for sql in trigram_stmts {
        if let Err(e) = client.execute(sql, &[]).await {
            tracing::warn!(
                "Migration v33->v34: trigram index unavailable, `:contains` string \
                 search falls back to a parameter-slice scan (search remains \
                 correct): {}",
                e
            );
            break;
        }
    }

    // The rebuilt indexes carry the statistics for their expression, and the
    // planner needs them for the new range predicate. Best-effort: a failure
    // here costs plan quality, not correctness.
    if let Err(e) = client.execute("ANALYZE search_index", &[]).await {
        tracing::warn!(
            "Migration v33->v34: optional ANALYZE failed (plans may be suboptimal \
             until autovacuum catches up, search remains correct): {}",
            e
        );
    }

    Ok(())
}

/// v34 -> v35: stop maintaining three indexes nothing reads, and compress the
/// two JSONB columns with LZ4 instead of PGLZ.
///
/// Every council round so far has attacked `search_index`. This one attacks the
/// other 62% of the crud suite. On run 33128380492 the `resources` /
/// `resource_history` group cost 4,773.5 s of the suite's 12,856 s of Postgres
/// execution time:
///
/// ```text
/// exec_s   calls    mean_ms   statement
/// 1664.9   275382     6.046   WITH ins AS (INSERT INTO resources … ) INSERT INTO resource_history …
/// 1437.4   259914     5.530   WITH upd AS (UPDATE  resources … ) INSERT INTO resource_history …
///  963.5   275382     3.499   UPDATE resources SET is_deleted = …, deleted_at = …
///  707.7   275382     2.570   INSERT INTO resource_history (…)
/// ```
///
/// Those four statements write 810,678 `resources` tuples and 810,678
/// `resource_history` tuples in a 302-second run. Postgres executes 12,856 s of
/// work in that window — roughly 43x concurrency against a 4-CPU container — so
/// the database is saturated and work removed converts close to linearly into
/// throughput. Both halves of this migration remove work from the tuple-write
/// path itself, which is the part of those statements no query plan can avoid.
///
/// ## Three indexes that cannot serve a query
///
/// Tracing the whole chain forward rather than reading `create_indexes` — v1
/// builds two on each table, v7 adds `idx_resources_fhir_version`, v15 adds the
/// partial `idx_resources_search`, and nothing before this migration drops any
/// of them — a `resources` write maintains **five** indexes and a
/// `resource_history` write **three**. Three of those eight can never be chosen
/// over an index that is already there:
///
/// | index | why it is dead |
/// |---|---|
/// | `idx_resources_type (tenant_id, resource_type)` | a strict **prefix** of `resources_pkey (tenant_id, resource_type, id)` |
/// | `idx_history_resource (tenant_id, resource_type, id)` | a strict **prefix** of `resource_history_pkey (tenant_id, resource_type, id, version_id)` |
/// | `idx_resources_fhir_version (tenant_id, fhir_version)` | no statement in the workspace filters, joins, groups or orders by `fhir_version` |
///
/// A prefix index answers no predicate its table's primary key does not already
/// answer, in the same order, with the same leading columns — and in
/// `idx_resources_type`'s case v15's `idx_resources_search` leads with the same
/// two columns as well. The `fhir_version` index is a stronger case still:
/// `grep` over every `.rs` and `.sql` file in `crates/` finds `fhir_version`
/// only ever *selected*, never constrained. It has been maintained on every
/// write since schema v7 and never once been read.
///
/// That takes `resources` from five indexes to three and `resource_history` from
/// three to two — 810,678 fewer index-entry insertions on each table per crud
/// run, 1.6M in total, plus the heap and WAL those entries occupy. Note the
/// soft-delete `UPDATE` is not a HOT update and never can be, because it moves
/// `last_updated`, which `idx_resources_updated` indexes; it therefore touches
/// *every* index on the table, so removing two of its five is a direct cut to
/// its index work.
///
/// The two remaining `resources` indexes are both load-bearing and stay:
/// `idx_resources_updated` serves a `_lastUpdated` search with no resource type
/// bound, which v15's type-leading index cannot, and `idx_resources_search`
/// serves every type-scoped search's `ORDER BY last_updated DESC, id ASC`.
///
/// What is given up is small and named: a `SELECT COUNT(*) … WHERE tenant_id = $1
/// AND resource_type = $2` that used to index-only-scan the narrow
/// `idx_resources_type` now scans `resources_pkey`, which carries the `id`
/// column as well and is therefore a few times wider per entry. That is a scan
/// over a warm b-tree on the `_total=accurate` path, traded against 1.6M writes.
///
/// Dropping `idx_resources_type` also removes a live planner footgun. The
/// backend runs prepared statements, so `read`, `update` and `delete` execute
/// under a **generic** plan, and their predicate is
/// `tenant_id = $1 AND resource_type = $2 AND id = $3`. With this index present
/// the planner has two candidates that both cost out at `rows=1`, and in a
/// tenant dominated by one resource type it picks the prefix index and filters
/// on `id`. That was reproduced locally on Postgres 18: the point read planned
/// as `Index Scan using idx_resources_type … Filter: (id = $1), Rows Removed by
/// Filter: 4235, Buffers: shared hit=1575` — 783 buffer hits for a primary-key
/// lookup that needs three. Removing the index removes the choice.
///
/// ## PGLZ -> LZ4 on `resources.data` and `resource_history.data`
///
/// A stored FHIR resource is a few kilobytes of JSON. Once the tuple exceeds
/// `TOAST_TUPLE_THRESHOLD` the toaster compresses `data`, and with the default
/// `default_toast_compression = pglz` that compression runs in the Postgres
/// backend on **every create, every update, and every history row** — three
/// compressions per crud cycle, 1.6M per run. PGLZ manages roughly 50-100 MB/s;
/// LZ4 is several times that for a slightly worse ratio, and Postgres has
/// supported it as a per-column TOAST method since 14. The benchmark's
/// `postgres:18` image ships with LZ4 built in.
///
/// The ratio cost is small at this shape: over the 60,000-resource local corpus
/// the mean compressed `data` datum is 1,532 bytes under PGLZ and 1,586 under
/// LZ4 — 3.5% larger — and both stay inline, so no extra TOAST chunks appear.
/// Decompression gets faster too (0.0216 ms to 0.0185 ms for a point read that
/// returns `data`), which the 1,101,528 reads in a crud run also collect.
///
/// ## Measured
///
/// Local Postgres 18.6, a 200,000-row pre-populated `resources` spread over 140
/// resource types (so the planner sees realistic selectivity), `ANALYZE`d,
/// carrying the full live index set including v15's `idx_resources_search`, and
/// driven by pgbench with one client through the exact statement shapes this
/// backend issues — create CTE, update CTE, pre-delete read, soft delete,
/// history insert. The metric is summed Postgres execution time per crud cycle.
/// Seven alternating repetitions per arm; medians:
///
/// ```text
/// arm                                          ms/cycle   vs baseline
/// current (8 indexes, pglz, split delete)        0.4264         —
/// drop the three indexes only                    0.3520      -17.4%
/// lz4 only                                       0.3513      -17.6%
/// both (this migration)                          0.2734      -35.9%
/// both + the folded delete in storage.rs         0.2285      -46.4%
/// ```
///
/// Applied to the 4,773.5 s those four statements cost on run 33128380492, -36%
/// is about **1,700 s removed from a 12,856 s suite, 13% of crud**, and the
/// storage.rs change on top of it a few hundred more. That is an expectation,
/// not a promise. The lab is a single client on a 200,000-row corpus with
/// `fsync=off`, so it measures backend CPU and buffer work and nothing of the
/// lock contention or I/O that 300 virtual users against a 4-CPU container with
/// 1.6M resources will add. Index depth and cache pressure are both understated,
/// which if anything understates the index half; the LZ4 half is pure backend
/// CPU and should carry over most directly.
///
/// ## What this costs a real database
///
/// Three `DROP INDEX`es and four catalog-only `ALTER TABLE … SET COMPRESSION`.
/// Nothing is rewritten. `SET COMPRESSION` applies to values written from now
/// on; rows already stored keep their PGLZ datums and are read back exactly as
/// before, because the compression method travels in the varlena header. There
/// is therefore no backfill to run and no window in which the table is
/// inconsistent.
///
/// The `ALTER`s are attempted individually and a failure is logged rather than
/// propagated: a Postgres built without `--with-lz4` rejects the method, and
/// that is a reason to keep PGLZ, not a reason to refuse to start.
///
/// A note for whoever picks this up next: `default_toast_compression` can be set
/// per database (`ALTER DATABASE … SET default_toast_compression = 'lz4'`),
/// which would extend the same win to `search_index`'s text columns. That table
/// belongs to another seat and was not measured here, so this migration stays
/// column-scoped.
async fn migrate_v34_to_v35(client: &deadpool_postgres::Client) -> StorageResult<()> {
    let stmts = [
        // 1-2. Strict prefixes of their tables' primary keys.
        "DROP INDEX IF EXISTS idx_resources_type",
        "DROP INDEX IF EXISTS idx_history_resource",
        // 3. Maintained since v7; no statement in the workspace constrains
        //    `fhir_version`.
        "DROP INDEX IF EXISTS idx_resources_fhir_version",
    ];

    for sql in stmts {
        client
            .execute(sql, &[])
            .await
            .map_err(|e| pg_error(format!("Migration v34->v35 failed: {}", e)))?;
    }

    // Catalog-only, and optional: a server built without LZ4 rejects the method
    // and keeps PGLZ, which is correct, just slower. The tsvector columns are
    // included because a large narrative pushes `resource_fts` over the TOAST
    // threshold on exactly the write path this migration is trying to cheapen.
    let compression = [
        "ALTER TABLE resources ALTER COLUMN data SET COMPRESSION lz4",
        "ALTER TABLE resource_history ALTER COLUMN data SET COMPRESSION lz4",
        "ALTER TABLE resource_fts ALTER COLUMN narrative_tsvector SET COMPRESSION lz4",
        "ALTER TABLE resource_fts ALTER COLUMN content_tsvector SET COMPRESSION lz4",
    ];

    for sql in compression {
        if let Err(e) = client.execute(sql, &[]).await {
            tracing::warn!(
                "LZ4 TOAST compression is unavailable on this server, keeping PGLZ ({sql}): {e}"
            );
        }
    }

    Ok(())
}

/// v35 -> v36: let autovacuum keep up with `search_index`.
///
/// `search_index` is by construction the highest-churn table in this schema: a
/// resource rewrite deletes every one of its ~13.6 rows and inserts ~13.6 new
/// ones, and a delete removes them all. On run 33400765064's five-minute crud
/// window that is **35,658,526 inserts and 13,247,435 deletes**, against 18
/// indexes, on a table holding 19.7M live rows — and autovacuum got through
/// **two** passes, leaving 5,964,269 dead tuples behind at the end.
///
/// The cost of falling behind is not the dead tuples themselves, it is what
/// they do to the index set. At the end of that run the indexes measured
/// **10 GB against a 3,644 MB heap**, with `idx_search_token_code` at 3,294 MB
/// and `idx_search_token_code_recent` at 3,083 MB — roughly twice what their
/// entry widths account for. Postgres is running with `shared_buffers = 2GB`,
/// so an index set that is twice its necessary size turns a b-tree descent that
/// would hit cache into one that reads. The same `INSERT INTO search_index`
/// costs **11.5 us/row on a local Postgres 18.6 and 0.39 ms/row here**; a
/// factor of 8.4 of that is the container being saturated 8.4x, and what is
/// left is buffer misses against those 10 GB.
///
/// Autovacuum cannot keep up because of its throttle, not its trigger.
/// `autovacuum_vacuum_cost_delay` is 2 ms with `vacuum_cost_limit` 200, which
/// bounds a worker to roughly 8 MB/s of dirty pages — for 13.2M dead tuples and
/// the ~38M index entries behind them, in 302 seconds, on a 10 GB index set,
/// that is not close. Raising the per-table cost limit tenfold raises the
/// ceiling with it while leaving the delay in place, so the worker still yields
/// rather than running unthrottled; and the scale factor moves the trigger from
/// 20% of the table (3.9M dead tuples) to 5%, so a pass starts before the
/// indexes have taken on that much slack.
///
/// These are table storage parameters — catalog-only, nothing is rewritten, and
/// a deployment that disagrees can `ALTER TABLE ... RESET` them. They are set
/// on `search_index` alone: it is the only table in the schema whose steady
/// state is delete-and-reinsert.
async fn migrate_v35_to_v36(client: &deadpool_postgres::Client) -> StorageResult<()> {
    let stmts = ["ALTER TABLE search_index SET (\
             autovacuum_vacuum_scale_factor = 0.05, \
             autovacuum_vacuum_threshold = 50000, \
             autovacuum_vacuum_cost_limit = 2000, \
             autovacuum_analyze_scale_factor = 0.1\
         )"];

    for sql in stmts {
        client
            .execute(sql, &[])
            .await
            .map_err(|e| pg_error(format!("Migration v35->v36 failed: {}", e)))?;
    }

    Ok(())
}

/// v36 -> v37: manifest-scoped artifact publication.
///
/// Legacy artifact rows do not know which status manifest owned them and were
/// not publication-sealed. Add the same columns and partial unique indexes as
/// SQLite, then classify the rows with the shared legacy classifier. DDL,
/// data classification, indexes, and the version marker all commit together.
async fn migrate_v36_to_v37(client: &mut deadpool_postgres::Client) -> StorageResult<()> {
    let tx = client
        .transaction()
        .await
        .map_err(|e| pg_error(format!("begin v37 migration: {e}")))?;
    let result = migrate_v36_to_v37_in_transaction(&tx).await;

    // Errors and cancellation rely on the transaction's rollback-on-drop
    // behavior; only a successful classification reaches this commit.
    if result.is_err() {
        return result;
    }
    tx.commit()
        .await
        .map_err(|e| pg_error(format!("commit v37 migration: {e}")))
}

async fn table_columns(
    tx: &deadpool_postgres::Transaction<'_>,
    table: &str,
) -> StorageResult<Vec<String>> {
    let rows = tx
        .query(
            "SELECT column_name FROM information_schema.columns
             WHERE table_schema = current_schema() AND table_name = $1
             ORDER BY ordinal_position",
            &[&table],
        )
        .await
        .map_err(|e| pg_error(format!("read {table} columns: {e}")))?;
    Ok(rows.iter().map(|row| row.get::<_, String>(0)).collect())
}

#[allow(clippy::too_many_lines)]
async fn migrate_v36_to_v37_in_transaction(
    tx: &deadpool_postgres::Transaction<'_>,
) -> StorageResult<()> {
    // ALTERs would take these same ACCESS EXCLUSIVE locks, but acquire them
    // before the all-column replay check so every initializer observes one
    // frozen pre-v37 lease/file state. The locks release with the RAII
    // transaction.
    tx.batch_execute(
        "LOCK TABLE bulk_manifests IN ACCESS EXCLUSIVE MODE;
         LOCK TABLE bulk_submit_files IN ACCESS EXCLUSIVE MODE;",
    )
    .await
    .map_err(|e| pg_error(format!("lock bulk tables for v37 migration: {e}")))?;

    let manifest_columns = table_columns(tx, "bulk_manifests").await?;
    let file_columns = table_columns(tx, "bulk_submit_files").await?;
    if manifest_columns.is_empty() || file_columns.is_empty() {
        return Err(pg_error(
            "bulk_manifests and bulk_submit_files must exist before v37".to_string(),
        ));
    }

    // Capture this before ALTER. Replaying an already committed v37 schema
    // must not reclassify records or overwrite its publication markers.
    let new_columns = [
        ("bulk_manifests", "published_token"),
        ("bulk_manifests", "publication_status"),
        ("bulk_manifests", "publication_error_message"),
        ("bulk_manifests", "publication_worker_id"),
        ("bulk_submit_files", "manifest_id"),
        ("bulk_submit_files", "publication_excluded_reason"),
    ];
    let classification_already_complete = new_columns.iter().all(|(table, column)| {
        let columns = match *table {
            "bulk_manifests" => &manifest_columns,
            _ => &file_columns,
        };
        columns.iter().any(|existing| existing == column)
    });

    let ddl = [
        "ALTER TABLE bulk_manifests ADD COLUMN IF NOT EXISTS published_token BIGINT",
        "ALTER TABLE bulk_manifests ADD COLUMN IF NOT EXISTS publication_status TEXT",
        "ALTER TABLE bulk_manifests ADD COLUMN IF NOT EXISTS publication_error_message TEXT",
        "ALTER TABLE bulk_manifests ADD COLUMN IF NOT EXISTS publication_worker_id TEXT",
        "ALTER TABLE bulk_submit_files ADD COLUMN IF NOT EXISTS manifest_id TEXT",
        "ALTER TABLE bulk_submit_files ADD COLUMN IF NOT EXISTS publication_excluded_reason TEXT",
    ];
    for sql in &ddl {
        tx.execute(*sql, &[])
            .await
            .map_err(|e| pg_error(format!("Migration v36->v37 failed: {}", e)))?;
    }

    if !classification_already_complete {
        let manifests = load_legacy_manifests(tx).await?;
        let files = load_legacy_files(tx).await?;
        for action in classify_legacy_publications(&manifests, &files) {
            match action {
                LegacyPublicationAction::Exclude { id, reason } => {
                    set_row_reason(tx, id, reason).await?;
                }
                LegacyPublicationAction::Assign { id, manifest_id } => {
                    set_manifest_file_identity(tx, id, &manifest_id).await?;
                }
                LegacyPublicationAction::Publish { manifest } => {
                    mark_manifest_publication(tx, &manifest).await?;
                }
            }
        }
    }

    let indexes = [
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_bulk_submit_files_artifact_null
         ON bulk_submit_files(
             tenant_id, submitter, submission_id, manifest_id, file_type,
             part_index, fencing_token
         )
         WHERE manifest_id IS NOT NULL
           AND publication_excluded_reason IS NULL
           AND resource_type IS NULL",
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_bulk_submit_files_artifact_not_null
         ON bulk_submit_files(
             tenant_id, submitter, submission_id, manifest_id, file_type,
             resource_type, part_index, fencing_token
         )
         WHERE manifest_id IS NOT NULL
           AND publication_excluded_reason IS NULL
           AND resource_type IS NOT NULL",
    ];
    for sql in &indexes {
        tx.execute(*sql, &[])
            .await
            .map_err(|e| pg_error(format!("create publication artifact index: {e}")))?;
    }

    set_schema_version(tx, 37).await?;
    Ok(())
}

async fn load_legacy_manifests(
    tx: &deadpool_postgres::Transaction<'_>,
) -> StorageResult<Vec<LegacyManifest>> {
    let rows = tx
        .query(
            "SELECT tenant_id, submitter, submission_id, manifest_id, manifest_url,
                    status, fencing_token
             FROM bulk_manifests
             ORDER BY tenant_id, submitter, submission_id, added_at, manifest_id",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("read legacy manifests: {e}")))?;
    rows.iter()
        .map(|row| {
            Ok(LegacyManifest {
                tenant_id: row.get(0),
                submitter: row.get(1),
                submission_id: row.get(2),
                manifest_id: row.get(3),
                manifest_url: row.get(4),
                status: row.get(5),
                fencing_token: row.get(6),
            })
        })
        .collect::<StorageResult<Vec<_>>>()
}

async fn load_legacy_files(
    tx: &deadpool_postgres::Transaction<'_>,
) -> StorageResult<Vec<LegacyFile>> {
    let rows = tx
        .query(
            "SELECT id, tenant_id, submitter, submission_id, manifest_url, file_type,
                    resource_type, part_index, fencing_token, file_path, line_count,
                    byte_count, count_severity
             FROM bulk_submit_files
             WHERE manifest_id IS NULL AND publication_excluded_reason IS NULL
             ORDER BY id",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("read legacy artifacts: {e}")))?;
    rows.iter()
        .map(|row| {
            let count_severity: Option<String> = row.get::<_, Option<String>>(12);
            let (count_severity, count_severity_invalid) = match count_severity {
                Some(text) => match serde_json::from_str::<Value>(&text) {
                    Ok(value) => (Some(value), false),
                    Err(_) => (Some(Value::String(text)), true),
                },
                None => (None, false),
            };
            Ok(LegacyFile {
                id: row.get(0),
                tenant_id: row.get(1),
                submitter: row.get(2),
                submission_id: row.get(3),
                metadata: crate::core::bulk_submit_legacy::LegacyArtifactMetadata {
                    manifest_url: row.get(4),
                    file_type: row.get(5),
                    resource_type: row.get(6),
                    part_index: i64::from(row.get::<_, i32>(7)),
                    file_path: row.get(9),
                    line_count: row.get(10),
                    byte_count: row.get(11),
                    count_severity,
                    count_severity_invalid,
                },
                fencing_token: row.get(8),
            })
        })
        .collect()
}

async fn set_row_reason(
    tx: &deadpool_postgres::Transaction<'_>,
    id: i64,
    reason: &str,
) -> StorageResult<()> {
    tx.execute(
        "UPDATE bulk_submit_files
         SET manifest_id = NULL, publication_excluded_reason = $2
         WHERE id = $1",
        &[&id, &reason],
    )
    .await
    .map_err(|e| pg_error(format!("classify artifact {id}: {e}")))?;
    Ok(())
}

async fn set_manifest_file_identity(
    tx: &deadpool_postgres::Transaction<'_>,
    id: i64,
    manifest_id: &str,
) -> StorageResult<()> {
    tx.execute(
        "UPDATE bulk_submit_files
         SET manifest_id = $2, publication_excluded_reason = NULL
         WHERE id = $1",
        &[&id, &manifest_id],
    )
    .await
    .map_err(|e| pg_error(format!("assign artifact {id}: {e}")))?;
    Ok(())
}

async fn mark_manifest_publication(
    tx: &deadpool_postgres::Transaction<'_>,
    manifest: &LegacyManifest,
) -> StorageResult<()> {
    // Failed legacy messages are unknowable, so publication_status is retained
    // without inventing publication_error_message. The NULL worker leaves the
    // marker unable to authorize a fresh publication replay.
    tx.execute(
        "UPDATE bulk_manifests
         SET published_token = $5,
             publication_status = $6,
             publication_error_message = NULL,
             publication_worker_id = NULL
         WHERE tenant_id = $1 AND submitter = $2 AND submission_id = $3
           AND manifest_id = $4
           AND published_token IS NULL
           AND publication_status IS NULL
           AND publication_error_message IS NULL
           AND publication_worker_id IS NULL",
        &[
            &manifest.tenant_id,
            &manifest.submitter,
            &manifest.submission_id,
            &manifest.manifest_id,
            &manifest.fencing_token,
            &manifest.status,
        ],
    )
    .await
    .map_err(|e| pg_error(format!("mark legacy publication: {e}")))?;
    Ok(())
}

/// v37 -> v38: types_done/types_total on bulk_export_jobs (#961).
///
/// The `current_type` column existed since v6 but nothing wrote it, so a
/// status poll could never name the resource type an export was currently
/// writing. `types_done`/`types_total` accompany it so the poll can also show
/// how far through the type list the worker is — both are `0` on a job the
/// worker has not yet started.
async fn migrate_v37_to_v38(client: &deadpool_postgres::Client) -> StorageResult<()> {
    let stmts = [
        "ALTER TABLE bulk_export_jobs ADD COLUMN IF NOT EXISTS types_done INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE bulk_export_jobs ADD COLUMN IF NOT EXISTS types_total INTEGER NOT NULL DEFAULT 0",
    ];

    for sql in stmts {
        client
            .execute(sql, &[])
            .await
            .map_err(|e| pg_error(format!("Migration v37->v38 failed: {}", e)))?;
    }

    Ok(())
}

/// v38 -> v39: bulk-submit progress that a re-walk cannot inflate (#1127).
///
/// `bulk_manifest_file_progress` keeps, per input file of a manifest, the
/// highest line whose entry has already been charged to the manifest's
/// counters. A worker that re-reads a file — after a lost lease, a reclaim or
/// a whole-file retry — re-ingests those lines but no longer adds them to
/// `total_entries` a second time, so the counters describe the manifest
/// rather than the sum over passes, and they still never move backwards
/// (#969). `skipped_entries` gives the submission summary a skip count without
/// scanning `bulk_entry_results`.
async fn migrate_v38_to_v39(client: &deadpool_postgres::Client) -> StorageResult<()> {
    let stmts = [
        "ALTER TABLE bulk_manifests ADD COLUMN IF NOT EXISTS skipped_entries INTEGER NOT NULL DEFAULT 0",
        "CREATE TABLE IF NOT EXISTS bulk_manifest_file_progress (
            tenant_id TEXT NOT NULL,
            submitter TEXT NOT NULL,
            submission_id TEXT NOT NULL,
            manifest_id TEXT NOT NULL,
            file_url TEXT NOT NULL,
            max_line BIGINT NOT NULL DEFAULT 0,
            total_entries BIGINT NOT NULL DEFAULT 0,
            processed_entries BIGINT NOT NULL DEFAULT 0,
            failed_entries BIGINT NOT NULL DEFAULT 0,
            skipped_entries BIGINT NOT NULL DEFAULT 0,
            PRIMARY KEY (tenant_id, submitter, submission_id, manifest_id, file_url),
            FOREIGN KEY (tenant_id, submitter, submission_id, manifest_id)
                REFERENCES bulk_manifests(tenant_id, submitter, submission_id, manifest_id)
                ON DELETE CASCADE
        )",
    ];

    for sql in stmts {
        client
            .execute(sql, &[])
            .await
            .map_err(|e| pg_error(format!("Migration v38->v39 failed: {}", e)))?;
    }

    Ok(())
}

/// v39 -> v40: `attempts` on `bulk_export_jobs` (#1041).
///
/// Counts how many times the job has been claimed by a worker. A job whose
/// lease expires mid-run is reclaimable, so without a count of past claims a
/// job that keeps dying the same way is handed to worker after worker forever,
/// never reaching a terminal state and never giving its tenant's concurrency
/// slot back. `claim_next` bumps the column on every claim and retires the job
/// once the count would exceed the configured cap.
async fn migrate_v39_to_v40(client: &deadpool_postgres::Client) -> StorageResult<()> {
    client
        .execute(
            "ALTER TABLE bulk_export_jobs ADD COLUMN IF NOT EXISTS attempts INTEGER NOT NULL DEFAULT 0",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Migration v39->v40 failed: {}", e)))?;

    Ok(())
}

/// v40 -> v41: `secondary_sync_failures` (#1334).
///
/// The durable "needs reindex" ledger for a composite whose secondary refused
/// a change this primary had already committed. One row per (tenant, resource,
/// secondary), so a repeat failure folds into the existing row instead of
/// growing the table; `last_failed_at` orders the repair queue.
async fn migrate_v40_to_v41(client: &deadpool_postgres::Client) -> StorageResult<()> {
    client
        .batch_execute(
            "CREATE TABLE IF NOT EXISTS secondary_sync_failures (
                tenant_id TEXT NOT NULL,
                resource_type TEXT NOT NULL,
                resource_id TEXT NOT NULL,
                backend_id TEXT NOT NULL,
                operation TEXT NOT NULL,
                first_failed_at TIMESTAMPTZ NOT NULL,
                last_failed_at TIMESTAMPTZ NOT NULL,
                last_error TEXT NOT NULL,
                attempts BIGINT NOT NULL DEFAULT 0,
                PRIMARY KEY (tenant_id, resource_type, resource_id, backend_id)
            );
            CREATE INDEX IF NOT EXISTS idx_secondary_sync_failures_queue
                ON secondary_sync_failures (last_failed_at);",
        )
        .await
        .map_err(|e| pg_error(format!("Migration v40->v41 failed: {}", e)))?;

    Ok(())
}

/// v41 -> v42: indexable bare-id reference lookup (#1414).
///
/// A bare logical id (`Observation?patient=<id>`) matched as
/// `value_reference = $n OR value_reference LIKE '%/<id>'`. The leading-wildcard
/// LIKE is not sargable in any operator class and poisons the OR, so the
/// planner scans the whole `(tenant_id, resource_type, param_name)` slice.
/// Storing the match differently needs no new column and no backfill: the
/// target id is already in every row as the last `/`-delimited segment of
/// `value_reference` (the version-agnostic base since v33), so an expression
/// index on [`REFERENCE_TARGET_ID_EXPR`] turns the bare-id predicate into one
/// equality seek while `Type/id` keeps using `idx_search_reference_pattern`.
///
/// ## Lock / cost / recovery
///
/// Plain (non-concurrent) `CREATE INDEX` runs inside the migration transaction.
/// It takes a `SHARE` lock on `search_index`, which permits reads but blocks
/// inserts, updates, and deletes until the build commits. The advisory lock
/// serializes schema migration across HFS instances; it does not stop other
/// instances from writing application data. Operators must therefore budget a
/// write pause for the build.
///
/// Build time and temporary and durable disk use scale with the number of
/// reference rows. The partial predicate keeps non-reference rows out of the
/// btree, and no column or backfill is needed. After migration, inserts of
/// reference rows add one btree entry. Updates and reindexing, which delete and
/// insert search rows, also maintain the index. `CONCURRENTLY` is unusable here
/// because it cannot run in this transaction. A mid-build death can also leave
/// an invalid index that a later `IF NOT EXISTS` would skip; see the v15 and v19
/// notes.
///
/// The v42 marker is written in the same transaction as the index. A failure
/// before commit rolls both changes back, so the next startup retries the whole
/// migration. A failure in the best-effort `ANALYZE` below only warns and does
/// not revert v42.
///
/// `SET LOCAL statement_timeout = 0` guards the migration transaction against a
/// deployment-wide statement timeout that would otherwise kill a minutes-long
/// index build on a production-sized `search_index`. The post-commit `ANALYZE`
/// has a separate bounded timeout because startup must not wait on it forever.
async fn migrate_v41_to_v42(client: &mut deadpool_postgres::Client) -> StorageResult<()> {
    let tx = client
        .transaction()
        .await
        .map_err(|e| pg_error(format!("begin v42 migration: {e}")))?;
    tx.execute("SET LOCAL statement_timeout = 0", &[])
        .await
        .map_err(|e| pg_error(format!("disable statement timeout for v42 migration: {e}")))?;
    let create_index = format!(
        "CREATE INDEX idx_search_reference_target_id \
         ON search_index (tenant_id, resource_type, param_name, ({expr})) \
         WHERE value_reference IS NOT NULL",
        expr = REFERENCE_TARGET_ID_EXPR,
    );
    tx.execute(create_index.as_str(), &[])
        .await
        .map_err(|e| pg_error(format!("Migration v41->v42 failed: {e}")))?;
    set_schema_version(&tx, 42).await?;
    tx.commit()
        .await
        .map_err(|e| pg_error(format!("commit v42 migration: {e}")))?;

    // Best-effort statistics so the planner prices the new index from the
    // start. A separate transaction: v42 is already committed, and an ANALYZE
    // failure must not revert it.
    if let Err(e) =
        analyze_search_index_with_timeout(client, post_migration_analyze_timeout()).await
    {
        tracing::warn!(
            "Migration v41->v42: optional ANALYZE failed ({e}); plans may use default estimates until autovacuum runs"
        );
    }

    Ok(())
}

/// The instant `value_date_end` stores for an open-ended `Period` and clamps
/// every other end to: [`open_end`](crate::search::open_end) at microsecond
/// resolution, the last instant the shared date layer supports.
const OPEN_END_SQL: &str = "TIMESTAMPTZ '9999-12-31 23:59:59.999999+00'";

/// v42 -> v43: store every date as a range `[value_date, value_date_end)`
/// (#1391).
///
/// A `Period` used to be indexed as two unrelated rows, one per bound, and each
/// search prefix was decided per row: `date=2020` matched a period that only
/// started or ended in 2020, `sa2020` matched on the end alone, and an
/// open-ended period was a single instant. The writer now stores one row per
/// date value carrying both bounds — a point covers one unit of its own
/// precision, a `Period` runs to the end of its `end`, and an open end is
/// stored as the supported limit ([`OPEN_END_SQL`], or year 1 for a missing
/// start) rather than `NULL`, so `NULL` keeps meaning "no row".
///
/// ## Backfill
///
/// Every existing date row gets the end of its own precision, computed in UTC
/// so the session `TimeZone` cannot move a month or day boundary. That is
/// exact for every point value. It is **not** a repair of `Period`s: those rows
/// were written as two points and stay two points until the resource is
/// re-extracted — run `$reindex` after upgrading to index them as ranges. A
/// fraction-of-a-second value was recorded as `millisecond` whatever its
/// length, so its backfilled end is one millisecond on. Rows without a
/// precision (composite components, which are compared as points on
/// `value_date` alone) get one microsecond.
///
/// ## Indexes
///
/// - `idx_search_date` and `idx_search_date_recent` carry `value_date_end` in
///   their payload, so the end filter of `eq`/`eb`/`ne` stays index-only on the
///   value-first seek and on the fast path's recent-first scan.
/// - `idx_search_date_end` is new, keyed on the end: `gt` is `value_date_end >
///   x` with no bound on the start, and without it a sparse or empty `gt` (the
///   benchmark's `date=gt2070-01-01`) would walk the whole parameter slice
///   instead of seeking — see `open_range_needs_empty_guard` in `search_impl.rs`
///   for why that matters. It is partial on `value_date_end IS NOT NULL`, not
///   on `value_date`: the emitted `gt` predicate is `value_date_end > $n` and
///   nothing else, which implies the former and not the latter, and PostgreSQL
///   only uses a partial index whose predicate the query implies. Keyed on
///   `value_date`, the index was never chosen (`idx_scan = 0`) and `gt` fell
///   back to a sequential scan of the whole table (measured: 600k date rows,
///   sparse `gt`, 40 ms -> 0.1 ms with the fix).
/// - A multivariate statistic on the end mirrors v16's on `value_date`.
///
/// ## Lock / cost / recovery
///
/// Unlike v42, this step is not one transaction, because a single transaction
/// would hold the `ACCESS EXCLUSIVE` lock of `ADD COLUMN` until commit: every
/// read and write on `search_index` would wait for the whole backfill and the
/// index builds (measured: 128 s of blocked writes on 2M date rows). It runs
/// in autocommit, on the connection that holds the migration advisory lock,
/// as these steps, each safe to repeat:
///
/// 1. One short transaction: `ADD COLUMN IF NOT EXISTS` and `CREATE STATISTICS
///    IF NOT EXISTS`. Short transactions run with a 2 s `lock_timeout` and are
///    retried, so the `ACCESS EXCLUSIVE` request never queues, and blocks
///    everything behind it, for long.
/// 2. The backfill, in committed batches of [`DATE_END_BACKFILL_BLOCKS`] heap
///    blocks selected by `ctid` range (the table has no key since v23, and a
///    `LIMIT` over the `value_date_end IS NULL` predicate would rescan the
///    rows already filled on every batch). Only `value_date_end IS NULL` rows
///    are touched, so a crash resumes where it stopped. Writers are not blocked.
///    Each batch is a TID range scan of its own blocks, which needs PostgreSQL
///    14; on 13 it is a sequential scan of the whole table (measured on 13.23:
///    one 2,000-block batch read all 26,626 blocks), so the backfill would be
///    quadratic. There is no fallback: 13 cannot run v42 either, and startup
///    refuses it before any step ([`MIN_SERVER_VERSION_NUM`]).
/// 3. Each index is built `CONCURRENTLY` under a temporary name, then swapped
///    in by a short transaction (`DROP` the old one, `RENAME` the new), so date
///    searches are never without an index. An index already in its final shape
///    is left alone ([`date_index_state`]); an interrupted build leaves an
///    invalid temporary index that is dropped and rebuilt.
/// 4. A final sweep of rows whose end is still `NULL`: rows moved into blocks
///    already passed, or written during the builds by an instance that has not
///    been upgraded yet.
///
/// The marker is stamped by the common loop only after all of this returns, so
/// a failure at any point leaves the database at v42 and the next startup
/// resumes. The concurrent builds wait for every older transaction in the
/// database (a long export delays startup) and block other DDL and `VACUUM` on
/// `search_index` while they run. The session `statement_timeout` is set to 0
/// for the whole step and restored with `set_config`, not `RESET`, so a value
/// set before startup survives. The best-effort `ANALYZE` runs last, in a
/// transaction of its own bounded by [`POST_MIGRATION_ANALYZE_TIMEOUT`]; if it
/// fails or times out, the step still succeeds and is stamped, a warning says
/// autovacuum will fill in the statistics, and the session keeps its own
/// `statement_timeout`.
async fn migrate_v42_to_v43(client: &mut deadpool_postgres::Client) -> StorageResult<()> {
    let previous_timeout: String = client
        .query_one("SELECT current_setting('statement_timeout')", &[])
        .await
        .map_err(|e| {
            pg_error(format!(
                "Migration v42->v43 failed: read statement_timeout: {e}"
            ))
        })?
        .get(0);
    client
        .batch_execute("SET statement_timeout = 0")
        .await
        .map_err(|e| {
            pg_error(format!(
                "Migration v42->v43 failed: disable statement_timeout: {e}"
            ))
        })?;
    let result = rebuild_date_range_ends(client).await;
    let restore = client
        .execute(
            "SELECT set_config('statement_timeout', $1, false)",
            &[&previous_timeout],
        )
        .await;
    if let Err(error) = result {
        if let Err(restore_error) = restore {
            tracing::warn!(%restore_error, "Could not restore statement_timeout after v43 failure");
        }
        return Err(error);
    }
    restore.map_err(|e| {
        pg_error(format!(
            "Migration v42->v43 failed: restore statement_timeout: {e}"
        ))
    })?;

    if let Err(e) =
        analyze_search_index_with_timeout(client, post_migration_analyze_timeout()).await
    {
        tracing::warn!(
            "Migration v42->v43: optional ANALYZE failed ({e}); the planner has no statistics on value_date_end until autovacuum analyzes search_index"
        );
    }

    Ok(())
}

/// Heap blocks (8 KiB each) per committed batch of the v43 backfill.
const DATE_END_BACKFILL_BLOCKS: u64 = 2_000;

/// Rows per statement of the v43 final sweep.
const DATE_END_SWEEP_ROWS: u64 = 10_000;

/// A date index v43 installs: `create` is what follows `ON search_index` in the
/// `CREATE INDEX`, `definition` the same as `pg_get_indexdef` prints it.
struct DateIndexSpec {
    name: &'static str,
    temp_name: &'static str,
    create: &'static str,
    definition: &'static str,
}

const DATE_END_INDEXES: [DateIndexSpec; 3] = [
    DateIndexSpec {
        name: "idx_search_date",
        temp_name: "idx_search_date_v43_new",
        create: "(tenant_id, resource_type, param_name, value_date)
                 INCLUDE (resource_id, last_updated, value_date_end)
                 WHERE value_date IS NOT NULL",
        definition: "USING btree (tenant_id, resource_type, param_name, value_date) INCLUDE (resource_id, last_updated, value_date_end) WHERE (value_date IS NOT NULL)",
    },
    DateIndexSpec {
        name: "idx_search_date_recent",
        temp_name: "idx_search_date_recent_v43_new",
        create: "(tenant_id, resource_type, param_name, last_updated DESC, resource_id ASC)
                 INCLUDE (value_date, value_date_end)
                 WHERE value_date IS NOT NULL",
        definition: "USING btree (tenant_id, resource_type, param_name, last_updated DESC, resource_id) INCLUDE (value_date, value_date_end) WHERE (value_date IS NOT NULL)",
    },
    DateIndexSpec {
        name: "idx_search_date_end",
        temp_name: "idx_search_date_end_v43_new",
        create: "(tenant_id, resource_type, param_name, value_date_end)
                 INCLUDE (resource_id, last_updated)
                 WHERE value_date_end IS NOT NULL",
        definition: "USING btree (tenant_id, resource_type, param_name, value_date_end) INCLUDE (resource_id, last_updated) WHERE (value_date_end IS NOT NULL)",
    },
];

async fn rebuild_date_range_ends(client: &mut deadpool_postgres::Client) -> StorageResult<()> {
    run_short_ddl(
        client,
        "v42->v43",
        "add value_date_end",
        &[
            "ALTER TABLE search_index ADD COLUMN IF NOT EXISTS value_date_end TIMESTAMPTZ",
            "CREATE STATISTICS IF NOT EXISTS stx_search_type_param_date_end (mcv, dependencies)
             ON resource_type, param_name, value_date_end FROM search_index",
        ],
    )
    .await?;
    backfill_date_range_ends(client, DATE_END_BACKFILL_BLOCKS).await?;
    for spec in &DATE_END_INDEXES {
        rebuild_date_index(client, spec, "v42->v43").await?;
    }
    sweep_date_range_ends(client).await
}

/// Runs `statements` in one short transaction with a bounded `lock_timeout`,
/// retrying while the lock is not available.
async fn run_short_ddl(
    client: &mut deadpool_postgres::Client,
    migration: &str,
    what: &str,
    statements: &[&str],
) -> StorageResult<()> {
    const ATTEMPTS: u32 = 60;
    for attempt in 1..=ATTEMPTS {
        let outcome: Result<(), tokio_postgres::Error> = async {
            let tx = client.transaction().await?;
            tx.batch_execute("SET LOCAL lock_timeout = '2s'").await?;
            for sql in statements {
                tx.batch_execute(sql).await?;
            }
            tx.commit().await
        }
        .await;
        match outcome {
            Ok(()) => return Ok(()),
            Err(e)
                if e.code() == Some(&tokio_postgres::error::SqlState::LOCK_NOT_AVAILABLE)
                    && attempt < ATTEMPTS =>
            {
                tracing::warn!(
                    "Migration {migration}: waiting for a lock ({what}), attempt {attempt}"
                );
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Err(e) => {
                return Err(pg_error(format!(
                    "Migration {migration} failed ({what}): {e}"
                )));
            }
        }
    }
    unreachable!("the last attempt returns")
}

/// The `SET` list shared by every backfill statement: the end of the row's own
/// precision, computed in UTC, clamped to the supported range.
fn date_range_end_set_sql() -> String {
    let utc_plus = |interval: &str| {
        format!("(value_date AT TIME ZONE 'UTC' + INTERVAL '{interval}') AT TIME ZONE 'UTC'")
    };
    format!(
        "UPDATE search_index SET value_date_end = LEAST(
             CASE value_date_precision
                 WHEN 'year' THEN {year}
                 WHEN 'month' THEN {month}
                 WHEN 'day' THEN {day}
                 WHEN 'hour' THEN {hour}
                 WHEN 'minute' THEN {minute}
                 WHEN 'second' THEN {second}
                 WHEN 'millisecond' THEN {millisecond}
                 ELSE value_date + INTERVAL '1 microsecond'
             END,
             {open_end})
         WHERE value_date IS NOT NULL AND value_date_end IS NULL",
        year = utc_plus("1 year"),
        month = utc_plus("1 month"),
        day = utc_plus("1 day"),
        hour = utc_plus("1 hour"),
        minute = utc_plus("1 minute"),
        second = utc_plus("1 second"),
        millisecond = utc_plus("1 millisecond"),
        open_end = OPEN_END_SQL,
    )
}

/// Backfills the rows of `block_count` heap blocks starting at `first_block`,
/// as one committed statement. Returns the number of rows filled.
async fn backfill_date_range_end_batch(
    client: &deadpool_postgres::Client,
    first_block: u64,
    block_count: u64,
) -> StorageResult<u64> {
    let sql = format!(
        "{} AND ctid >= '({first_block},0)'::tid AND ctid < '({},0)'::tid",
        date_range_end_set_sql(),
        first_block + block_count,
    );
    client
        .execute(sql.as_str(), &[])
        .await
        .map_err(|e| pg_error(format!("Migration v42->v43 failed (backfill): {e}")))
}

async fn backfill_date_range_ends(
    client: &deadpool_postgres::Client,
    blocks_per_batch: u64,
) -> StorageResult<()> {
    let mut first_block = 0_u64;
    loop {
        // Re-read the size: the table can grow while the backfill runs, and
        // the blocks past the end of an earlier pass are the sweep's business
        // only if they were already filled.
        let blocks: i64 = client
            .query_one(
                "SELECT pg_relation_size('search_index') / current_setting('block_size')::bigint",
                &[],
            )
            .await
            .map_err(|e| pg_error(format!("Migration v42->v43 failed (table size): {e}")))?
            .get(0);
        if first_block >= blocks.max(0) as u64 {
            return Ok(());
        }
        backfill_date_range_end_batch(client, first_block, blocks_per_batch).await?;
        first_block += blocks_per_batch;
    }
}

/// Fills whatever the block pass missed, in committed batches, until no row
/// with a date and no end is left.
async fn sweep_date_range_ends(client: &deadpool_postgres::Client) -> StorageResult<()> {
    let sql = format!(
        "{} AND ctid = ANY (ARRAY(
             SELECT ctid FROM search_index
             WHERE value_date IS NOT NULL AND value_date_end IS NULL
             LIMIT {DATE_END_SWEEP_ROWS}))",
        date_range_end_set_sql(),
    );
    loop {
        let filled = client
            .execute(sql.as_str(), &[])
            .await
            .map_err(|e| pg_error(format!("Migration v42->v43 failed (sweep): {e}")))?;
        if filled == 0 {
            return Ok(());
        }
    }
}

/// `Some(true)`: `name` is a valid, ready btree index on `search_index` with
/// exactly the `definition` tail. `Some(false)`: an index of that name that is
/// invalid or has another shape. `None`: no such relation. A relation of that
/// name that is not an index on `search_index` is an error.
async fn date_index_state(
    client: &deadpool_postgres::Client,
    name: &str,
    definition: &str,
) -> StorageResult<Option<bool>> {
    let failed = |e: &dyn std::fmt::Display| {
        pg_error(format!("Migration v42->v43 failed (inspect {name}): {e}"))
    };
    let Some(row) = client
        .query_opt(
            "SELECT c.relkind::text,
                    i.indrelid = 'search_index'::regclass,
                    i.indisvalid AND i.indisready AND i.indislive,
                    CASE WHEN c.relkind = 'i' THEN pg_get_indexdef(c.oid) END
             FROM pg_class c
             JOIN pg_namespace n ON n.oid = c.relnamespace
             LEFT JOIN pg_index i ON i.indexrelid = c.oid
             WHERE n.nspname = current_schema() AND c.relname = $1",
            &[&name],
        )
        .await
        .map_err(|e| failed(&e))?
    else {
        return Ok(None);
    };
    let relkind: String = row.get(0);
    let on_search_index: Option<bool> = row.get(1);
    if relkind != "i" || on_search_index != Some(true) {
        return Err(failed(
            &"a relation of that name exists and is not an index on search_index",
        ));
    }
    let usable: bool = row.get(2);
    let indexdef: String = row.get(3);
    Ok(Some(usable && indexdef.ends_with(definition)))
}

/// Builds `spec` concurrently under its temporary name and swaps it in.
async fn rebuild_date_index(
    client: &mut deadpool_postgres::Client,
    spec: &DateIndexSpec,
    label: &str,
) -> StorageResult<()> {
    let failed = |e: &dyn std::fmt::Display| {
        pg_error(format!(
            "Migration {label} failed (index {}): {e}",
            spec.name
        ))
    };
    if date_index_state(client, spec.name, spec.definition).await? == Some(true) {
        return Ok(());
    }
    // The server's message, which `tokio_postgres::Error`'s `Display` omits.
    let detail = |e: &tokio_postgres::Error| match e.as_db_error() {
        Some(db) => format!("{e}: {}", db.message()),
        None => e.to_string(),
    };
    // One statement per batch: a multi-statement string is an implicit
    // transaction, which `CONCURRENTLY` rejects.
    if date_index_state(client, spec.temp_name, spec.definition).await? != Some(true) {
        client
            .batch_execute(&format!(
                "DROP INDEX CONCURRENTLY IF EXISTS {}",
                spec.temp_name
            ))
            .await
            .map_err(|e| failed(&detail(&e)))?;
        let build = client
            .batch_execute(&format!(
                "CREATE INDEX CONCURRENTLY {} ON search_index {}",
                spec.temp_name, spec.create
            ))
            .await;
        if let Err(error) = build {
            // The failed build leaves an invalid index that every write still
            // maintains; drop it now if possible, the retry repairs it otherwise.
            if let Err(drop_error) = client
                .batch_execute(&format!(
                    "DROP INDEX CONCURRENTLY IF EXISTS {}",
                    spec.temp_name
                ))
                .await
            {
                tracing::warn!(%drop_error, "Could not drop the invalid {}", spec.temp_name);
            }
            return Err(failed(&detail(&error)));
        }
        if date_index_state(client, spec.temp_name, spec.definition).await? != Some(true) {
            return Err(failed(&format!(
                "{} is not a usable index after the build",
                spec.temp_name
            )));
        }
    }
    run_short_ddl(
        client,
        "v42->v43",
        spec.name,
        &[
            &format!("DROP INDEX IF EXISTS {}", spec.name),
            &format!("ALTER INDEX {} RENAME TO {}", spec.temp_name, spec.name),
        ],
    )
    .await?;
    match date_index_state(client, spec.name, spec.definition).await? {
        Some(true) => Ok(()),
        state => Err(failed(&format!(
            "not a usable index after the swap ({state:?})"
        ))),
    }
}

/// Best-effort `ANALYZE search_index` after a migration's index build. The
/// errors carry the server's message, so the caller's warning can say the
/// `ANALYZE` was cancelled by its timeout rather than only "db error".
async fn analyze_search_index_with_timeout(
    client: &mut deadpool_postgres::Client,
    timeout: &str,
) -> StorageResult<()> {
    let failed = |step: &str, e: tokio_postgres::Error| match e.as_db_error() {
        Some(db) => pg_error(format!("{step}: {e}: {}", db.message())),
        None => pg_error(format!("{step}: {e}")),
    };
    let tx = client
        .transaction()
        .await
        .map_err(|e| failed("begin post-migration analyze", e))?;
    tx.query_one(
        "SELECT set_config('statement_timeout', $1, true)",
        &[&timeout],
    )
    .await
    .map_err(|e| failed("set timeout for post-migration analyze", e))?;
    tx.execute("ANALYZE search_index", &[])
        .await
        .map_err(|e| failed("analyze search_index after migration", e))?;
    tx.commit()
        .await
        .map_err(|e| failed("commit post-migration analyze", e))
}

/// v43 -> v44: add `login_sessions`, the web UI's interactive login sessions
/// and the logins still pending at the identity provider (#1481). One JSONB
/// document per opaque id with a monotonic `version` for conditional writes,
/// so a session established on one node resolves on every other and outlives
/// a restart. `kind` keeps sessions and pending logins apart; `expires_at`
/// drives the sweep. Independent of the FHIR `resources` table, like
/// `user_settings`.
///
/// Runs in its own transaction with `SET LOCAL statement_timeout = 0` and
/// writes the v44 marker inside it, like v42: a deployment-wide statement
/// timeout must not be able to cut a migration's DDL short, the setting
/// reverts at commit, and a failure rolls the table and the marker back
/// together so the next startup retries the whole step.
async fn migrate_v43_to_v44(client: &mut deadpool_postgres::Client) -> StorageResult<()> {
    let tx = client
        .transaction()
        .await
        .map_err(|e| pg_error(format!("begin v44 migration: {e}")))?;
    tx.execute("SET LOCAL statement_timeout = 0", &[])
        .await
        .map_err(|e| pg_error(format!("disable statement timeout for v44 migration: {e}")))?;
    tx.batch_execute(
        "CREATE TABLE IF NOT EXISTS login_sessions (
            id         TEXT PRIMARY KEY,
            kind       TEXT NOT NULL,
            data       JSONB NOT NULL,
            version    BIGINT NOT NULL DEFAULT 1,
            expires_at TIMESTAMPTZ NOT NULL,
            updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
        );
        CREATE INDEX IF NOT EXISTS idx_login_sessions_expires
            ON login_sessions (expires_at);",
    )
    .await
    .map_err(|e| pg_error(format!("Migration v43->v44 failed: {e}")))?;
    set_schema_version(&tx, 44).await?;
    tx.commit()
        .await
        .map_err(|e| pg_error(format!("commit v44 migration: {e}")))?;
    Ok(())
}

/// v44 -> v45: provide a stable expression for patient compartment candidates.
///
/// The index is installed separately after this transaction. Building it inside
/// the migration would hold a write-blocking table lock for the entire scan of
/// `resources`; it must use `CREATE INDEX CONCURRENTLY` in autocommit mode.
async fn migrate_v44_to_v45(client: &mut deadpool_postgres::Client) -> StorageResult<()> {
    let tx = client
        .transaction()
        .await
        .map_err(|e| pg_error(format!("begin v45 migration: {e}")))?;
    tx.execute("SET LOCAL statement_timeout = 0", &[])
        .await
        .map_err(|e| pg_error(format!("disable statement timeout for v45 migration: {e}")))?;
    tx.batch_execute(
        "CREATE OR REPLACE FUNCTION hfs_patient_references_v1(resource jsonb)
         RETURNS text[]
         LANGUAGE sql IMMUTABLE PARALLEL SAFE
         AS $function$
             SELECT COALESCE(array_agg(DISTINCT patient_ref ORDER BY patient_ref), ARRAY[]::text[])
             FROM (
                 SELECT split_part(reference #>> '{}', '/_history/', 1) AS patient_ref
                 FROM jsonb_path_query(resource, '$.**.reference') AS refs(reference)
             ) AS extracted
             WHERE patient_ref LIKE 'Patient/%'
         $function$;",
    )
    .await
    .map_err(|e| pg_error(format!("Migration v44->v45 failed: {e}")))?;
    set_schema_version(&tx, 45).await?;
    tx.commit()
        .await
        .map_err(|e| pg_error(format!("commit v45 migration: {e}")))?;
    Ok(())
}

/// v45 -> v46: `completed` on `bulk_manifest_file_progress` (#1610).
///
/// Set once the worker walked the file's stream to its end, so a reclaimed
/// manifest skips the file instead of re-walking it from the top. A file that
/// failed part-way keeps `FALSE` and is walked again.
async fn migrate_v45_to_v46(client: &deadpool_postgres::Client) -> StorageResult<()> {
    client
        .execute(
            "ALTER TABLE bulk_manifest_file_progress
             ADD COLUMN IF NOT EXISTS completed BOOLEAN NOT NULL DEFAULT FALSE",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Migration v45->v46 failed: {e}")))?;
    Ok(())
}

/// v46 -> v47: `idx_resources_reindex_id`, the id-range `$reindex` walk's
/// index (#1767).
///
/// A ranged `$reindex` (`idStart` / `idEnd`, #1739) walks one type's live
/// resources in id order, with the range and the cursor as bounds of an index
/// rather than filters over the whole type. The primary key would serve that,
/// except that `resources.id` compares in the database's collation, and a
/// locale collation (`en_US.UTF-8`, the `postgres` image's default) ignores
/// `-` and `.` and folds case at the first level. The range contract is byte
/// order, as on SQLite, MongoDB, Elasticsearch and in Rust, so the walk
/// compares `id COLLATE "C"`, which needs its own index.
///
/// Measured on PostgreSQL 16 over 1M random-UUID resources of one type: 83 MB
/// next to a 977 MB heap and a 108 MB primary key, built in about a second,
/// and about 2 µs added per inserted row. It is partial on live rows, as the
/// walk reads only those, so the new row version a soft delete writes adds no
/// entry to it.
async fn migrate_v46_to_v47(client: &mut deadpool_postgres::Client) -> StorageResult<()> {
    let tx = client
        .transaction()
        .await
        .map_err(|e| pg_error(format!("begin v47 migration: {e}")))?;
    tx.execute("SET LOCAL statement_timeout = 0", &[])
        .await
        .map_err(|e| pg_error(format!("disable statement timeout for v47 migration: {e}")))?;
    tx.batch_execute(
        "CREATE INDEX IF NOT EXISTS idx_resources_reindex_id
         ON resources (tenant_id, resource_type, id COLLATE \"C\")
         WHERE is_deleted = FALSE",
    )
    .await
    .map_err(|e| pg_error(format!("Migration v46->v47 failed: {e}")))?;
    set_schema_version(&tx, 47).await?;
    tx.commit()
        .await
        .map_err(|e| pg_error(format!("commit v47 migration: {e}")))?;
    Ok(())
}

/// v47 -> v48: nullable component ordinals for unfolded composite rows.
/// Existing positions cannot be reconstructed from the old index alone.
async fn migrate_v47_to_v48(client: &mut deadpool_postgres::Client) -> StorageResult<()> {
    let tx = client
        .transaction()
        .await
        .map_err(|e| pg_error(format!("begin v48 migration: {e}")))?;
    tx.execute("SET LOCAL statement_timeout = 0", &[])
        .await
        .map_err(|e| pg_error(format!("disable statement timeout for v48 migration: {e}")))?;
    tx.batch_execute(
        "ALTER TABLE search_index ADD COLUMN IF NOT EXISTS composite_slot INTEGER;
         CREATE INDEX IF NOT EXISTS idx_search_contained_composite_legacy
         ON search_index (tenant_id, contained_type, param_name)
         WHERE is_contained = TRUE AND composite_group IS NOT NULL AND composite_slot IS NULL",
    )
    .await
    .map_err(|e| pg_error(format!("Migration v47->v48 failed: {e}")))?;
    set_schema_version(&tx, 48).await?;
    tx.commit()
        .await
        .map_err(|e| pg_error(format!("commit v48 migration: {e}")))?;
    Ok(())
}

/// The partial index v49 adds (and v60 widens) for live-resource counts:
/// cross-tenant [`PostgresBackend::COUNT_BY_TENANT_SQL`](super::PostgresBackend::COUNT_BY_TENANT_SQL)
/// and per-type / per-version `_summary=count` queries.
const LIVE_TENANT_COUNT_INDEX_NAME: &str = "idx_resources_live_tenant";

/// Temporary index name used by [`migrate_v59_to_v60`] so the existing v49
/// index stays online while the widened v60 index is built `CONCURRENTLY`.
const LIVE_TENANT_COUNT_INDEX_V60_TEMP_NAME: &str = "idx_resources_live_tenant_v60";

/// Whether `index_name` exists in the current schema with exactly the v60
/// shape: a valid, ready, live, non-unique btree on
/// `resources (tenant_id, fhir_version, resource_type)` in each column's
/// native collation, with no expression and the predicate `is_deleted = false`.
/// `None` means no index of that name on `resources` in the current schema;
/// `Some(false)` means one exists on `resources` but is invalid or has another
/// shape (such as v49's single-column `(tenant_id)` index or an interrupted
/// concurrent build).
async fn live_tenant_count_index_v60_state(
    client: &deadpool_postgres::Client,
    index_name: &str,
) -> StorageResult<Option<bool>> {
    let row = client
        .query_opt(
            "SELECT COALESCE(i.indisvalid AND i.indisready AND i.indislive
                    AND am.amname = 'btree'
                    AND NOT i.indisunique
                    AND i.indnatts = 3
                    AND i.indexprs IS NULL
                    AND i.indkey[0] = a_tenant.attnum
                    AND i.indcollation[0] = a_tenant.attcollation
                    AND i.indkey[1] = a_ver.attnum
                    AND i.indcollation[1] = a_ver.attcollation
                    AND i.indkey[2] = a_type.attnum
                    AND i.indcollation[2] = a_type.attcollation
                    AND replace(replace(pg_get_expr(i.indpred, i.indrelid), '(', ''), ')', '')
                        = 'is_deleted = false', FALSE)
             FROM pg_class c
             JOIN pg_namespace n ON n.oid = c.relnamespace
             JOIN pg_index i ON i.indexrelid = c.oid
             JOIN pg_am am ON am.oid = c.relam
             JOIN pg_attribute a_tenant ON a_tenant.attrelid = i.indrelid AND a_tenant.attname = 'tenant_id'
             JOIN pg_attribute a_ver ON a_ver.attrelid = i.indrelid AND a_ver.attname = 'fhir_version'
             JOIN pg_attribute a_type ON a_type.attrelid = i.indrelid AND a_type.attname = 'resource_type'
             WHERE n.nspname = current_schema()
               AND c.relname = $1
               AND i.indrelid = 'resources'::regclass",
            &[&index_name],
        )
        .await
        .map_err(|e| pg_error(format!("inspect live tenant count index ({index_name}): {e}")))?;
    Ok(row.map(|r| r.get(0)))
}

/// Checks whether [`LIVE_TENANT_COUNT_INDEX_NAME`] exists with the current
/// (v60) shape.
async fn live_tenant_count_index_state(
    client: &deadpool_postgres::Client,
) -> StorageResult<Option<bool>> {
    live_tenant_count_index_v60_state(client, LIVE_TENANT_COUNT_INDEX_NAME).await
}

/// Returns an error if a relation named `name` exists in the current schema
/// and is NOT an index on `resources` (for example a same-named table).
async fn reject_non_resources_index_collision(
    client: &deadpool_postgres::Client,
    name: &str,
    label: &str,
) -> StorageResult<()> {
    let row = client
        .query_opt(
            "SELECT c.relkind::text, i.indrelid = 'resources'::regclass
             FROM pg_class c
             JOIN pg_namespace n ON n.oid = c.relnamespace
             LEFT JOIN pg_index i ON i.indexrelid = c.oid
             WHERE n.nspname = current_schema() AND c.relname = $1",
            &[&name],
        )
        .await
        .map_err(|e| pg_error(format!("Migration {label} failed (inspect {name}): {e}")))?;
    if let Some(row) = row {
        let relkind: String = row.get(0);
        let on_resources: Option<bool> = row.get(1);
        if relkind != "i" || on_resources != Some(true) {
            return Err(pg_error(format!(
                "Migration {label} failed: relation '{name}' already exists and is not an index on resources"
            )));
        }
    }
    Ok(())
}

/// v48 -> v49: `idx_resources_live_tenant` for live-resource counts (#1911).
///
/// Originally built as `(tenant_id) WHERE is_deleted = FALSE`; as of v60 this
/// step directly builds the widened `(tenant_id, fhir_version, resource_type)`
/// shape so fresh databases and upgrades from <= v48 avoid building the narrow
/// index only to immediately rebuild it in [`migrate_v59_to_v60`]. Databases
/// already at v49..v59 are upgraded online by [`migrate_v59_to_v60`].
async fn migrate_v48_to_v49(client: &deadpool_postgres::Client) -> StorageResult<()> {
    let failed = |e: &dyn std::fmt::Display| pg_error(format!("Migration v48->v49 failed: {e}"));
    let must_drop = match live_tenant_count_index_state(client)
        .await
        .map_err(|e| failed(&e))?
    {
        Some(true) => return Ok(()),
        Some(false) => {
            tracing::warn!("Rebuilding unusable {LIVE_TENANT_COUNT_INDEX_NAME}");
            true
        }
        None => false,
    };

    let previous_timeout: String = client
        .query_one("SELECT current_setting('statement_timeout')", &[])
        .await
        .map_err(|e| failed(&format!("read statement_timeout: {e}")))?
        .get(0);
    client
        .batch_execute("SET statement_timeout = 0")
        .await
        .map_err(|e| failed(&format!("disable statement_timeout: {e}")))?;
    // One statement per batch: a multi-statement string is an implicit
    // transaction, which `CONCURRENTLY` rejects.
    let build = async {
        if must_drop {
            client
                .batch_execute(&format!(
                    "DROP INDEX CONCURRENTLY IF EXISTS {LIVE_TENANT_COUNT_INDEX_NAME}"
                ))
                .await?;
        }
        // No `IF NOT EXISTS`: a same-named relation that is not this index
        // must fail the step rather than be taken for it.
        client
            .batch_execute(&format!(
                "CREATE INDEX CONCURRENTLY {LIVE_TENANT_COUNT_INDEX_NAME}
                 ON resources (tenant_id, fhir_version, resource_type)
                 WHERE is_deleted = FALSE"
            ))
            .await
    }
    .await;
    let restore = client
        .execute(
            "SELECT set_config('statement_timeout', $1, false)",
            &[&previous_timeout],
        )
        .await;

    if let Err(error) = build {
        if let Err(restore_error) = restore {
            tracing::warn!(%restore_error, "Could not restore statement_timeout after v49 failure");
        }
        // A failed concurrent build leaves an invalid index that every write
        // still maintains; drop it now if possible; the retry repairs it
        // otherwise.
        if matches!(live_tenant_count_index_state(client).await, Ok(Some(false)))
            && let Err(drop_error) = client
                .batch_execute(&format!(
                    "DROP INDEX CONCURRENTLY IF EXISTS {LIVE_TENANT_COUNT_INDEX_NAME}"
                ))
                .await
        {
            tracing::warn!(%drop_error, "Could not drop the invalid {LIVE_TENANT_COUNT_INDEX_NAME}");
        }
        return Err(failed(&error));
    }
    restore.map_err(|e| failed(&format!("restore statement_timeout: {e}")))?;

    match live_tenant_count_index_state(client)
        .await
        .map_err(|e| failed(&e))?
    {
        Some(true) => Ok(()),
        state => Err(failed(&format!(
            "{LIVE_TENANT_COUNT_INDEX_NAME} is not a usable index after the build ({state:?})"
        ))),
    }
}

/// v59 -> v60: widen `idx_resources_live_tenant` from `(tenant_id)` to
/// `(tenant_id, fhir_version, resource_type) WHERE is_deleted = FALSE`.
///
/// ## Motivation
///
/// The v49 index `(tenant_id) WHERE is_deleted = FALSE` served cross-tenant
/// `count_by_tenant`, but per-type versioned counts (`WHERE tenant_id = $1 AND
/// resource_type = $2 AND is_deleted = FALSE AND fhir_version = $3`) had no
/// covering index on `fhir_version` and fell back to a multi-gigabyte
/// `Parallel Seq Scan` of `resources`.
///
/// Widening the existing partial index to `(tenant_id, fhir_version,
/// resource_type)` replaces one index with one index (PostgreSQL B-tree
/// deduplication keeps the size growth to ~2%, ~408 KiB on 2.88M rows), keeps
/// `count_by_tenant` as a `Parallel Index Only Scan`, accelerates versioned
/// per-type counts by 12–33× (800–1,450× fewer buffers), and keeps `id` out of
/// the index so generic-plan point reads still choose `resources_pkey`.
///
/// ## Online swap & recovery
///
/// Builds `idx_resources_live_tenant_v60` `CONCURRENTLY` (`ShareUpdateExclusiveLock`,
/// ~2.9 s on 2.88M rows) while the existing v49 index stays online, then drops
/// the old index `CONCURRENTLY` (zero gap because `_v60` is already valid and
/// serving queries) and renames `_v60` to `idx_resources_live_tenant`. Every
/// interrupted state (invalid `_v60`, crash after build before drop, crash
/// between drop and rename) recovers cleanly on the next startup.
async fn migrate_v59_to_v60(client: &mut deadpool_postgres::Client) -> StorageResult<()> {
    let failed = |e: &dyn std::fmt::Display| pg_error(format!("Migration v59->v60 failed: {e}"));
    reject_non_resources_index_collision(client, LIVE_TENANT_COUNT_INDEX_NAME, "v59->v60").await?;
    reject_non_resources_index_collision(client, LIVE_TENANT_COUNT_INDEX_V60_TEMP_NAME, "v59->v60")
        .await?;

    if live_tenant_count_index_v60_state(client, LIVE_TENANT_COUNT_INDEX_NAME)
        .await
        .map_err(|e| failed(&e))?
        == Some(true)
    {
        // Clean up any leftover temp index from an external pre-build.
        if live_tenant_count_index_v60_state(client, LIVE_TENANT_COUNT_INDEX_V60_TEMP_NAME)
            .await
            .map_err(|e| failed(&e))?
            .is_some()
        {
            let prev: String = client
                .query_one("SELECT current_setting('statement_timeout')", &[])
                .await
                .map_err(|e| failed(&format!("read statement_timeout: {e}")))?
                .get(0);
            client
                .batch_execute("SET statement_timeout = 0")
                .await
                .map_err(|e| failed(&format!("disable statement_timeout: {e}")))?;
            let drop_res = client
                .batch_execute(&format!(
                    "DROP INDEX CONCURRENTLY IF EXISTS {LIVE_TENANT_COUNT_INDEX_V60_TEMP_NAME}"
                ))
                .await;
            let restore = client
                .execute(
                    "SELECT set_config('statement_timeout', $1, false)",
                    &[&prev],
                )
                .await;
            if let Err(err) = drop_res {
                let _ = restore;
                return Err(failed(&err));
            }
            restore.map_err(|e| failed(&format!("restore statement_timeout: {e}")))?;
        }
        return Ok(());
    }

    let previous_timeout: String = client
        .query_one("SELECT current_setting('statement_timeout')", &[])
        .await
        .map_err(|e| failed(&format!("read statement_timeout: {e}")))?
        .get(0);
    client
        .batch_execute("SET statement_timeout = 0")
        .await
        .map_err(|e| failed(&format!("disable statement_timeout: {e}")))?;

    let swap = async {
        match live_tenant_count_index_v60_state(client, LIVE_TENANT_COUNT_INDEX_V60_TEMP_NAME)
            .await?
        {
            Some(true) => {
                // Re-use the already-built valid temp index after a crash
                // before the drop/rename completed.
            }
            Some(false) => {
                tracing::warn!(
                    "Rebuilding unusable {LIVE_TENANT_COUNT_INDEX_V60_TEMP_NAME} during v59->v60"
                );
                client
                    .batch_execute(&format!(
                        "DROP INDEX CONCURRENTLY IF EXISTS {LIVE_TENANT_COUNT_INDEX_V60_TEMP_NAME}"
                    ))
                    .await
                    .map_err(|e| failed(&e))?;
                client
                    .batch_execute(&format!(
                        "CREATE INDEX CONCURRENTLY {LIVE_TENANT_COUNT_INDEX_V60_TEMP_NAME}
                         ON resources (tenant_id, fhir_version, resource_type)
                         WHERE is_deleted = FALSE"
                    ))
                    .await
                    .map_err(|e| failed(&e))?;
            }
            None => {
                client
                    .batch_execute(&format!(
                        "CREATE INDEX CONCURRENTLY {LIVE_TENANT_COUNT_INDEX_V60_TEMP_NAME}
                         ON resources (tenant_id, fhir_version, resource_type)
                         WHERE is_deleted = FALSE"
                    ))
                    .await
                    .map_err(|e| failed(&e))?;
            }
        }

        if live_tenant_count_index_v60_state(client, LIVE_TENANT_COUNT_INDEX_V60_TEMP_NAME)
            .await?
            != Some(true)
        {
            return Err(failed(&format!(
                "{LIVE_TENANT_COUNT_INDEX_V60_TEMP_NAME} is not a usable index after the build"
            )));
        }

        // Drop the old v49 index concurrently (zero query gap: `_v60` is
        // already valid and covering every live-tenant count query).
        client
            .batch_execute(&format!(
                "DROP INDEX CONCURRENTLY IF EXISTS {LIVE_TENANT_COUNT_INDEX_NAME}"
            ))
            .await
            .map_err(|e| failed(&e))?;

        // Rename `_v60` into place under a short bounded lock_timeout retry.
        const RENAME_ATTEMPTS: u32 = 60;
        for attempt in 1..=RENAME_ATTEMPTS {
            let rename_res: Result<(), tokio_postgres::Error> = async {
                let tx = client.transaction().await?;
                tx.batch_execute("SET LOCAL lock_timeout = '2s'").await?;
                tx.batch_execute(&format!(
                    "ALTER INDEX {LIVE_TENANT_COUNT_INDEX_V60_TEMP_NAME}
                     RENAME TO {LIVE_TENANT_COUNT_INDEX_NAME}"
                ))
                .await?;
                tx.commit().await
            }
            .await;
            match rename_res {
                Ok(()) => break,
                Err(e)
                    if e.code() == Some(&tokio_postgres::error::SqlState::LOCK_NOT_AVAILABLE)
                        && attempt < RENAME_ATTEMPTS =>
                {
                    tracing::warn!(
                        "Migration v59->v60: waiting to rename {LIVE_TENANT_COUNT_INDEX_V60_TEMP_NAME}, attempt {attempt}"
                    );
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                Err(e) => return Err(failed(&e)),
            }
        }
        Ok(())
    }
    .await;

    let restore = client
        .execute(
            "SELECT set_config('statement_timeout', $1, false)",
            &[&previous_timeout],
        )
        .await;

    if let Err(error) = swap {
        if let Err(restore_error) = restore {
            tracing::warn!(%restore_error, "Could not restore statement_timeout after v60 failure");
        }
        if matches!(
            live_tenant_count_index_v60_state(client, LIVE_TENANT_COUNT_INDEX_V60_TEMP_NAME).await,
            Ok(Some(false))
        ) && let Err(drop_error) = client
            .batch_execute(&format!(
                "DROP INDEX CONCURRENTLY IF EXISTS {LIVE_TENANT_COUNT_INDEX_V60_TEMP_NAME}"
            ))
            .await
        {
            tracing::warn!(%drop_error, "Could not drop the invalid {LIVE_TENANT_COUNT_INDEX_V60_TEMP_NAME}");
        }
        return Err(error);
    }
    restore.map_err(|e| failed(&format!("restore statement_timeout: {e}")))?;

    match live_tenant_count_index_v60_state(client, LIVE_TENANT_COUNT_INDEX_NAME)
        .await
        .map_err(|e| failed(&e))?
    {
        Some(true) => Ok(()),
        state => Err(failed(&format!(
            "{LIVE_TENANT_COUNT_INDEX_NAME} is not a usable index after the swap ({state:?})"
        ))),
    }
}

/// The index v50 adds for date `gt`/`ge` on the newest-first fast path. It
/// reuses the v43 machinery ([`rebuild_date_index`]): built `CONCURRENTLY`
/// under a temporary name, then swapped in by a short transaction.
const DATE_RECENT_END_INDEX: DateIndexSpec = DateIndexSpec {
    name: "idx_search_date_recent_end",
    temp_name: "idx_search_date_recent_end_v50_new",
    create: "(tenant_id, resource_type, param_name, last_updated DESC, resource_id ASC)
             INCLUDE (value_date, value_date_end)
             WHERE value_date_end IS NOT NULL",
    definition: "USING btree (tenant_id, resource_type, param_name, last_updated DESC, resource_id) INCLUDE (value_date, value_date_end) WHERE (value_date_end IS NOT NULL)",
};

/// v49 -> v50: `idx_search_date_recent_end`, the newest-first date index for
/// `gt`/`ge`.
///
/// The newest-first walk over `idx_search_date_recent` has to probe each entry
/// for `value_date_end`, and a sparse match made it long. This partial index
/// has the same key and payload but is partial on `value_date_end IS NOT NULL`,
/// which `value_date_end > $n` implies, so the walk stops at the first rows that
/// qualify. Measured on a 7M-row date slice: 66 MB, 0.75 s to build, `gt`/`ge`
/// 0.07-0.11 ms for Observation, Encounter and Patient.
///
/// The index is additive and harmless to every other query, so it has no
/// opt-out. Like v43 it runs in autocommit with `statement_timeout` disabled
/// and restored with `set_config`, builds `CONCURRENTLY` (writes continue,
/// other DDL and `VACUUM` on `search_index` wait), and stamps the marker only
/// after the index is verified, so a failure retries at the next startup.
///
/// There is deliberately no `ANALYZE` here. The migration runs before the
/// server listens, and an `ANALYZE` of a ~30M-row `search_index` could hold
/// startup for minutes (the benchmark health gate waits 300 s). Postgres keeps
/// no separate statistics for a plain-column partial index: the planner uses
/// the table's per-column statistics, which this index does not change, and
/// autovacuum's auto-analyze refreshes them on its own schedule.
///
/// A crashed or cancelled `CONCURRENTLY` build leaves an INVALID index; the
/// next startup sees it is not usable and drops and rebuilds it
/// ([`rebuild_date_index`]).
async fn migrate_v49_to_v50(client: &mut deadpool_postgres::Client) -> StorageResult<()> {
    let previous_timeout: String = client
        .query_one("SELECT current_setting('statement_timeout')", &[])
        .await
        .map_err(|e| {
            pg_error(format!(
                "Migration v49->v50 failed: read statement_timeout: {e}"
            ))
        })?
        .get(0);
    client
        .batch_execute("SET statement_timeout = 0")
        .await
        .map_err(|e| {
            pg_error(format!(
                "Migration v49->v50 failed: disable statement_timeout: {e}"
            ))
        })?;
    tracing::info!(
        index = DATE_RECENT_END_INDEX.name,
        "Migration v49->v50: building the index CONCURRENTLY (startup waits for it; large search_index tables take a while)"
    );
    let started = std::time::Instant::now();
    let result = rebuild_date_index(client, &DATE_RECENT_END_INDEX, "v49->v50").await;
    let elapsed_s = started.elapsed().as_secs_f64();
    match &result {
        Ok(()) => tracing::info!(
            index = DATE_RECENT_END_INDEX.name,
            elapsed_s,
            "Migration v49->v50: index ready"
        ),
        Err(error) => tracing::error!(
            index = DATE_RECENT_END_INDEX.name,
            elapsed_s,
            %error,
            "Migration v49->v50: index build failed; it is retried at the next startup"
        ),
    }
    let restore = client
        .execute(
            "SELECT set_config('statement_timeout', $1, false)",
            &[&previous_timeout],
        )
        .await;
    if let Err(error) = result {
        if let Err(restore_error) = restore {
            tracing::warn!(%restore_error, "Could not restore statement_timeout after v50 failure");
        }
        return Err(error);
    }
    restore.map_err(|e| {
        pg_error(format!(
            "Migration v49->v50 failed: restore statement_timeout: {e}"
        ))
    })?;
    Ok(())
}

/// v50 -> v51: the SQL-on-FHIR terminology tables (#2185), PostgreSQL's
/// counterpart of SQLite's v41. New, empty tables only, so the step is one
/// transaction that stamps its own marker. `SET LOCAL statement_timeout = 0`,
/// like the other transactional steps: a deployment-wide timeout must not fail
/// the DDL.
async fn migrate_v50_to_v51(client: &mut deadpool_postgres::Client) -> StorageResult<()> {
    let tx = client
        .transaction()
        .await
        .map_err(|e| pg_error(format!("begin v51 migration: {e}")))?;
    tx.execute("SET LOCAL statement_timeout = 0", &[])
        .await
        .map_err(|e| pg_error(format!("disable statement timeout for v51 migration: {e}")))?;
    tx.batch_execute(super::sof_terminology::CREATE_TABLES_SQL)
        .await
        .map_err(|e| pg_error(format!("Migration v50->v51 failed: {e}")))?;
    set_schema_version(&tx, 51).await?;
    tx.commit()
        .await
        .map_err(|e| pg_error(format!("commit v51 migration: {e}")))?;
    Ok(())
}

/// v51 -> v52: the #1125 deferred-rebuild marker on `bulk_manifests` (#1283).
///
/// `index_pending` says the manifest was ingested with search indexing
/// deferred and its rebuild has not finished; `index_pending_types` are the
/// types that rebuild covers, so a restarted server re-fires it without a
/// `DISTINCT` over the manifest's `bulk_entry_results` (one row per ingested
/// resource). The partial index keeps the startup lookup to the outstanding
/// rows. Both columns have constant defaults, so the `ALTER` rewrites nothing.
/// Like v48 it runs in one transaction with `statement_timeout` disabled and
/// stamps its own marker.
async fn migrate_v51_to_v52(client: &mut deadpool_postgres::Client) -> StorageResult<()> {
    let tx = client
        .transaction()
        .await
        .map_err(|e| pg_error(format!("begin v52 migration: {e}")))?;
    // The caller's session `statement_timeout` must not fail startup.
    tx.execute("SET LOCAL statement_timeout = 0", &[])
        .await
        .map_err(|e| pg_error(format!("disable statement timeout for v52 migration: {e}")))?;
    tx.batch_execute(
        "ALTER TABLE bulk_manifests
             ADD COLUMN IF NOT EXISTS index_pending BOOLEAN NOT NULL DEFAULT FALSE,
             ADD COLUMN IF NOT EXISTS index_pending_types TEXT[] NOT NULL DEFAULT '{}';
         CREATE INDEX IF NOT EXISTS idx_bulk_manifests_index_pending
             ON bulk_manifests (added_at) WHERE index_pending",
    )
    .await
    .map_err(|e| pg_error(format!("Migration v51->v52 failed: {e}")))?;
    set_schema_version(&tx, 52).await?;
    tx.commit()
        .await
        .map_err(|e| pg_error(format!("commit v52 migration: {e}")))?;
    Ok(())
}

/// The two denormalized composite indexes v53 rebuilds, with the v28 key and
/// payload unchanged and `is_contained = FALSE` added to the partial predicate.
/// The build is not date-specific; it reuses the v43 machinery as v50 does.
const COMPOSITE_UNCONTAINED_INDEXES: [DateIndexSpec; 2] = [
    DateIndexSpec {
        name: "idx_search_composite_token_quantity",
        temp_name: "idx_search_composite_token_quantity_v53_new",
        create: "(tenant_id, resource_type, param_name, value_token_code,
                  last_updated DESC, resource_id ASC)
                 INCLUDE (value_quantity_value, value_token_system)
                 WHERE is_contained = FALSE AND composite_group IS NOT NULL
                   AND value_quantity_value IS NOT NULL",
        definition: "USING btree (tenant_id, resource_type, param_name, value_token_code, last_updated DESC, resource_id) INCLUDE (value_quantity_value, value_token_system) WHERE ((is_contained = false) AND (composite_group IS NOT NULL) AND (value_quantity_value IS NOT NULL))",
    },
    DateIndexSpec {
        name: "idx_search_composite_token_token",
        temp_name: "idx_search_composite_token_token_v53_new",
        create: "(tenant_id, resource_type, param_name, value_token_code,
                  value_token_code_2, last_updated DESC, resource_id ASC)
                 INCLUDE (value_token_system, value_token_system_2)
                 WHERE is_contained = FALSE AND composite_group IS NOT NULL
                   AND (value_token_code_2 IS NOT NULL OR value_token_system_2 IS NOT NULL)",
        definition: "USING btree (tenant_id, resource_type, param_name, value_token_code, value_token_code_2, last_updated DESC, resource_id) INCLUDE (value_token_system, value_token_system_2) WHERE ((is_contained = false) AND (composite_group IS NOT NULL) AND ((value_token_code_2 IS NOT NULL) OR (value_token_system_2 IS NOT NULL)))",
    },
];

/// v52 -> v53: the denormalized composite indexes become partial on
/// `is_contained = FALSE` (#1952).
///
/// #1886 (v48) added `is_contained = FALSE` to `build_composite_condition`, so
/// a container no longer matches through its contained resources' composite
/// rows. That predicate is right, but neither v28 index stores
/// `is_contained`, so the planner has to fetch every candidate row from the
/// heap to test it. The composite fast path stops being index-only: each
/// candidate costs a random heap page, including candidates the quantity range
/// then rejects. On the 1000/1000 benchmark corpus composite p95 went from
/// 13-18 ms to 39-126 ms.
///
/// With `is_contained = FALSE` in the partial predicate, the query's own
/// conjunct proves the predicate and nothing is left to filter from the heap.
/// The scan is index-only again (`Heap Fetches: 0`). The indexes also drop
/// contained composite rows, which no query reads through them: `_contained`
/// searches use `idx_search_contained`.
///
/// Key and payload are v28's, so the per-row write cost is unchanged. Like v50
/// this runs in autocommit with `statement_timeout` disabled and builds each
/// index `CONCURRENTLY` under a temporary name before a short swap. Writes
/// continue during the build, and a failure leaves the version unstamped so the
/// next startup retries. A pre-v18 (legacy) database is left alone, as v28
/// left it: the legacy composite query reads neither index.
async fn migrate_v52_to_v53(client: &mut deadpool_postgres::Client) -> StorageResult<()> {
    if read_index_layout(client).await != IndexLayout::Denormalized {
        tracing::info!(
            "search_index predates v18; the composite fast-path indexes are not rebuilt"
        );
        return Ok(());
    }
    let previous_timeout: String = client
        .query_one("SELECT current_setting('statement_timeout')", &[])
        .await
        .map_err(|e| {
            pg_error(format!(
                "Migration v52->v53 failed: read statement_timeout: {e}"
            ))
        })?
        .get(0);
    client
        .batch_execute("SET statement_timeout = 0")
        .await
        .map_err(|e| {
            pg_error(format!(
                "Migration v52->v53 failed: disable statement_timeout: {e}"
            ))
        })?;
    let mut result = Ok(());
    for spec in &COMPOSITE_UNCONTAINED_INDEXES {
        tracing::info!(
            index = spec.name,
            "Migration v52->v53: rebuilding the index CONCURRENTLY (startup waits for it; large search_index tables take a while)"
        );
        let started = std::time::Instant::now();
        result = rebuild_date_index(client, spec, "v52->v53").await;
        let elapsed_s = started.elapsed().as_secs_f64();
        match &result {
            Ok(()) => tracing::info!(
                index = spec.name,
                elapsed_s,
                "Migration v52->v53: index ready"
            ),
            Err(error) => {
                tracing::error!(
                    index = spec.name,
                    elapsed_s,
                    %error,
                    "Migration v52->v53: index build failed; it is retried at the next startup"
                );
                break;
            }
        }
    }
    let restore = client
        .execute(
            "SELECT set_config('statement_timeout', $1, false)",
            &[&previous_timeout],
        )
        .await;
    if let Err(error) = result {
        if let Err(restore_error) = restore {
            tracing::warn!(%restore_error, "Could not restore statement_timeout after v53 failure");
        }
        return Err(error);
    }
    restore.map_err(|e| {
        pg_error(format!(
            "Migration v52->v53 failed: restore statement_timeout: {e}"
        ))
    })?;
    Ok(())
}

/// Idempotently ensures the append-only `search_index_dirty` ledger table
/// exists without bumping `SCHEMA_VERSION`. Any write that leaves local
/// `search_index` potentially incomplete (deferred indexing, `clearOnly`,
/// offloaded writes, `SearchParameter` overlay mutations, or extraction
/// failures/timeouts) inserts a row inside the same transaction; only a clean,
/// zero-error `$reindex` clears the marker IDs captured before its scan began.
///
/// An empty ledger reads as "the index is complete", which is only known for
/// writes made while the ledger existed. A database that held resources
/// before the table did may carry an index left incomplete by an earlier
/// build (a `clearOnly` `$reindex`, writes while search was offloaded, a
/// failed extraction, a `SearchParameter` change without `$reindex`), and
/// nothing recorded it. So the transaction that creates the table also
/// writes one `'*'` marker for every tenant that already has resources:
/// those tenants read as incomplete until a clean tenant-wide `$reindex`
/// clears the marker. A new database has no resources and gets no marker.
pub(super) async fn ensure_search_index_dirty_table(
    client: &mut deadpool_postgres::Client,
) -> StorageResult<()> {
    let tx = client
        .transaction()
        .await
        .map_err(|e| pg_error(format!("begin search_index_dirty table: {e}")))?;
    tx.execute("SET LOCAL statement_timeout = 0", &[])
        .await
        .map_err(|e| {
            pg_error(format!(
                "disable statement timeout for search_index_dirty table: {e}"
            ))
        })?;
    let existed: bool = tx
        .query_one("SELECT to_regclass('search_index_dirty') IS NOT NULL", &[])
        .await
        .map_err(|e| pg_error(format!("look up search_index_dirty table: {e}")))?
        .get(0);
    tx.batch_execute(
        "CREATE TABLE IF NOT EXISTS search_index_dirty (
            id BIGSERIAL PRIMARY KEY,
            tenant_id TEXT NOT NULL,
            resource_type TEXT NOT NULL,
            min_affected_at TIMESTAMPTZ
        );
        CREATE INDEX IF NOT EXISTS idx_search_index_dirty_lookup
            ON search_index_dirty (tenant_id, resource_type);",
    )
    .await
    .map_err(|e| pg_error(format!("ensure search_index_dirty table: {e}")))?;
    if !existed {
        let seeded = tx
            .execute(SEED_SEARCH_INDEX_DIRTY_SQL, &[])
            .await
            .map_err(|e| pg_error(format!("seed search_index_dirty table: {e}")))?;
        if seeded > 0 {
            tracing::warn!(
                tenants = seeded,
                "search_index_dirty was created on a database that already holds resources; \
                 every existing tenant is marked as possibly incompletely indexed, so \
                 SQL-on-FHIR runs scan instead of using the search index until a full \
                 $reindex of the tenant completes without errors"
            );
        }
    }
    tx.commit()
        .await
        .map_err(|e| pg_error(format!("commit search_index_dirty table: {e}")))?;
    Ok(())
}

/// Ensures `search_reindex_checkpoints` exists: how far each tenant's automatic
/// search-index rebuild got, so a restart continues it (#4342).
///
/// Created on every startup rather than by a migration. Losing a checkpoint
/// only makes a rebuild start over, which does not warrant a `SCHEMA_VERSION`
/// that older builds refuse to run on. Rows an older build leaves behind are
/// removed by `clear_orphaned_reindex_checkpoints` at the next startup.
async fn ensure_reindex_checkpoints_table(client: &deadpool_postgres::Client) -> StorageResult<()> {
    client
        .batch_execute(
            "CREATE TABLE IF NOT EXISTS search_reindex_checkpoints (
                tenant_id TEXT PRIMARY KEY,
                run_id TEXT NOT NULL,
                scope JSONB NOT NULL,
                progress TEXT NOT NULL,
                updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
            )",
        )
        .await
        .map_err(|e| pg_error(format!("ensure search_reindex_checkpoints table: {e}")))
}

/// Writes one `'*'` (whole tenant, no lower time bound) marker into
/// `search_index_dirty` for every tenant that has a row in `resources`.
///
/// The tenants are read with one primary-key probe each (the key starts with
/// `tenant_id`), not with a scan of the table, so the cost follows the number
/// of tenants and not the number of resources.
const SEED_SEARCH_INDEX_DIRTY_SQL: &str = "WITH RECURSIVE existing(tenant_id) AS (
        (SELECT tenant_id FROM resources ORDER BY tenant_id LIMIT 1)
        UNION ALL
        SELECT (SELECT r.tenant_id FROM resources r
                WHERE r.tenant_id > existing.tenant_id
                ORDER BY r.tenant_id LIMIT 1)
        FROM existing
        WHERE existing.tenant_id IS NOT NULL
    )
    INSERT INTO search_index_dirty (tenant_id, resource_type, min_affected_at)
    SELECT tenant_id, '*', NULL FROM existing WHERE tenant_id IS NOT NULL";

/// Fresh denormalized databases do not create ordinary legacy probes. Legacy
/// writers populate slots; its nullable rows may be folded during a transition,
/// so family-specific predicates distinguish those from ambiguous unfolded rows.
/// Ensure these under the startup advisory lock, including a switch to Legacy.
async fn ensure_legacy_composite_index(
    client: &mut deadpool_postgres::Client,
) -> StorageResult<()> {
    if read_index_layout(client).await != IndexLayout::Legacy {
        return Ok(());
    }
    let tx = client
        .transaction()
        .await
        .map_err(|e| pg_error(format!("begin legacy composite probe indexes: {e}")))?;
    tx.execute("SET LOCAL statement_timeout = 0", &[])
        .await
        .map_err(|e| {
            pg_error(format!(
                "disable statement timeout for legacy composite probe indexes: {e}"
            ))
        })?;
    tx.batch_execute(
        "CREATE INDEX IF NOT EXISTS idx_search_composite_legacy
             ON search_index (tenant_id, resource_type, param_name)
             WHERE is_contained = FALSE AND composite_group IS NOT NULL AND composite_slot IS NULL;
             CREATE INDEX IF NOT EXISTS idx_search_composite_legacy_token
             ON search_index (tenant_id, resource_type, param_name)
             WHERE is_contained = FALSE AND composite_group IS NOT NULL AND composite_slot IS NULL
               AND value_token_code_2 IS NULL AND value_token_system_2 IS NULL;
             CREATE INDEX IF NOT EXISTS idx_search_composite_legacy_number
             ON search_index (tenant_id, resource_type, param_name)
             WHERE is_contained = FALSE AND composite_group IS NOT NULL AND composite_slot IS NULL
               AND value_number_2 IS NULL",
    )
    .await
    .map_err(|e| pg_error(format!("ensure legacy composite probe index: {e}")))?;
    tx.commit()
        .await
        .map_err(|e| pg_error(format!("commit legacy composite probe indexes: {e}")))?;
    Ok(())
}

pub(super) const PATIENT_EXPORT_INDEX_NAME: &str = "idx_resources_patient_refs_v1";

/// Whether `search_index_deferred_indexes` records the patient export index
/// as dropped by a bulk ingest: it is missing on purpose, and the end of that
/// ingest (or the startup heal, after a crash) rebuilds it.
pub(super) async fn is_patient_export_index_deferred(
    client: &tokio_postgres::Client,
) -> StorageResult<bool> {
    let exists: bool = client
        .query_one(
            "SELECT to_regclass('search_index_deferred_indexes') IS NOT NULL",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("check search_index_deferred_indexes: {e}")))?
        .get(0);
    if !exists {
        return Ok(false);
    }
    let deferred: bool = client
        .query_one(
            "SELECT EXISTS (
                 SELECT 1 FROM search_index_deferred_indexes
                 WHERE index_name = $1
             )",
            &[&PATIENT_EXPORT_INDEX_NAME],
        )
        .await
        .map_err(|e| pg_error(format!("check deferred patient export index: {e}")))?
        .get(0);
    Ok(deferred)
}

/// Deletes any `idx_resources_patient_refs_v1` bookkeeping row from
/// `search_index_deferred_indexes` if the table exists. Returns `true` when a
/// row was actually removed.
pub(super) async fn delete_patient_export_defer_record(
    client: &tokio_postgres::Client,
) -> StorageResult<bool> {
    let exists: bool = client
        .query_one(
            "SELECT to_regclass('search_index_deferred_indexes') IS NOT NULL",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("check search_index_deferred_indexes: {e}")))?
        .get(0);
    if !exists {
        return Ok(false);
    }
    let deleted = client
        .execute(
            "DELETE FROM search_index_deferred_indexes WHERE index_name = $1",
            &[&PATIENT_EXPORT_INDEX_NAME],
        )
        .await
        .map_err(|e| pg_error(format!("delete deferred patient export index record: {e}")))?;
    Ok(deleted > 0)
}

/// Outcome of attempting to verify or build `idx_resources_patient_refs_v1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EnsurePatientExportIndexOutcome {
    /// Index is verified valid and ready to use.
    Ready,
    /// Another process holds the patient export index advisory lock (either an
    /// active bulk ingest defer window or an in-progress concurrent build).
    Busy,
    /// Catalog inspection or index build failed; exports fall back to the JSON
    /// predicate and on-demand callers back off before retrying.
    Failed,
}

/// Verify the exact expression and live-row predicate before the export path
/// relies on the index. An interrupted concurrent build leaves an invalid
/// catalog entry under the desired name; `IF NOT EXISTS` alone cannot repair it.
pub(super) async fn patient_export_index_state(
    client: &tokio_postgres::Client,
) -> StorageResult<Option<bool>> {
    let row = client
        .query_opt(
            "SELECT COALESCE(i.indisvalid AND i.indisready AND i.indislive
                    AND am.amname = 'gin'
                    AND i.indnatts = 1
                    AND pg_get_expr(i.indexprs, i.indrelid) = 'hfs_patient_references_v1(data)'
                    AND replace(replace(pg_get_expr(i.indpred, i.indrelid), '(', ''), ')', '')
                        = 'is_deleted = false', FALSE)
             FROM pg_class c
             JOIN pg_namespace n ON n.oid = c.relnamespace
             JOIN pg_index i ON i.indexrelid = c.oid
             JOIN pg_am am ON am.oid = c.relam
             WHERE n.nspname = current_schema()
               AND c.relname = $1
               AND i.indrelid = 'resources'::regclass",
            &[&PATIENT_EXPORT_INDEX_NAME],
        )
        .await
        .map_err(|e| pg_error(format!("inspect patient export index: {e}")))?;
    Ok(row.map(|r| r.get(0)))
}

/// Builds the patient export index where no recorded definition is at hand:
/// the `eager` startup build, the `deferred` startup build and the first
/// export in `on_demand`.
const DEFAULT_PATIENT_EXPORT_INDEX_CREATE_SQL: &str =
    "CREATE INDEX CONCURRENTLY idx_resources_patient_refs_v1
                 ON resources USING gin (hfs_patient_references_v1(data))
                 WHERE is_deleted = FALSE";

/// Default (`eager`) startup build of `idx_resources_patient_refs_v1`: runs
/// outside a transaction under the schema advisory lock using the server's own
/// maintenance settings, disabling only `statement_timeout` for the build and
/// resetting it afterwards.
///
/// Kept apart from [`ensure_patient_export_index_opt_in`] on purpose. The
/// default startup must issue the statements it always has, so it takes no
/// patient export advisory lock, raises no `maintenance_work_mem` or parallel
/// workers, and never touches `search_index_deferred_indexes`.
async fn ensure_patient_export_index_eager(client: &tokio_postgres::Client) -> StorageResult<bool> {
    let must_drop = match patient_export_index_state(client).await {
        Ok(Some(true)) => return Ok(true),
        Ok(None) => false,
        Ok(Some(false)) => {
            tracing::warn!("Rebuilding unusable patient export index");
            true
        }
        Err(error) => {
            tracing::warn!(%error, "Could not inspect patient export index; using JSON fallback");
            return Ok(false);
        }
    };

    // The configured timeout applies to every pooled session. Disable it only
    // on this migration connection for the potentially long concurrent build.
    if let Err(error) = client.batch_execute("SET statement_timeout = 0").await {
        tracing::warn!(%error, "Could not disable timeout for patient export index build");
        return Ok(false);
    }
    let build_result = async {
        if must_drop {
            client
                .batch_execute(&format!(
                    "DROP INDEX CONCURRENTLY {PATIENT_EXPORT_INDEX_NAME}"
                ))
                .await?;
        }
        client
            .batch_execute(DEFAULT_PATIENT_EXPORT_INDEX_CREATE_SQL)
            .await
    }
    .await;
    client
        .batch_execute("RESET statement_timeout")
        .await
        .map_err(|e| {
            pg_error(format!(
                "restore statement timeout after patient index build: {e}"
            ))
        })?;
    if let Err(error) = build_result {
        tracing::warn!(%error, "Could not build patient export index; using JSON fallback");
        return Ok(false);
    }

    match patient_export_index_state(client).await {
        Ok(Some(true)) => Ok(true),
        Ok(_) => {
            tracing::warn!(
                "Patient export index build did not produce a usable index; using JSON fallback"
            );
            Ok(false)
        }
        Err(error) => {
            tracing::warn!(%error, "Could not verify patient export index; using JSON fallback");
            Ok(false)
        }
    }
}

const FAST_TYPE_COUNTS_TRIGGERS: [&str; 4] = [
    "trg_hfs_rtc_insert",
    "trg_hfs_rtc_update",
    "trg_hfs_rtc_delete",
    "trg_hfs_rtc_truncate",
];

async fn table_exists_in_current_schema(
    client: &deadpool_postgres::Client,
    table_name: &str,
) -> StorageResult<bool> {
    let row = client
        .query_one(
            "SELECT EXISTS (
                 SELECT 1 FROM pg_class c
                 JOIN pg_namespace n ON n.oid = c.relnamespace
                 WHERE n.nspname = current_schema()
                   AND c.relname = $1
                   AND c.relkind = 'r'
             )",
            &[&table_name],
        )
        .await
        .map_err(|e| pg_error(format!("inspect table {table_name}: {e}")))?;
    Ok(row.get(0))
}

async fn count_fast_type_counts_triggers(
    client: &deadpool_postgres::Client,
) -> StorageResult<(i64, i64)> {
    let names: Vec<&str> = FAST_TYPE_COUNTS_TRIGGERS.to_vec();
    let row = client
        .query_one(
            "SELECT COUNT(*)::bigint,
                    COUNT(*) FILTER (WHERE tgenabled = 'O')::bigint
             FROM pg_trigger
             WHERE tgrelid = 'resources'::regclass
               AND NOT tgisinternal
               AND tgname = ANY($1::text[])",
            &[&names],
        )
        .await
        .map_err(|e| pg_error(format!("inspect fast type counts triggers: {e}")))?;
    Ok((row.get(0), row.get(1)))
}

const FAST_TYPE_COUNTS_LOCK_TIMEOUT: &str = "5s";
const FAST_TYPE_COUNTS_ATTEMPTS: u32 = 3;

/// Advisory-lock namespace serializing background compaction of
/// `resource_type_count_deltas` into `resource_type_counts` against itself,
/// `TRUNCATE resources`, tenant purge, and install backfill (`HFST` in ASCII).
///
/// Normal `INSERT`, `UPDATE`, and `DELETE` triggers on `resources` NEVER
/// acquire this lock (nor any row lock on `resource_type_counts`): they only
/// append delta rows to the unindexed `resource_type_count_deltas` table, so
/// concurrent writers never contend on counter buckets and cannot form
/// deadlock cycles with `ifNoneExist` criteria locks or resource locks.
pub(super) const FAST_TYPE_COUNTS_COMPACT_LOCK_NAMESPACE: i32 = 0x4846_5354;

/// Interval between background compaction passes that fold committed rows from
/// `resource_type_count_deltas` into `resource_type_counts`.
const FAST_TYPE_COUNTS_COMPACT_INTERVAL: Duration = Duration::from_secs(5);
const FAST_TYPE_COUNTS_COMPACT_BATCH_LIMIT: i64 = 50_000;
const FAST_TYPE_COUNTS_COMPACT_MAX_BATCHES: usize = 16;
/// Consecutive failed background compaction ticks before logging one `WARN`
/// (12 × 5 s = 1 minute). A subsequent healthy tick logs one `INFO` recovery.
const FAST_TYPE_COUNTS_COMPACT_WARN_THRESHOLD: u32 = 12;

/// Builds the scalar live-count SQL summing `resource_type_counts` and
/// `resource_type_count_deltas` for a single `WHERE` filter.
///
/// Always queries `resource_type_counts` before `resource_type_count_deltas`
/// so every counter read locks the two tables in the same order as
/// `hfs_rtc_after_truncate`.
pub(super) fn fast_type_count_scalar_sql(where_clause: &str) -> String {
    format!(
        "SELECT ( \
             COALESCE((SELECT SUM(live_count) FROM resource_type_counts \
                       WHERE {where_clause}), 0) \
           + COALESCE((SELECT SUM(delta) FROM resource_type_count_deltas \
                       WHERE {where_clause}), 0) \
         )::bigint"
    )
}

/// Builds the grouped live-count SQL summing `resource_type_counts` and
/// `resource_type_count_deltas` and omitting non-positive groups.
///
/// Always queries `resource_type_counts` before `resource_type_count_deltas`
/// to match `hfs_rtc_after_truncate`'s lock order.
pub(super) fn fast_type_count_grouped_sql(group_col: &str, where_clause: Option<&str>) -> String {
    let filter = where_clause
        .map(|clause| format!(" WHERE {clause}"))
        .unwrap_or_default();
    format!(
        "SELECT {group_col}, SUM(cnt)::bigint FROM ( \
             SELECT {group_col}, live_count AS cnt FROM resource_type_counts{filter} \
             UNION ALL \
             SELECT {group_col}, delta AS cnt FROM resource_type_count_deltas{filter} \
         ) t GROUP BY {group_col} HAVING SUM(cnt) > 0"
    )
}

/// Static equivalent of `fast_type_count_grouped_sql("tenant_id", None)` for
/// `PostgresBackend::query_owned`, which requires `&'static str`.
pub(super) const COUNT_BY_TENANT_FAST_SQL: &str = "SELECT tenant_id, SUM(cnt)::bigint FROM ( \
         SELECT tenant_id, live_count AS cnt FROM resource_type_counts \
         UNION ALL \
         SELECT tenant_id, delta AS cnt FROM resource_type_count_deltas \
     ) t GROUP BY tenant_id HAVING SUM(cnt) > 0";

/// Opt-in append-only delta transactional live resource counts
/// (`HFS_PG_FAST_TYPE_COUNTS`).
///
/// Only called when `HFS_PG_FAST_TYPE_COUNTS=true` (when unset, `init_schema`
/// executes no statement for this feature and never touches triggers a peer
/// instance installed).
///
/// Ensures `resource_type_counts` (compacted base totals, one row per
/// `(tenant_id, fhir_version, resource_type)`), `resource_type_count_deltas`
/// (unindexed append-only delta log written by the four statement-level
/// transition-table triggers on `resources` with zero row or advisory locks),
/// and `resource_type_counts_meta` are installed and atomically backfilled from
/// `resources` inside one `READ COMMITTED` transaction under a bounded
/// `lock_timeout` (5 s, 3 attempts). `CREATE TRIGGER` acquires
/// `SHARE ROW EXCLUSIVE` on `resources`: concurrent `SELECT`s stay unblocked
/// and every write to `resources` waits until the backfill commits, so no
/// write can be lost or double-counted.
///
/// The transaction is `READ COMMITTED` whatever the database default is: the
/// backfill must read a snapshot taken after the table lock is granted. Under
/// `REPEATABLE READ` the snapshot predates the lock wait, and a write that
/// commits during the wait is neither in the backfill nor seen by a trigger.
/// The `TRUNCATE` trigger runs inside the caller's transaction, at whatever
/// level that has, so it truncates both counter tables instead of deleting
/// their rows through a snapshot. It names `resource_type_counts` first, as
/// every counter read does: `TRUNCATE` takes `ACCESS EXCLUSIVE` on both, and
/// in the other order a read holding its first table and the trigger holding
/// its first table would wait for each other.
///
/// Fails soft like [`ensure_patient_export_index_eager`]: on lock timeout or any
/// other error, logs a warning and returns `false` so startup continues using
/// normal `resources` scans.
async fn ensure_fast_type_counts(client: &mut deadpool_postgres::Client) -> bool {
    let meta_exists =
        match table_exists_in_current_schema(client, "resource_type_counts_meta").await {
            Ok(exists) => exists,
            Err(error) => {
                tracing::warn!(
                    %error,
                    "Could not inspect resource_type_counts_meta; continuing with resources scan"
                );
                return false;
            }
        };
    let (existing_triggers, enabled_triggers) = match count_fast_type_counts_triggers(client).await
    {
        Ok(counts) => counts,
        Err(error) => {
            tracing::warn!(
                %error,
                "Could not inspect fast type counts triggers; continuing with resources scan"
            );
            return false;
        }
    };
    let counts_exists = match table_exists_in_current_schema(client, "resource_type_counts").await {
        Ok(exists) => exists,
        Err(error) => {
            tracing::warn!(
                %error,
                "Could not inspect resource_type_counts; continuing with resources scan"
            );
            return false;
        }
    };
    let deltas_exists =
        match table_exists_in_current_schema(client, "resource_type_count_deltas").await {
            Ok(exists) => exists,
            Err(error) => {
                tracing::warn!(
                    %error,
                    "Could not inspect resource_type_count_deltas; continuing with resources scan"
                );
                return false;
            }
        };
    if meta_exists && counts_exists && deltas_exists {
        let ready: bool = match client
            .query_opt(
                "SELECT ready FROM resource_type_counts_meta WHERE singleton = TRUE",
                &[],
            )
            .await
        {
            Ok(row) => row.is_some_and(|r| r.get::<_, bool>(0)),
            Err(error) => {
                tracing::warn!(
                    %error,
                    "Could not read resource_type_counts_meta; continuing with resources scan"
                );
                return false;
            }
        };
        if ready && enabled_triggers == FAST_TYPE_COUNTS_TRIGGERS.len() as i64 {
            return true;
        }
    }

    let started = std::time::Instant::now();
    for attempt in 1..=FAST_TYPE_COUNTS_ATTEMPTS {
        let install_res: Result<(), tokio_postgres::Error> = async {
            let tx = client
                .build_transaction()
                .isolation_level(tokio_postgres::IsolationLevel::ReadCommitted)
                .start()
                .await?;
            tx.batch_execute(&format!(
                "SET LOCAL statement_timeout = 0; \
                 SET LOCAL lock_timeout = '{FAST_TYPE_COUNTS_LOCK_TIMEOUT}'"
            ))
            .await?;

            // Only emit DROP TRIGGER IF EXISTS when recovering from a partial or
            // prior install: DROP TRIGGER acquires ACCESS EXCLUSIVE on `resources`,
            // whereas CREATE TRIGGER alone acquires SHARE ROW EXCLUSIVE, keeping
            // concurrent SELECTs unblocked throughout the atomic backfill.
            if existing_triggers > 0 {
                tx.batch_execute(
                    "DROP TRIGGER IF EXISTS trg_hfs_rtc_insert ON resources;
                     DROP TRIGGER IF EXISTS trg_hfs_rtc_update ON resources;
                     DROP TRIGGER IF EXISTS trg_hfs_rtc_delete ON resources;
                     DROP TRIGGER IF EXISTS trg_hfs_rtc_truncate ON resources;",
                )
                .await?;
            }
            // If an earlier unreleased layout left `resource_type_counts` without
            // `resource_type_count_deltas`, recreate it cleanly before backfilling.
            if counts_exists && !deltas_exists {
                tx.batch_execute("DROP TABLE IF EXISTS resource_type_counts;")
                    .await?;
            }

            tx.batch_execute(&format!(
                "CREATE TABLE IF NOT EXISTS resource_type_counts (
                     tenant_id     TEXT NOT NULL,
                     fhir_version  TEXT NOT NULL,
                     resource_type TEXT NOT NULL,
                     live_count    BIGINT NOT NULL DEFAULT 0,
                     PRIMARY KEY (tenant_id, fhir_version, resource_type)
                 );
                 CREATE TABLE IF NOT EXISTS resource_type_count_deltas (
                     tenant_id     TEXT NOT NULL,
                     fhir_version  TEXT NOT NULL,
                     resource_type TEXT NOT NULL,
                     delta         BIGINT NOT NULL
                 ) WITH (
                     autovacuum_vacuum_scale_factor = 0.05,
                     autovacuum_vacuum_threshold = 200
                 );
                 CREATE TABLE IF NOT EXISTS resource_type_counts_meta (
                     singleton BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (singleton),
                     ready     BOOLEAN NOT NULL DEFAULT FALSE
                 );

                 CREATE OR REPLACE FUNCTION hfs_rtc_after_insert() RETURNS trigger AS $$
                 BEGIN
                     INSERT INTO resource_type_count_deltas (tenant_id, fhir_version, resource_type, delta)
                     SELECT tenant_id, fhir_version, resource_type, COUNT(*)::bigint
                     FROM new_rows
                     WHERE is_deleted = FALSE
                     GROUP BY tenant_id, fhir_version, resource_type;
                     RETURN NULL;
                 END;
                 $$ LANGUAGE plpgsql;

                 CREATE OR REPLACE FUNCTION hfs_rtc_after_delete() RETURNS trigger AS $$
                 BEGIN
                     INSERT INTO resource_type_count_deltas (tenant_id, fhir_version, resource_type, delta)
                     SELECT tenant_id, fhir_version, resource_type, -COUNT(*)::bigint
                     FROM old_rows
                     WHERE is_deleted = FALSE
                     GROUP BY tenant_id, fhir_version, resource_type;
                     RETURN NULL;
                 END;
                 $$ LANGUAGE plpgsql;

                 CREATE OR REPLACE FUNCTION hfs_rtc_after_update() RETURNS trigger AS $$
                 BEGIN
                     -- A plain update of a live row has SUM(delta) = 0 and inserts nothing.
                     INSERT INTO resource_type_count_deltas (tenant_id, fhir_version, resource_type, delta)
                     SELECT tenant_id, fhir_version, resource_type, SUM(delta)::bigint
                     FROM (
                         SELECT tenant_id, fhir_version, resource_type, -1::bigint AS delta
                         FROM old_rows
                         WHERE is_deleted = FALSE
                         UNION ALL
                         SELECT tenant_id, fhir_version, resource_type, 1::bigint AS delta
                         FROM new_rows
                         WHERE is_deleted = FALSE
                     ) d
                     GROUP BY tenant_id, fhir_version, resource_type
                     HAVING SUM(delta) <> 0;
                     RETURN NULL;
                 END;
                 $$ LANGUAGE plpgsql;

                 CREATE OR REPLACE FUNCTION hfs_rtc_after_truncate() RETURNS trigger AS $$
                 BEGIN
                     PERFORM pg_advisory_xact_lock({ns}, 0);
                     -- TRUNCATE, not DELETE: a DELETE reads through the snapshot, which
                     -- under REPEATABLE READ predates the wait for the lock on resources
                     -- and misses the delta rows of writes that committed during it.
                     -- Counts first, then deltas: the order the counter reads lock them in.
                     TRUNCATE resource_type_counts, resource_type_count_deltas;
                     RETURN NULL;
                 END;
                 $$ LANGUAGE plpgsql;

                 CREATE TRIGGER trg_hfs_rtc_insert
                     AFTER INSERT ON resources
                     REFERENCING NEW TABLE AS new_rows
                     FOR EACH STATEMENT EXECUTE FUNCTION hfs_rtc_after_insert();

                 CREATE TRIGGER trg_hfs_rtc_update
                     AFTER UPDATE ON resources
                     REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows
                     FOR EACH STATEMENT EXECUTE FUNCTION hfs_rtc_after_update();

                 CREATE TRIGGER trg_hfs_rtc_delete
                     AFTER DELETE ON resources
                     REFERENCING OLD TABLE AS old_rows
                     FOR EACH STATEMENT EXECUTE FUNCTION hfs_rtc_after_delete();

                 CREATE TRIGGER trg_hfs_rtc_truncate
                     AFTER TRUNCATE ON resources
                     FOR EACH STATEMENT EXECUTE FUNCTION hfs_rtc_after_truncate();

                 SELECT pg_advisory_xact_lock({ns}, 0);
                 DELETE FROM resource_type_count_deltas;
                 DELETE FROM resource_type_counts;
                 INSERT INTO resource_type_counts (tenant_id, fhir_version, resource_type, live_count)
                 SELECT tenant_id, fhir_version, resource_type, COUNT(*)::bigint
                 FROM resources
                 WHERE is_deleted = FALSE
                 GROUP BY tenant_id, fhir_version, resource_type;

                 INSERT INTO resource_type_counts_meta (singleton, ready)
                 VALUES (TRUE, TRUE)
                 ON CONFLICT (singleton) DO UPDATE SET ready = TRUE;",
                ns = FAST_TYPE_COUNTS_COMPACT_LOCK_NAMESPACE
            ))
            .await?;

            tx.commit().await
        }
        .await;

        match install_res {
            Ok(()) => {
                tracing::info!(
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "fast type counts enabled: installed append-only delta triggers and backfilled resource_type_counts"
                );
                return true;
            }
            Err(e)
                if e.code() == Some(&tokio_postgres::error::SqlState::LOCK_NOT_AVAILABLE)
                    && attempt < FAST_TYPE_COUNTS_ATTEMPTS =>
            {
                tracing::warn!(
                    "fast type counts: lock timeout installing triggers on resources, attempt {attempt}/{FAST_TYPE_COUNTS_ATTEMPTS}"
                );
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    "Could not enable fast type counts; continuing startup with resources scan"
                );
                return false;
            }
        }
    }
    false
}

/// Folds committed delta rows from `resource_type_count_deltas` into
/// `resource_type_counts` in bounded `READ COMMITTED` transactions.
///
/// Uses a non-blocking `pg_try_advisory_xact_lock` so at most one compactor
/// runs across all instances sharing the database, and never blocks or races
/// with `TRUNCATE resources`, tenant purge, or concurrent writers (which only
/// append new rows to `resource_type_count_deltas`).
pub(super) async fn compact_fast_type_counts_once(
    client: &mut deadpool_postgres::Client,
) -> StorageResult<u64> {
    let mut total_drained: u64 = 0;
    for _ in 0..FAST_TYPE_COUNTS_COMPACT_MAX_BATCHES {
        let tx = client
            .build_transaction()
            .isolation_level(tokio_postgres::IsolationLevel::ReadCommitted)
            .start()
            .await
            .map_err(|e| pg_error(format!("begin fast type counts compaction tx: {e}")))?;
        tx.batch_execute("SET LOCAL lock_timeout = '1s'")
            .await
            .map_err(|e| pg_error(format!("set fast type counts compaction lock_timeout: {e}")))?;
        let acquired: bool = tx
            .query_one(
                "SELECT pg_try_advisory_xact_lock($1, 0)",
                &[&FAST_TYPE_COUNTS_COMPACT_LOCK_NAMESPACE],
            )
            .await
            .map_err(|e| pg_error(format!("acquire fast type counts compaction lock: {e}")))?
            .get(0);
        if !acquired {
            let _ = tx.rollback().await;
            break;
        }
        let row = tx
            .query_one(
                "WITH drained AS (
                     DELETE FROM resource_type_count_deltas
                     WHERE ctid IN (
                         SELECT ctid FROM resource_type_count_deltas LIMIT $1
                     )
                     RETURNING tenant_id, fhir_version, resource_type, delta
                 ),
                 rolled AS (
                     SELECT tenant_id, fhir_version, resource_type, SUM(delta)::bigint AS delta
                     FROM drained
                     GROUP BY tenant_id, fhir_version, resource_type
                     ORDER BY tenant_id, fhir_version, resource_type
                 ),
                 applied AS (
                     INSERT INTO resource_type_counts (tenant_id, fhir_version, resource_type, live_count)
                     SELECT tenant_id, fhir_version, resource_type, delta
                     FROM rolled
                     ON CONFLICT (tenant_id, fhir_version, resource_type)
                     DO UPDATE SET live_count = resource_type_counts.live_count + EXCLUDED.live_count
                     RETURNING 1
                 )
                 SELECT (SELECT COUNT(*)::bigint FROM drained) AS drained_rows,
                        (SELECT COUNT(*)::bigint FROM applied) AS applied_groups",
                &[&FAST_TYPE_COUNTS_COMPACT_BATCH_LIMIT],
            )
            .await
            .map_err(|e| pg_error(format!("compact resource_type_count_deltas: {e}")))?;
        let drained: i64 = row.get(0);
        tx.commit()
            .await
            .map_err(|e| pg_error(format!("commit fast type counts compaction tx: {e}")))?;
        total_drained = total_drained.saturating_add(drained.max(0) as u64);
        if drained < FAST_TYPE_COUNTS_COMPACT_BATCH_LIMIT {
            break;
        }
    }
    Ok(total_drained)
}

/// One tick of the background compactor: takes a pooled connection, waiting
/// for it as any request does (the pool's own wait timeout bounds it), and
/// runs one bounded compaction pass. `None` when the pool is closed.
///
/// The tick must not give up early on a busy pool. While every connection
/// stays in use, a tick that skips leaves the delta rows where they are, and
/// each counter read scans more of them the longer the load lasts.
pub(super) async fn run_fast_type_counts_compactor_tick(
    pool: &deadpool_postgres::Pool,
) -> Option<StorageResult<u64>> {
    let mut client = match pool.get().await {
        Ok(client) => client,
        Err(deadpool_postgres::PoolError::Closed) => return None,
        Err(error) => {
            return Some(Err(pg_error(format!(
                "fast type counts compaction got no connection: {error}"
            ))));
        }
    };
    Some(compact_fast_type_counts_once(&mut client).await)
}

#[derive(Debug, Default)]
struct CompactorFailureTracker {
    consecutive_failures: u32,
    warned: bool,
}

impl CompactorFailureTracker {
    fn record_failure(&mut self) -> Option<u32> {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if !self.warned && self.consecutive_failures >= FAST_TYPE_COUNTS_COMPACT_WARN_THRESHOLD {
            self.warned = true;
            Some(self.consecutive_failures)
        } else {
            None
        }
    }

    fn record_success(&mut self) -> Option<u32> {
        let recovered = if self.warned {
            Some(self.consecutive_failures)
        } else {
            None
        };
        self.consecutive_failures = 0;
        self.warned = false;
        recovered
    }
}

fn log_fast_type_counts_compactor_outcome(
    tracker: &mut CompactorFailureTracker,
    outcome: StorageResult<u64>,
) {
    match outcome {
        Ok(_) => {
            if let Some(failed_ticks) = tracker.record_success() {
                tracing::info!(
                    failed_ticks,
                    "fast type counts background compaction recovered"
                );
            }
        }
        Err(error) => {
            if let Some(failed_ticks) = tracker.record_failure() {
                tracing::warn!(
                    failed_ticks,
                    %error,
                    "fast type counts background compaction has failed {failed_ticks} \
                     consecutive ticks; uncompacted delta rows may accumulate until \
                     PostgreSQL or pool pressure clears"
                );
            } else {
                tracing::debug!(%error, "fast type counts compaction tick failed");
            }
        }
    }
}

/// Periodically folds `resource_type_count_deltas` into `resource_type_counts`
/// while `HFS_PG_FAST_TYPE_COUNTS=true`. Exits promptly once the last owning
/// [`super::PostgresBackend`] drops (closing `shutdown`) or the pool closes.
/// Never spawned when `HFS_PG_FAST_TYPE_COUNTS` is unset.
pub(crate) fn spawn_fast_type_counts_compactor(
    pool: deadpool_postgres::Pool,
    mut shutdown: tokio::sync::watch::Receiver<()>,
) {
    tokio::spawn(async move {
        let mut tracker = CompactorFailureTracker::default();
        loop {
            tokio::select! {
                biased;
                _ = shutdown.changed() => return,
                _ = tokio::time::sleep(FAST_TYPE_COUNTS_COMPACT_INTERVAL) => {}
            }
            match run_fast_type_counts_compactor_tick(&pool).await {
                None => return,
                Some(outcome) => log_fast_type_counts_compactor_outcome(&mut tracker, outcome),
            }
        }
    });
}

/// Rebuilds `idx_resources_patient_refs_v1` with `CREATE INDEX CONCURRENTLY`
/// in opt-in modes (`deferred` / `on_demand`) while the caller already holds
/// the cross-process exclusive advisory lock (`PATIENT_EXPORT_DEFER_LOCK_KEY`)
/// on either `client` or another idle session.
///
/// Runs outside a transaction, applies `maintenance_work_mem` and
/// `max_parallel_maintenance_workers` for the build, always resets those
/// session GUCs afterwards, verifies the resulting catalog entry is valid, and
/// removes any stale `search_index_deferred_indexes` row only once verified.
pub(super) async fn rebuild_patient_export_index_concurrently_locked(
    client: &tokio_postgres::Client,
    recorded_definition: Option<&str>,
) -> StorageResult<EnsurePatientExportIndexOutcome> {
    let must_drop = match patient_export_index_state(client).await {
        Ok(Some(true)) => {
            // Already valid (for example, a prior run crashed after
            // `CREATE INDEX CONCURRENTLY` finished and before deleting the
            // bookkeeping row). Clear any leftover defer record and succeed.
            let _ = delete_patient_export_defer_record(client).await;
            return Ok(EnsurePatientExportIndexOutcome::Ready);
        }
        Ok(None) => false,
        Ok(Some(false)) => {
            tracing::warn!("Rebuilding unusable patient export index");
            true
        }
        Err(error) => {
            tracing::warn!(%error, "Could not inspect patient export index; using JSON fallback");
            return Ok(EnsurePatientExportIndexOutcome::Failed);
        }
    };

    let work_mem = super::bulk_index_rebuild::build_maintenance_work_mem(
        std::env::var("HFS_PG_BULK_INDEX_MAINTENANCE_WORK_MEM")
            .ok()
            .as_deref(),
    );
    let create_sql = recorded_definition
        .map(super::bulk_index_rebuild::concurrent_index_definition)
        .unwrap_or_else(|| DEFAULT_PATIENT_EXPORT_INDEX_CREATE_SQL.to_string());

    // The configured timeout applies to every pooled session. Disable it only
    // for this potentially long concurrent build and raise maintenance work
    // memory / parallel workers, then unconditionally reset all three.
    if let Err(error) = client
        .batch_execute(&format!(
            "SET statement_timeout = 0; \
             SET maintenance_work_mem = '{work_mem}'; \
             SET max_parallel_maintenance_workers = 6"
        ))
        .await
    {
        let _ = client
            .batch_execute(
                "RESET statement_timeout; \
                 RESET maintenance_work_mem; \
                 RESET max_parallel_maintenance_workers",
            )
            .await;
        tracing::warn!(%error, "Could not configure session for patient export index build");
        return Ok(EnsurePatientExportIndexOutcome::Failed);
    }

    let build_result = async {
        if must_drop {
            client
                .batch_execute(&format!(
                    "DROP INDEX CONCURRENTLY IF EXISTS {PATIENT_EXPORT_INDEX_NAME}"
                ))
                .await?;
        }
        client.batch_execute(&create_sql).await
    }
    .await;

    client
        .batch_execute(
            "RESET statement_timeout; \
             RESET maintenance_work_mem; \
             RESET max_parallel_maintenance_workers",
        )
        .await
        .map_err(|e| {
            pg_error(format!(
                "restore session settings after patient index build: {e}"
            ))
        })?;

    if let Err(error) = build_result {
        tracing::warn!(%error, "Could not build patient export index; using JSON fallback");
        return Ok(EnsurePatientExportIndexOutcome::Failed);
    }

    match patient_export_index_state(client).await {
        Ok(Some(true)) => {
            if let Err(error) = delete_patient_export_defer_record(client).await {
                tracing::warn!(
                    %error,
                    "Built patient export index, but could not delete defer bookkeeping row"
                );
            }
            Ok(EnsurePatientExportIndexOutcome::Ready)
        }
        Ok(_) => {
            tracing::warn!(
                "Patient export index build did not produce a usable index; using JSON fallback"
            );
            Ok(EnsurePatientExportIndexOutcome::Failed)
        }
        Err(error) => {
            tracing::warn!(%error, "Could not verify patient export index; using JSON fallback");
            Ok(EnsurePatientExportIndexOutcome::Failed)
        }
    }
}

/// Opt-in (`deferred` startup and `on_demand` first export) variant of
/// [`ensure_patient_export_index_eager`]: runs outside a transaction and
/// acquires the cross-process exclusive patient export index advisory lock
/// non-blockingly before inspecting an absent/invalid index or running DDL, so:
///
/// * an active bulk ingest holding the shared lock is never interrupted;
/// * another process running `CREATE INDEX CONCURRENTLY` (whose in-progress
///   catalog entry temporarily reads `indisvalid = false`) is never dropped and
///   rebuilt behind its back;
/// * a stale `search_index_deferred_indexes` row left behind by a crashed
///   process (whose advisory lock is gone) no longer blocks an on-demand build.
pub(super) async fn ensure_patient_export_index_opt_in(
    client: &tokio_postgres::Client,
) -> StorageResult<EnsurePatientExportIndexOutcome> {
    match patient_export_index_state(client).await {
        Ok(Some(true)) => return Ok(EnsurePatientExportIndexOutcome::Ready),
        Ok(None) | Ok(Some(false)) => {}
        Err(error) => {
            tracing::warn!(%error, "Could not inspect patient export index; using JSON fallback");
            return Ok(EnsurePatientExportIndexOutcome::Failed);
        }
    }

    if !super::bulk_index_rebuild::try_exclusive_patient_export_lock(client).await? {
        tracing::info!(
            "Patient export index {PATIENT_EXPORT_INDEX_NAME} lock is held by another process \
             (active bulk ingest or concurrent build); using JSON fallback"
        );
        return Ok(EnsurePatientExportIndexOutcome::Busy);
    }

    let outcome = rebuild_patient_export_index_concurrently_locked(client, None).await;
    if let Err(error) =
        super::bulk_index_rebuild::unlock_exclusive_patient_export_lock(client).await
    {
        tracing::warn!(
            %error,
            "Failed to release patient export index advisory lock after build"
        );
    }
    outcome
}

const REFERENCE_PATTERN_INDEX_NAME: &str = "idx_search_reference_pattern";
const REFERENCE_PATTERN_COVERING_TEMP_NAME: &str = "idx_search_reference_pattern_covering_tmp";

/// Checks whether `index_name` exists on `search_index` in the current schema
/// with the opt-in covering shape: a valid, ready, live, non-unique btree on
/// `(tenant_id, resource_type, param_name, value_reference text_pattern_ops)`
/// with `INCLUDE (resource_id)` and predicate `value_reference IS NOT NULL`.
/// `None` means no index of that name on `search_index`; `Some(false)` means
/// one exists but is invalid or non-covering (the default deduplicated shape).
async fn covering_reference_index_state(
    client: &deadpool_postgres::Client,
    index_name: &str,
) -> StorageResult<Option<bool>> {
    let row = client
        .query_opt(
            "SELECT COALESCE(i.indisvalid AND i.indisready AND i.indislive
                    AND am.amname = 'btree'
                    AND NOT i.indisunique
                    AND i.indnkeyatts = 4
                    AND i.indnatts = 5
                    AND i.indexprs IS NULL
                    AND i.indkey[0] = a_tenant.attnum
                    AND i.indkey[1] = a_type.attnum
                    AND i.indkey[2] = a_param.attnum
                    AND i.indkey[3] = a_ref.attnum
                    AND i.indkey[4] = a_res.attnum
                    AND oc.opcname = 'text_pattern_ops'
                    AND replace(replace(pg_get_expr(i.indpred, i.indrelid), '(', ''), ')', '')
                        = 'value_reference IS NOT NULL', FALSE)
             FROM pg_class c
             JOIN pg_namespace n ON n.oid = c.relnamespace
             JOIN pg_index i ON i.indexrelid = c.oid
             JOIN pg_am am ON am.oid = c.relam
             LEFT JOIN pg_opclass oc ON oc.oid = i.indclass[3]
             JOIN pg_attribute a_tenant
               ON a_tenant.attrelid = i.indrelid AND a_tenant.attname = 'tenant_id'
              AND NOT a_tenant.attisdropped
             JOIN pg_attribute a_type
               ON a_type.attrelid = i.indrelid AND a_type.attname = 'resource_type'
              AND NOT a_type.attisdropped
             JOIN pg_attribute a_param
               ON a_param.attrelid = i.indrelid AND a_param.attname = 'param_name'
              AND NOT a_param.attisdropped
             JOIN pg_attribute a_ref
               ON a_ref.attrelid = i.indrelid AND a_ref.attname = 'value_reference'
              AND NOT a_ref.attisdropped
             JOIN pg_attribute a_res
               ON a_res.attrelid = i.indrelid AND a_res.attname = 'resource_id'
              AND NOT a_res.attisdropped
             WHERE n.nspname = current_schema()
               AND c.relname = $1
               AND i.indrelid = 'search_index'::regclass",
            &[&index_name],
        )
        .await
        .map_err(|e| {
            pg_error(format!(
                "inspect covering reference index ({index_name}): {e}"
            ))
        })?;
    Ok(row.map(|r| r.get(0)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReferenceIndexRole {
    /// Canonical `idx_search_reference_pattern`: must also match the HFS
    /// 4-key base signature or 5-column covering signature (regardless of
    /// `indisvalid`) before we touch or drop it.
    Canonical,
    /// Temporary `idx_search_reference_pattern_covering_tmp`: any non-unique,
    /// non-constraint index on `search_index` is accepted so `<4`-key or
    /// interrupted invalid temp indexes can be cleaned up and rebuilt.
    Temp,
}

/// Returns an error if a relation named `name` exists in the current schema
/// and is NOT a droppable non-unique index on `search_index` (rejecting
/// non-index relations, indexes on other tables, unique/primary indexes, and
/// constraint-backed indexes).
///
/// For [`ReferenceIndexRole::Canonical`], additionally verifies that an
/// existing index matches either the HFS 4-key base index signature or the
/// 5-column covering index signature (regardless of `indisvalid`) so a
/// custom/foreign index carrying that name is preserved untouched.
async fn reject_non_search_index_collision(
    client: &deadpool_postgres::Client,
    name: &str,
    label: &str,
    role: ReferenceIndexRole,
) -> StorageResult<()> {
    let row = client
        .query_opt(
            "SELECT c.relkind::text,
                    i.indrelid = 'search_index'::regclass,
                    COALESCE(i.indisunique, FALSE),
                    COALESCE(i.indisprimary, FALSE),
                    EXISTS (SELECT 1 FROM pg_constraint k WHERE k.conindid = c.oid),
                    COALESCE(
                        am.amname = 'btree'
                        AND NOT i.indisunique
                        AND NOT i.indisprimary
                        AND i.indexprs IS NULL
                        AND i.indnkeyatts = 4
                        AND i.indkey[0] = a_tenant.attnum
                        AND i.indkey[1] = a_type.attnum
                        AND i.indkey[2] = a_param.attnum
                        AND i.indkey[3] = a_ref.attnum
                        AND oc.opcname = 'text_pattern_ops'
                        AND replace(replace(pg_get_expr(i.indpred, i.indrelid), '(', ''), ')', '')
                            = 'value_reference IS NOT NULL'
                        AND (
                            i.indnatts = 4
                            OR (i.indnatts = 5 AND i.indkey[4] = a_res.attnum)
                        ),
                        FALSE
                    )
             FROM pg_class c
             JOIN pg_namespace n ON n.oid = c.relnamespace
             LEFT JOIN pg_index i ON i.indexrelid = c.oid
             LEFT JOIN pg_am am ON am.oid = c.relam
             LEFT JOIN pg_opclass oc ON oc.oid = i.indclass[3]
             LEFT JOIN pg_attribute a_tenant
               ON a_tenant.attrelid = i.indrelid AND a_tenant.attname = 'tenant_id'
              AND NOT a_tenant.attisdropped
             LEFT JOIN pg_attribute a_type
               ON a_type.attrelid = i.indrelid AND a_type.attname = 'resource_type'
              AND NOT a_type.attisdropped
             LEFT JOIN pg_attribute a_param
               ON a_param.attrelid = i.indrelid AND a_param.attname = 'param_name'
              AND NOT a_param.attisdropped
             LEFT JOIN pg_attribute a_ref
               ON a_ref.attrelid = i.indrelid AND a_ref.attname = 'value_reference'
              AND NOT a_ref.attisdropped
             LEFT JOIN pg_attribute a_res
               ON a_res.attrelid = i.indrelid AND a_res.attname = 'resource_id'
              AND NOT a_res.attisdropped
             WHERE n.nspname = current_schema() AND c.relname = $1",
            &[&name],
        )
        .await
        .map_err(|e| pg_error(format!("{label} failed (inspect {name}): {e}")))?;
    if let Some(row) = row {
        let relkind: String = row.get(0);
        let on_search_index: Option<bool> = row.get(1);
        let is_unique: bool = row.get(2);
        let is_primary: bool = row.get(3);
        let backs_constraint: bool = row.get(4);
        let matches_hfs_signature: bool = row.get(5);
        if relkind != "i"
            || on_search_index != Some(true)
            || is_unique
            || is_primary
            || backs_constraint
        {
            return Err(pg_error(format!(
                "{label} failed: relation '{name}' already exists and is not a droppable non-unique index on search_index"
            )));
        }
        if role == ReferenceIndexRole::Canonical && !matches_hfs_signature {
            return Err(pg_error(format!(
                "{label} failed: index '{name}' on search_index does not match the HFS reference pattern index signature"
            )));
        }
    }
    Ok(())
}

fn covering_reference_index_error(e: &dyn std::fmt::Display) -> crate::error::StorageError {
    pg_error(format!("covering reference index: {e}"))
}

/// Timeouts saved before running `CREATE`/`DROP INDEX CONCURRENTLY` for the
/// covering reference index and put back unconditionally afterwards.
struct CoveringIndexTimeouts {
    statement_timeout: String,
    lock_timeout: String,
}

/// Per-attempt lock wait cap for `CREATE INDEX CONCURRENTLY` and
/// `DROP INDEX CONCURRENTLY` during the opt-in covering reference index
/// upgrade, keeping startup from hanging indefinitely behind a long-running
/// transaction.
const COVERING_REF_CONCURRENT_LOCK_TIMEOUT: &str = "5s";
const COVERING_REF_CONCURRENT_DDL_ATTEMPTS: u32 = 3;
const COVERING_REF_RENAME_ATTEMPTS: u32 = 10;

/// Turns `statement_timeout` off and caps `lock_timeout` on this migration
/// session, returning the prior settings for [`restore_covering_index_timeouts`].
/// Disabling `statement_timeout` allows a long concurrent build to finish,
/// while bounding `lock_timeout` prevents startup from stalling indefinitely
/// behind a long-running transaction.
async fn configure_covering_index_timeouts(
    client: &deadpool_postgres::Client,
) -> StorageResult<CoveringIndexTimeouts> {
    let row = client
        .query_one(
            "SELECT current_setting('statement_timeout'), current_setting('lock_timeout')",
            &[],
        )
        .await
        .map_err(|e| covering_reference_index_error(&format!("read session timeouts: {e}")))?;
    let previous = CoveringIndexTimeouts {
        statement_timeout: row.get(0),
        lock_timeout: row.get(1),
    };
    client
        .batch_execute(&format!(
            "SET statement_timeout = 0; SET lock_timeout = '{COVERING_REF_CONCURRENT_LOCK_TIMEOUT}'"
        ))
        .await
        .map_err(|e| covering_reference_index_error(&format!("configure session timeouts: {e}")))?;
    Ok(previous)
}

async fn restore_covering_index_timeouts(
    client: &deadpool_postgres::Client,
    previous: &CoveringIndexTimeouts,
) -> Result<u64, tokio_postgres::Error> {
    client
        .execute(
            "SELECT set_config('statement_timeout', $1, false), \
                    set_config('lock_timeout', $2, false)",
            &[&previous.statement_timeout, &previous.lock_timeout],
        )
        .await
}

/// Runs a `DROP INDEX CONCURRENTLY` statement under the session's bounded
/// `lock_timeout`, retrying a few times on `LOCK_NOT_AVAILABLE` (`55P03`).
async fn drop_index_concurrently_with_retries(
    client: &deadpool_postgres::Client,
    index_name: &str,
    attempts: u32,
) -> StorageResult<()> {
    let sql = format!("DROP INDEX CONCURRENTLY IF EXISTS {index_name}");
    for attempt in 1..=attempts.max(1) {
        match client.batch_execute(&sql).await {
            Ok(()) => return Ok(()),
            Err(e)
                if e.code() == Some(&tokio_postgres::error::SqlState::LOCK_NOT_AVAILABLE)
                    && attempt < attempts =>
            {
                tracing::warn!(
                    "Covering reference index: lock timeout dropping {index_name}, attempt {attempt}/{attempts}"
                );
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Err(e) => return Err(covering_reference_index_error(&e)),
        }
    }
    Ok(())
}

/// Leaves a valid covering index under the temp name: reuses one a previous
/// run built and did not get to rename, rebuilds an invalid one (what an
/// interrupted `CREATE INDEX CONCURRENTLY` leaves behind), or builds it.
///
/// Runs under the session's bounded `lock_timeout` and retries a few times on
/// `LOCK_NOT_AVAILABLE` (`55P03`), cleaning up any invalid temp index between
/// attempts so startup never hangs indefinitely behind a long transaction.
async fn build_covering_temp_index(client: &deadpool_postgres::Client) -> StorageResult<()> {
    let create_sql = format!(
        "CREATE INDEX CONCURRENTLY {REFERENCE_PATTERN_COVERING_TEMP_NAME}
         ON search_index (tenant_id, resource_type, param_name, value_reference text_pattern_ops)
         INCLUDE (resource_id)
         WHERE value_reference IS NOT NULL"
    );

    for attempt in 1..=COVERING_REF_CONCURRENT_DDL_ATTEMPTS {
        match covering_reference_index_state(client, REFERENCE_PATTERN_COVERING_TEMP_NAME).await? {
            Some(true) => return Ok(()),
            Some(false) => {
                tracing::warn!(
                    "Rebuilding unusable {REFERENCE_PATTERN_COVERING_TEMP_NAME} for covering reference index"
                );
                drop_index_concurrently_with_retries(
                    client,
                    REFERENCE_PATTERN_COVERING_TEMP_NAME,
                    COVERING_REF_CONCURRENT_DDL_ATTEMPTS,
                )
                .await?;
            }
            None => {}
        }

        match client.batch_execute(&create_sql).await {
            Ok(()) => break,
            Err(e)
                if e.code() == Some(&tokio_postgres::error::SqlState::LOCK_NOT_AVAILABLE)
                    && attempt < COVERING_REF_CONCURRENT_DDL_ATTEMPTS =>
            {
                tracing::warn!(
                    "Covering reference index: lock timeout building {REFERENCE_PATTERN_COVERING_TEMP_NAME}, attempt {attempt}/{COVERING_REF_CONCURRENT_DDL_ATTEMPTS}"
                );
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Err(e) => return Err(covering_reference_index_error(&e)),
        }
    }

    if covering_reference_index_state(client, REFERENCE_PATTERN_COVERING_TEMP_NAME).await?
        != Some(true)
    {
        return Err(covering_reference_index_error(&format!(
            "{REFERENCE_PATTERN_COVERING_TEMP_NAME} is not a usable covering index after build"
        )));
    }
    Ok(())
}

/// Gives the covering temp index the name the old index had.
///
/// The rename can queue behind another session's lock on the index. A short
/// `lock_timeout`, retried, keeps this session from waiting in that queue
/// without bound: at most `COVERING_REF_RENAME_ATTEMPTS` tries of 2 s each,
/// 500 ms apart.
async fn rename_covering_temp_index_into_place(
    client: &mut deadpool_postgres::Client,
) -> StorageResult<()> {
    for attempt in 1..=COVERING_REF_RENAME_ATTEMPTS {
        let rename_res: Result<(), tokio_postgres::Error> = async {
            let tx = client.transaction().await?;
            tx.batch_execute("SET LOCAL lock_timeout = '2s'").await?;
            tx.batch_execute(&format!(
                "ALTER INDEX {REFERENCE_PATTERN_COVERING_TEMP_NAME}
                     RENAME TO {REFERENCE_PATTERN_INDEX_NAME}"
            ))
            .await?;
            tx.commit().await
        }
        .await;
        match rename_res {
            Ok(()) => break,
            Err(e)
                if e.code() == Some(&tokio_postgres::error::SqlState::LOCK_NOT_AVAILABLE)
                    && attempt < COVERING_REF_RENAME_ATTEMPTS =>
            {
                tracing::warn!(
                    "Covering reference index: waiting to rename {REFERENCE_PATTERN_COVERING_TEMP_NAME}, attempt {attempt}/{COVERING_REF_RENAME_ATTEMPTS}"
                );
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Err(e) => return Err(covering_reference_index_error(&e)),
        }
    }
    Ok(())
}

/// Builds the covering index beside the old one, then replaces the old one.
///
/// The old index is dropped only once the temp index is valid, so the planner
/// has a usable reference index at every moment. Between the drop and the
/// rename that index carries the temp name; a process that stops there leaves
/// a valid temp index, which the next opted-in startup renames without
/// building anything.
async fn swap_in_covering_reference_index(
    client: &mut deadpool_postgres::Client,
) -> StorageResult<()> {
    build_covering_temp_index(client).await?;
    drop_index_concurrently_with_retries(
        client,
        REFERENCE_PATTERN_INDEX_NAME,
        COVERING_REF_CONCURRENT_DDL_ATTEMPTS,
    )
    .await?;
    rename_covering_temp_index_into_place(client).await
}

/// Opt-in online upgrade of `idx_search_reference_pattern` to add
/// `INCLUDE (resource_id)` (`HFS_PG_COVERING_REFERENCE_INDEX=true`).
///
/// Runs under the schema advisory lock outside a transaction. Builds
/// `idx_search_reference_pattern_covering_tmp` `CONCURRENTLY` while the
/// existing index remains online, drops the old index `CONCURRENTLY` (zero
/// query gap), and renames the covering index into place — all under bounded
/// `lock_timeout`s with retries so startup cannot hang behind a long-running
/// transaction. Interrupted builds recover cleanly on the next startup.
///
/// Fails soft like [`ensure_patient_export_index_eager`]: any upgrade error logs a
/// warning and lets startup continue with the existing index. Only a failure
/// to restore the migration connection's session timeouts is returned so a
/// modified session is discarded rather than returned to the pool.
async fn ensure_covering_reference_index(
    client: &mut deadpool_postgres::Client,
) -> StorageResult<()> {
    if let Err(error) = reject_non_search_index_collision(
        client,
        REFERENCE_PATTERN_INDEX_NAME,
        "covering ref index",
        ReferenceIndexRole::Canonical,
    )
    .await
    {
        tracing::warn!(
            %error,
            "Covering reference index skipped; continuing startup with existing index"
        );
        return Ok(());
    }
    if let Err(error) = reject_non_search_index_collision(
        client,
        REFERENCE_PATTERN_COVERING_TEMP_NAME,
        "covering ref index",
        ReferenceIndexRole::Temp,
    )
    .await
    {
        tracing::warn!(
            %error,
            "Covering reference index skipped; continuing startup with existing index"
        );
        return Ok(());
    }

    let already_upgraded = match covering_reference_index_state(
        client,
        REFERENCE_PATTERN_INDEX_NAME,
    )
    .await
    {
        Ok(state) => state == Some(true),
        Err(error) => {
            tracing::warn!(
                %error,
                "Could not inspect covering reference index; continuing startup with existing index"
            );
            return Ok(());
        }
    };

    if already_upgraded {
        // Already upgraded. An index still carrying the temp name is a
        // leftover that every write would have to maintain: remove it.
        let has_stray_temp = match covering_reference_index_state(
            client,
            REFERENCE_PATTERN_COVERING_TEMP_NAME,
        )
        .await
        {
            Ok(state) => state.is_some(),
            Err(error) => {
                tracing::warn!(
                    %error,
                    "Could not inspect leftover {REFERENCE_PATTERN_COVERING_TEMP_NAME}; continuing startup"
                );
                return Ok(());
            }
        };
        if has_stray_temp {
            let previous_timeouts = match configure_covering_index_timeouts(client).await {
                Ok(previous) => previous,
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "Could not configure timeouts to clean up {REFERENCE_PATTERN_COVERING_TEMP_NAME}; continuing startup"
                    );
                    return Ok(());
                }
            };
            let dropped = drop_index_concurrently_with_retries(
                client,
                REFERENCE_PATTERN_COVERING_TEMP_NAME,
                COVERING_REF_CONCURRENT_DDL_ATTEMPTS,
            )
            .await;
            let restored = restore_covering_index_timeouts(client, &previous_timeouts).await;
            if let Err(error) = dropped {
                tracing::warn!(
                    %error,
                    "Could not clean up leftover {REFERENCE_PATTERN_COVERING_TEMP_NAME}; continuing startup"
                );
            }
            restored.map_err(|e| {
                covering_reference_index_error(&format!("restore session timeouts: {e}"))
            })?;
        }
        return Ok(());
    }

    let started = std::time::Instant::now();
    let previous_timeouts = match configure_covering_index_timeouts(client).await {
        Ok(previous) => previous,
        Err(error) => {
            tracing::warn!(
                %error,
                "Could not configure timeouts for covering reference index upgrade; continuing startup with existing index"
            );
            return Ok(());
        }
    };
    let swapped = swap_in_covering_reference_index(client).await;

    if let Err(error) = swapped {
        // An invalid temp index serves no query and still slows every write.
        // A valid one stays, for the next startup to rename. Clean up while
        // the bounded lock_timeout is still active so cleanup cannot hang.
        if matches!(
            covering_reference_index_state(client, REFERENCE_PATTERN_COVERING_TEMP_NAME).await,
            Ok(Some(false))
        ) && let Err(drop_error) =
            drop_index_concurrently_with_retries(client, REFERENCE_PATTERN_COVERING_TEMP_NAME, 1)
                .await
        {
            tracing::warn!(
                %drop_error,
                "Could not clean up invalid {REFERENCE_PATTERN_COVERING_TEMP_NAME}"
            );
        }
        restore_covering_index_timeouts(client, &previous_timeouts)
            .await
            .map_err(|e| {
                covering_reference_index_error(&format!("restore session timeouts: {e}"))
            })?;
        tracing::warn!(
            %error,
            "Covering reference index upgrade failed; continuing startup with existing index"
        );
        return Ok(());
    }

    restore_covering_index_timeouts(client, &previous_timeouts)
        .await
        .map_err(|e| covering_reference_index_error(&format!("restore session timeouts: {e}")))?;
    tracing::info!(
        elapsed_ms = started.elapsed().as_millis() as u64,
        "covering reference index: upgraded {REFERENCE_PATTERN_INDEX_NAME} with INCLUDE (resource_id)"
    );
    Ok(())
}

/// v23 -> v24: drop `fk_search_resource`.
///
/// `search_index` carried a composite FK to `resources` with `ON DELETE
/// CASCADE`. Postgres enforces that with a per-row `AFTER INSERT` trigger, and
/// `pg_stat_statements` for the import suite shows exactly what that costs:
///
/// ```text
/// exec_s  calls       query
///  500.3  39,516,106  SELECT 1 FROM ONLY "public"."resources" x WHERE ...
/// ```
///
/// 39.5M of the suite's 42.9M total statements — 92% — were this check, one per
/// index row inserted. The 500 s of execution time understates it: each also
/// pays trigger dispatch, its own snapshot, and a `FOR KEY SHARE` lock on the
/// parent row, which under concurrent writers turns into lock contention and
/// multixact WAL that this column does not attribute anywhere.
///
/// What the constraint bought was the guarantee that an index row cannot outlive
/// its resource. That guarantee does not actually rest on it: every path that
/// removes a `resources` row already deletes the matching `search_index` rows
/// first, in the same unit of work —
/// `purge` (one resource), `purge_all` (a type), and `purge_tenant_data` (a
/// tenant) each issue an explicit `DELETE FROM search_index` before the delete
/// from `resources`, and the update and soft-delete paths clear the index
/// through `delete_search_index`. The cascade never had anything left to do.
///
/// The obligation this moves onto the code is therefore already met, but it is
/// now load-bearing rather than belt-and-braces: **a new path that deletes from
/// `resources` must delete from `search_index` too.** The comments at those
/// call sites say so.
async fn migrate_v23_to_v24(client: &deadpool_postgres::Client) -> StorageResult<()> {
    client
        .execute(
            "ALTER TABLE search_index DROP CONSTRAINT IF EXISTS fk_search_resource",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Migration v23->v24 failed: {}", e)))?;

    Ok(())
}

/// v21 -> v22: restore the recent-first token index alongside v21's.
///
/// v21 dropped `idx_search_token_code_recent` on the reasoning that a value-first
/// key serves an equality predicate at every selectivity — true, and it fixed
/// `Observation?code` (1261 ms -> 255 ms p99). But it cost 50x on
/// `Observation?category` (38 ms -> 1693 ms) and 6x on `Encounter?status`, and
/// took the search suite from 1645 to 1065 RPS.
///
/// The isolated plan did not show it: single-value `category=laboratory` EXPLAINs
/// at 0.717 ms under v21, better than v20's 1.408 ms. The regression lives in
/// queries the plan capture did not model. The benchmark's token values include
/// comma lists —
///
/// ```text
/// category: "laboratory,vital-signs", "laboratory,vital-signs,survey"
/// code:     "8302-2,29463-7", "8480-6,8462-4,8867-4"
/// status:   "finished,in-progress", "finished,in-progress,planned"
/// ```
///
/// — roughly a fifth to a quarter of requests for those parameters, which is
/// precisely the tail a p99 reports. A comma list is an OR over several equality
/// tests. A recent-first index serves it as ONE stream already ordered by
/// `last_updated`, filtering the set membership as it goes, so the LIMIT still
/// stops at 22. A value-first key cannot: each value is its own ordered run, and
/// merging them into `last_updated DESC` order means sorting the whole match set
/// — ~500k rows for `category`.
///
/// So the two shapes are not redundant, they are complementary, and which one
/// wins depends on the predicate rather than on the data:
/// - one value, any selectivity -> value-first (v21's `idx_search_token_code`)
/// - several values, or a range -> recent-first (this index)
///
/// Both now exist and the planner picks per query. That is the same division v20
/// established for date and quantity, where the sparse range picks value-first
/// and the broad range picks recent-first — verified in plan sections V and U.
///
/// This re-adds 5.6 GB. The write path pays for it, which is a real cost on an
/// 11 GB host and the reason v21 was worth trying; the measurement says search
/// buys more than the write path loses.
async fn migrate_v21_to_v22(client: &deadpool_postgres::Client) -> StorageResult<()> {
    let index_stmts = ["CREATE INDEX IF NOT EXISTS idx_search_token_code_recent
         ON search_index (tenant_id, resource_type, param_name, last_updated DESC, resource_id ASC)
         INCLUDE (value_token_code)
         WHERE value_token_code IS NOT NULL"];

    for sql in index_stmts {
        client
            .execute(sql, &[])
            .await
            .map_err(|e| pg_error(format!("Migration v21->v22 failed: {}", e)))?;
    }

    Ok(())
}

/// v20 -> v21: fold the sort key into the token index instead of carrying a
/// second, recent-first copy of it.
///
/// v20 gave the fast path early termination by keying on
/// `(…, last_updated DESC, resource_id)` with the filter column as payload. For
/// a *range* predicate that is the only option: rows matching `value_date >= x`
/// are spread across the whole parameter slice, so nothing but the sort key can
/// lead the key. For an **equality** predicate it is the wrong trade, and run
/// 33003169681 shows what it cost:
///
/// ```text
/// idx_search_token_code_recent   18,522 scans   1,709,655,182 tuples read   5651 MB
/// idx_search_date_recent         19,459 scans       38,484,711 tuples read    463 MB
/// idx_search_quantity_recent     15,076 scans          948,762 tuples read    841 MB
/// ```
///
/// ~92,000 tuples read per scan against 1,977 and 63. A selective
/// `Observation?code=<rare LOINC>` walks ~92k index rows in `last_updated`
/// order before it collects 22 matches — the classic trap where `LIMIT` costing
/// assumes matches are spread uniformly along a scan ordered by something other
/// than the filtered column. It took that shape from 202 ms to 1261 ms p99.
///
/// An equality predicate does not have to choose. Putting the value ahead of
/// the sort key gives BOTH: the scan seeks straight to the one value, and
/// *within* that value the rows are already in `last_updated DESC, resource_id
/// ASC` order, so the LIMIT stops after 22 no matter how rare the code is.
/// Selectivity stops mattering, which is why this also removes the need for the
/// planner to choose between two token indexes at all — and the 5.6 GB
/// recent-first copy goes with it, which the write path gets back.
///
/// `value_token_system` moves to the payload. The `system|code` form filters it
/// from there during the same index-only scan; the `system|` form (system with
/// no code) is served by `idx_search_token`, which v19 documents and does not
/// touch.
///
/// Not applied to date or quantity: their predicates are ranges, and the two
/// index shapes v20 created remain the right answer there — the planner picks
/// value-first when the range is sparse (verified: plan section V) and
/// recent-first when it is broad (section U).
async fn migrate_v20_to_v21(client: &deadpool_postgres::Client) -> StorageResult<()> {
    let index_stmts = [
        "DROP INDEX IF EXISTS idx_search_token_code",
        "CREATE INDEX IF NOT EXISTS idx_search_token_code
         ON search_index (tenant_id, resource_type, param_name, value_token_code,
                          last_updated DESC, resource_id ASC)
         INCLUDE (value_token_system)
         WHERE value_token_code IS NOT NULL",
        // Subsumed by the above at every selectivity, and the largest index in
        // the schema at 5651 MB.
        "DROP INDEX IF EXISTS idx_search_token_code_recent",
    ];

    for sql in index_stmts {
        client
            .execute(sql, &[])
            .await
            .map_err(|e| pg_error(format!("Migration v20->v21 failed: {}", e)))?;
    }

    Ok(())
}

/// v19 -> v20: recent-first indexes so the fast path can terminate early.
///
/// Every search ends `ORDER BY last_updated DESC, id ASC LIMIT n`, and the
/// #279/v18 fast path takes that top-n from `search_index` directly:
///
/// ```sql
/// SELECT DISTINCT resource_id, last_updated FROM search_index
/// WHERE tenant_id = $1 AND resource_type = $2 AND <one membership test>
/// ORDER BY last_updated DESC, resource_id ASC LIMIT 22
/// ```
///
/// v18 put `last_updated` on those indexes as `INCLUDE (resource_id,
/// last_updated)`. **`INCLUDE` columns are payload, not key columns — they
/// cannot satisfy an `ORDER BY`.** So no index supplied the required order and
/// Postgres had to read every matching index row and sort it to find 22. v18
/// paid the storage for the column and got none of the ordering benefit, which
/// is why the shapes it targeted stayed slow (`Observation?date` p99 4075 ms,
/// `Observation?category` 4162 ms on run 32994869043) even after v19 freed
/// 13 GB of index footprint — ruling out cache pressure as the cause.
///
/// It also explains the regressions v18 introduced. Before v18 a shape like
/// `Encounter?class=AMB` could drive from `idx_resources_search`
/// (tenant_id, resource_type, last_updated DESC, id ASC), scanning `resources`
/// already in sort order and probing `search_index` per row, stopping after 22
/// — 18 ms. The fast path forced `search_index` to be the driver and replaced
/// that early termination with a full sort: 216 ms, a 12x regression.
///
/// These indexes put the sort key in the KEY, in the exact order the fast path
/// asks for, with the filter column as payload so the scan stays index-only.
/// Within a fixed (tenant_id, resource_type, param_name) — all bound by
/// equality — the remaining key order is precisely
/// `last_updated DESC, resource_id ASC`, so the `DISTINCT` becomes a streaming
/// `Unique` over presorted input and the `LIMIT` stops the scan.
///
/// The value-first indexes from v19 are KEPT alongside these: a *selective*
/// filter is still better served by seeking on the value and joining a handful
/// of rows, and a recent-first scan would have to walk the whole parameter
/// slice to find its 22 matches. Two shapes of index for two selectivity
/// regimes, with the planner choosing — rather than a gate in our SQL trying to
/// guess selectivity at build time, which it cannot see.
///
/// Partial, for the reason v19 gives: a row carrying a token value must not pay
/// an index insert into the date and quantity indexes.
async fn migrate_v19_to_v20(client: &deadpool_postgres::Client) -> StorageResult<()> {
    let index_stmts = [
        "CREATE INDEX IF NOT EXISTS idx_search_date_recent
         ON search_index (tenant_id, resource_type, param_name, last_updated DESC, resource_id ASC)
         INCLUDE (value_date)
         WHERE value_date IS NOT NULL",
        "CREATE INDEX IF NOT EXISTS idx_search_token_code_recent
         ON search_index (tenant_id, resource_type, param_name, last_updated DESC, resource_id ASC)
         INCLUDE (value_token_code)
         WHERE value_token_code IS NOT NULL",
        "CREATE INDEX IF NOT EXISTS idx_search_quantity_recent
         ON search_index (tenant_id, resource_type, param_name, last_updated DESC, resource_id ASC)
         INCLUDE (value_quantity_value, value_quantity_unit)
         WHERE value_quantity_value IS NOT NULL",
    ];

    for sql in index_stmts {
        client
            .execute(sql, &[])
            .await
            .map_err(|e| pg_error(format!("Migration v19->v20 failed: {}", e)))?;
    }

    Ok(())
}

/// v18 -> v19: make the value-column indexes partial.
///
/// `search_index` is one wide table holding every parameter of every resource
/// type, so for any given row almost every `value_*` column is NULL. An index
/// with no `WHERE` clause still carries an entry for every one of those NULL
/// rows, and — the part that actually costs — **every write pays an index
/// insert into every such index**. A row carrying one token value was inserting
/// into the number, quantity, canonical-quantity, uri, string, reference,
/// reference-display, token-display and identifier-type indexes as well.
///
/// Measured on run 32978436956 (689,080 resources): the index set totals 28 GB
/// against an 8.8 GB heap on an 11 GB Docker host. The schema already contained
/// the natural experiment — `idx_search_date`, partial since v16, is **344 MB**,
/// while `idx_search_quantity`, which has never carried a predicate, is
/// **5622 MB**. Same table, comparable population.
///
/// This is why import gains lagged so far behind crud (1.74x vs 4.24x) when
/// batching removed the write path's round trips in iteration 1: what remained
/// was index maintenance, and index maintenance was being paid on indexes the
/// row did not belong in.
///
/// Every predicate below is chosen so the planner can still prove the index
/// usable: `value_number = $1` (or any comparison, `LIKE`, or `ILIKE`) is strict
/// in its column and therefore implies `value_number IS NOT NULL`. No query
/// shape loses its index — including shapes this benchmark never exercises,
/// which is the whole reason these are rewritten as partial rather than dropped.
/// `idx_search_string` had 0 scans in that run and is *kept*: it is the only
/// index serving `:exact`, which the benchmark does not issue.
///
/// Deliberately NOT made partial:
/// - `idx_search_string_folded` (10,583 scans). The predicate is on
///   `COALESCE(value_string_folded, lower(value_string))`, and COALESCE is not
///   strict — it is non-NULL precisely when the folded column IS NULL and the
///   raw one is not. A `value_string_folded IS NOT NULL` predicate could not be
///   proved from it, so the index would silently stop being used.
/// - `idx_search_composite` (19,953 scans) and `idx_search_resource` (210,736
///   scans, the hottest index in the schema). Both key on `resource_id` with no
///   value column, and the per-resource probe does not constrain
///   `composite_group`, so a predicate on it would not be provable either.
///
/// Rebuilds take a `SHARE` lock. As with v15 and v18 these run at startup under
/// the `initialize_schema` advisory lock, before the instance serves traffic;
/// operators with a large existing database can pre-build the replacements
/// `CONCURRENTLY` by hand, after which `IF NOT EXISTS` makes this a no-op.
/// `CREATE INDEX CONCURRENTLY` is not used here for the reason given on v15: a
/// process death mid-build leaves an INVALID index that a later
/// `IF NOT EXISTS` would skip forever.
async fn migrate_v18_to_v19(client: &deadpool_postgres::Client) -> StorageResult<()> {
    let index_stmts = [
        // The largest index in the schema, and the only one v18 rebuilt while
        // leaving its (absent) predicate alone — date and token_code kept theirs.
        // Every quantity predicate is a range comparison on the value.
        "DROP INDEX IF EXISTS idx_search_quantity",
        "CREATE INDEX IF NOT EXISTS idx_search_quantity
         ON search_index (tenant_id, resource_type, param_name, value_quantity_value, value_quantity_unit)
         INCLUDE (resource_id, last_updated)
         WHERE value_quantity_value IS NOT NULL",
        // `numeric_predicate("value_number", ..)` — comparisons only.
        "DROP INDEX IF EXISTS idx_search_number",
        "CREATE INDEX IF NOT EXISTS idx_search_number
         ON search_index (tenant_id, resource_type, param_name, value_number)
         WHERE value_number IS NOT NULL",
        // UCUM-canonical quantity: a range on the canonical value, optionally
        // with `value_quantity_canonical_unit = $n`.
        "DROP INDEX IF EXISTS idx_search_quantity_canonical",
        "CREATE INDEX IF NOT EXISTS idx_search_quantity_canonical
         ON search_index (tenant_id, resource_type, param_name, value_quantity_canonical_unit, value_quantity_canonical_value)
         WHERE value_quantity_canonical_value IS NOT NULL",
        // `=` or a prefix LIKE; the text_pattern_ops sibling is already partial.
        "DROP INDEX IF EXISTS idx_search_reference",
        "CREATE INDEX IF NOT EXISTS idx_search_reference
         ON search_index (tenant_id, resource_type, param_name, value_reference)
         WHERE value_reference IS NOT NULL",
        // The `system|` form binds the system alone; this index is what serves it.
        //
        // SUPERSEDED BY v25, which appends `last_updated DESC, resource_id ASC`
        // as key columns. As written here the index has neither payload nor sort
        // key, so the `system|code` form — the top statement of the search suite
        // — heap-fetched every matching row and sorted the whole match set.
        "DROP INDEX IF EXISTS idx_search_token",
        "CREATE INDEX IF NOT EXISTS idx_search_token
         ON search_index (tenant_id, resource_type, param_name, value_token_system, value_token_code)
         WHERE value_token_system IS NOT NULL",
        // `:exact` — `value_string = $n` against the bare column.
        "DROP INDEX IF EXISTS idx_search_string",
        "CREATE INDEX IF NOT EXISTS idx_search_string
         ON search_index (tenant_id, resource_type, param_name, value_string)
         WHERE value_string IS NOT NULL",
        // `=`, prefix LIKE, ILIKE, and the `:below` form `$1 LIKE value_uri || '%'`
        // — all strict in value_uri.
        "DROP INDEX IF EXISTS idx_search_uri",
        "CREATE INDEX IF NOT EXISTS idx_search_uri
         ON search_index (tenant_id, resource_type, param_name, value_uri)
         WHERE value_uri IS NOT NULL",
        // `value_token_display ILIKE $n`.
        "DROP INDEX IF EXISTS idx_search_token_display",
        "CREATE INDEX IF NOT EXISTS idx_search_token_display
         ON search_index (tenant_id, resource_type, param_name, value_token_display)
         WHERE value_token_display IS NOT NULL",
        // `value_reference_display ILIKE $n`.
        "DROP INDEX IF EXISTS idx_search_reference_display",
        "CREATE INDEX IF NOT EXISTS idx_search_reference_display
         ON search_index (tenant_id, resource_type, param_name, value_reference_display)
         WHERE value_reference_display IS NOT NULL",
        // `:of-type` binds the system, the code, or both, and either alone must
        // still imply the predicate — hence the disjunction rather than a
        // predicate on the leading column only.
        "DROP INDEX IF EXISTS idx_search_identifier_type",
        "CREATE INDEX IF NOT EXISTS idx_search_identifier_type
         ON search_index (tenant_id, resource_type, param_name, value_identifier_type_system, value_identifier_type_code)
         WHERE value_identifier_type_system IS NOT NULL OR value_identifier_type_code IS NOT NULL",
        // `_contained` search always binds `is_contained = TRUE`, and virtually
        // no row is a contained-resource row. The sibling lookup at the other
        // call site binds `is_contained = FALSE` but reads a different index.
        "DROP INDEX IF EXISTS idx_search_contained",
        "CREATE INDEX IF NOT EXISTS idx_search_contained
         ON search_index (tenant_id, contained_type, is_contained, param_name)
         WHERE is_contained",
    ];

    for sql in index_stmts {
        client
            .execute(sql, &[])
            .await
            .map_err(|e| pg_error(format!("Migration v18->v19 failed: {}", e)))?;
    }

    Ok(())
}

/// v15 -> v16: covering indexes on token and date + wider MCV + date multivariate
/// stat (issue #281).
///
/// `idx_search_token_code` and `idx_search_date` are rebuilt with `INCLUDE (resource_id)`
/// so the subquery probes are index-only. `value_token_code` statistics are widened to
/// 4,000 and a matching multivariate stat is added for `value_date`, giving the planner
/// the same cross-column correlation data for date that token received in v14->v15.
async fn migrate_v15_to_v16(client: &deadpool_postgres::Client) -> StorageResult<()> {
    let index_stmts = [
        "DROP INDEX IF EXISTS idx_search_token_code",
        "CREATE INDEX IF NOT EXISTS idx_search_token_code
         ON search_index (tenant_id, resource_type, param_name, value_token_code, value_token_system)
         INCLUDE (resource_id)
         WHERE value_token_code IS NOT NULL",
        "DROP INDEX IF EXISTS idx_search_date",
        "CREATE INDEX IF NOT EXISTS idx_search_date
         ON search_index (tenant_id, resource_type, param_name, value_date)
         INCLUDE (resource_id)
         WHERE value_date IS NOT NULL",
    ];

    for sql in index_stmts {
        client
            .execute(sql, &[])
            .await
            .map_err(|e| pg_error(format!("Migration v15->v16 failed: {}", e)))?;
    }

    let stats_stmts = [
        "ALTER TABLE search_index ALTER COLUMN value_token_code SET STATISTICS 4000",
        "CREATE STATISTICS IF NOT EXISTS stx_search_type_param_date (mcv, dependencies)
         ON resource_type, param_name, value_date FROM search_index",
        "ANALYZE search_index",
    ];

    for sql in stats_stmts {
        if let Err(e) = client.execute(sql, &[]).await {
            tracing::warn!(
                "Migration v15->v16: optional statistics step failed (plans may be \
                 suboptimal, search remains correct): {}",
                e
            );
        }
    }

    Ok(())
}

/// v14 -> v15: search performance indexes (issue #224).
///
/// Purely additive — nothing is dropped and no query semantics change. Every index
/// here was validated against a 1.45M-row replica of the benchmark dataset: each
/// one is measurably used by the plans the query builder now emits, and the set as
/// a whole took a 30-client mixed search workload from 45 tps / 659 ms to
/// 112 tps / 267 ms.
///
/// Deliberately NOT added: an index on
/// `(tenant_id, resource_type, param_name, resource_id, composite_group)`. It looks
/// like the obvious fix for the composite timeout, and it *is* required by the
/// correlated-`EXISTS` formulation of that query (which runs in ~1 ms) — but with
/// the SQL we actually emit, Postgres never scans it (0 scans over a clean 30 s
/// run; it BitmapOrs the token and quantity indexes instead). It indexes every row
/// of `search_index`, so it would be pure write amplification on the import path.
/// See `build_composite_condition` for why the `EXISTS` form was rejected.
///
/// Also deliberately NOT dropped: `idx_search_token`. It reads as superseded by
/// the code-first `idx_search_token_code` added below, but the two serve
/// different shapes: `build_token_condition` emits `value_token_system = $n`
/// alone for the `system|` form, which has no leading equality on the code and
/// so cannot seek a code-first index — doubly so because `idx_search_token_code`
/// is partial on `value_token_code IS NOT NULL`. System-only token search has
/// this index or it has a scan.
///
/// Also deliberately NOT dropped: `idx_search_resource`. It reads as redundant (a
/// column prefix of `idx_search_composite`), but it is the per-resource probe in
/// the new plans and takes ~12M scans in a 30 s run — the hottest index in the
/// schema. It is also what serves the write path's and every purge path's
/// `DELETE FROM search_index WHERE tenant/type/resource_id`.
///
/// Index builds take a `SHARE` lock, blocking writes for their duration — measured
/// at ~6 s for this whole migration on 1.45M rows. Migrations run at startup before
/// the instance serves traffic, and `initialize_schema` holds an advisory lock, so
/// instances serialize rather than race. Operators upgrading a large database can
/// pre-build these `CONCURRENTLY` by hand; the `IF NOT EXISTS` clauses then make
/// this migration a no-op.
///
/// `CREATE INDEX CONCURRENTLY` is deliberately NOT used here: if the process dies
/// mid-build it leaves an `INVALID` index behind, and a later
/// `CREATE INDEX CONCURRENTLY IF NOT EXISTS` would see the name and skip it forever
/// — the index would silently never exist while the version marker claimed
/// otherwise.
async fn migrate_v14_to_v15(client: &deadpool_postgres::Client) -> StorageResult<()> {
    let stmts = [
        // Ordered pagination.
        //
        // Every search ends `ORDER BY last_updated DESC, id ASC LIMIT n`, but no
        // index supplied that order: `idx_resources_type` is (tenant_id,
        // resource_type) and `idx_resources_updated` is (tenant_id, last_updated).
        // So a low-selectivity filter (`category=laboratory`, `date=gt2015`)
        // materialized every matching row and sorted it to return 20.
        //
        // Column directions must be declared explicitly: a backward scan of
        // (last_updated, id) yields `id DESC`, which does not match `id ASC`. The
        // reverse of this index exactly serves the keyset "previous" page.
        "CREATE INDEX IF NOT EXISTS idx_resources_search
         ON resources (tenant_id, resource_type, last_updated DESC, id ASC)
         WHERE is_deleted = FALSE",
        // Token search, code-first.
        //
        // `idx_search_token` orders (…, value_token_system, value_token_code), but
        // the common forms bind the code alone (`code=8302-2`, `category=laboratory`,
        // `status=finished`, `class=AMB`). With `system` ahead of it, a code-only
        // search has no leading equality and degrades to scanning the param slice.
        // Code-first makes those an equality seek; `system|code` still seeks on both.
        "CREATE INDEX IF NOT EXISTS idx_search_token_code
         ON search_index (tenant_id, resource_type, param_name, value_token_code, value_token_system)
         WHERE value_token_code IS NOT NULL",
        // String search (`Patient?name=`, `Patient?address=`, `Organization?name=`).
        //
        // The predicate is `COALESCE(value_string_folded, lower(value_string)) LIKE $n`.
        // A btree can only serve a prefix `LIKE` under `text_pattern_ops` (the
        // default opclass is collation-aware and cannot), and it must index the
        // whole COALESCE expression — a plain index on `value_string_folded` does
        // not match it. The COALESCE is load-bearing: `value_string_folded` was
        // added in v10 and is populated only on write, never backfilled, so rows
        // predating the upgrade have NULL there and must fall back to the raw column.
        //
        // NOTE: this does NOT cover `:exact`. `text_pattern_ops` does serve plain
        // `=`, but this index is on the COALESCE *expression*, and `:exact` emits
        // `value_string = $n` against the bare column (build_string_condition),
        // which no expression index on a different expression can match. The
        // `:exact` shape is served by `idx_search_string` — which is why that
        // index is load-bearing rather than the redundant duplicate it appears
        // to be next to this one. Do not prune it.
        //
        // SUPERSEDED BY v25. As written here the index is unreachable: it is
        // partial on `value_string IS NOT NULL`, and `COALESCE(a, b) LIKE $n`
        // does not imply that (COALESCE is not strict), so Postgres may not use
        // it — 0 scans in run 33029355759 while the whole string load fell to
        // `idx_search_string_folded`. v25 rebuilds it with a covering payload,
        // and `build_string_condition` now emits the conjunct that makes the
        // predicate provable.
        "CREATE INDEX IF NOT EXISTS idx_search_string_folded_pattern
         ON search_index (tenant_id, resource_type, param_name,
                          (COALESCE(value_string_folded, lower(value_string))) text_pattern_ops)
         WHERE value_string IS NOT NULL",
        // Reference search and `_revinclude`.
        //
        // The predicate is `value_reference = $n OR value_reference LIKE $n || '/_history/%'`.
        // An OR is only index-usable when *every* arm is, and the default opclass
        // cannot serve the prefix LIKE — so the whole predicate degraded to a filter.
        "CREATE INDEX IF NOT EXISTS idx_search_reference_pattern
         ON search_index (tenant_id, resource_type, param_name, value_reference text_pattern_ops)
         WHERE value_reference IS NOT NULL",
    ];

    for sql in stmts {
        client
            .execute(sql, &[])
            .await
            .map_err(|e| pg_error(format!("Migration v14->v15 failed: {}", e)))?;
    }

    // Multivariate statistics.
    //
    // `search_index` is one wide table holding every parameter of every resource
    // type, so `value_token_code` mixes LOINC codes, Encounter statuses, ActCodes
    // and so on in a single column. Every token search binds all three of
    // `resource_type`, `param_name` and `value_token_code`, and the three are
    // near-perfectly correlated — only Encounter rows have `param_name = 'status'`,
    // and only those carry `'finished'`. Postgres has no way to know that, so it
    // multiplies the three independent marginals and lands orders of magnitude low.
    //
    // Measured on the benchmark dataset: `Encounter?status=finished` matches ALL
    // 65,659 Encounters, but was estimated at 1,832 rows — a 36x under-estimate.
    // On that estimate the planner materializes every matching id, heap-fetches all
    // 65k rows to sort them, and returns 21: 5,261 ms. With the correlation
    // captured it instead walks `idx_resources_search` in `last_updated` order and
    // stops after ~21 rows: 10.4 ms, 4 buffers. A zero-match value
    // (`status=missing-status`, 0.05 ms) and a high-match control
    // (`category=laboratory`, 11.8 ms) are unaffected.
    //
    // This is why the plain ANALYZE tried in #224 had no measurable effect: no
    // amount of per-column statistics can express a cross-column correlation, and
    // the planner was already picking the only plan its estimate justified.
    //
    // The MCV list must span all three columns. A two-column
    // (param_name, value_token_code) object — which is what this migration
    // originally shipped — still leaves `resource_type` to be multiplied in
    // independently, and the estimate stays wrong.
    //
    // Best-effort: extended statistics need no special privilege, but a failure
    // here costs plan quality, not correctness, so it must not block startup.
    let stats = [
        // A wide MCV list: the table holds many (type, param, code) combinations and
        // the ones we must get right — ('Encounter','status','finished'),
        // ('Observation','category','laboratory') — have to survive in it.
        "ALTER TABLE search_index ALTER COLUMN value_token_code SET STATISTICS 2000",
        "ALTER TABLE search_index ALTER COLUMN param_name SET STATISTICS 1000",
        "CREATE STATISTICS IF NOT EXISTS stx_search_type_param_token (mcv, dependencies)
         ON resource_type, param_name, value_token_code FROM search_index",
        "CREATE STATISTICS IF NOT EXISTS stx_search_type_param (dependencies)
         ON resource_type, param_name FROM search_index",
        // Superseded by the three-column object above; harmless if it was never
        // created, and dropped so ANALYZE does not pay for it twice.
        "DROP STATISTICS IF EXISTS stx_search_param_token",
    ];
    for sql in stats {
        if let Err(e) = client.execute(sql, &[]).await {
            tracing::warn!(
                "Migration v14->v15: optional statistics step failed (plans may be \
                 suboptimal, search remains correct): {}",
                e
            );
        }
    }

    Ok(())
}

/// v13 -> v14: Add the tenant registry, mirroring the SQLite v14 migration.
///
/// A canonical list of first-class tenants backing the admin
/// tenant-maintenance API (list / add / delete). Until now a tenant was only
/// ever an implicit identifier string; this table records the tenants that
/// have been explicitly provisioned, with an optional human-friendly display
/// name and a creation timestamp. Tenants that merely have data but were never
/// registered are still discoverable via a `GROUP BY tenant_id` on
/// `resources`; the registry adds the metadata that data alone cannot provide.
///
/// `created_at` is stored as RFC 3339 TEXT (not TIMESTAMPTZ) so the registry
/// reads back byte-identically across backends.
async fn migrate_v13_to_v14(client: &deadpool_postgres::Client) -> StorageResult<()> {
    client
        .execute(
            "CREATE TABLE IF NOT EXISTS tenants (
                id           TEXT PRIMARY KEY,
                display_name TEXT,
                created_at   TEXT NOT NULL DEFAULT \
                    to_char(now() AT TIME ZONE 'utc', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')
            )",
            &[],
        )
        .await
        .map_err(|e| pg_error(format!("Migration v13->v14 failed: {}", e)))?;
    Ok(())
}

fn pg_error(message: String) -> crate::error::StorageError {
    crate::error::StorageError::Backend(BackendError::Internal {
        backend_name: "postgres".to_string(),
        message,
        source: None,
    })
}

#[cfg(test)]
mod schema_version_tests {
    use super::*;
    use crate::error::StorageError;

    /// #2367: the refusal of a database that records a newer schema version
    /// names the database and both versions, and says nothing was changed.
    #[test]
    fn newer_schema_error_names_the_database_and_both_versions() {
        let error = newer_schema_error("fhir", SCHEMA_VERSION + 1, SCHEMA_VERSION);
        assert!(
            matches!(
                &error,
                StorageError::Backend(BackendError::Internal { backend_name, .. })
                    if backend_name == "postgres"
            ),
            "{error:?}"
        );
        let message = error.to_string();
        for expected in [
            "PostgreSQL database 'fhir'".to_string(),
            format!("has schema_version {}", SCHEMA_VERSION + 1),
            format!("the {SCHEMA_VERSION} this HFS build supports"),
            "the database was written by a newer HFS".to_string(),
            "The schema was not changed".to_string(),
            format!("supports schema version {} or later", SCHEMA_VERSION + 1),
        ] {
            assert!(message.contains(&expected), "{expected:?} not in {message}");
        }
    }

    #[test]
    fn fast_type_count_read_sql_locks_counts_before_deltas_and_matches_const() {
        let scalar = fast_type_count_scalar_sql("tenant_id = $1 AND resource_type = $2");
        let counts_pos = scalar.find("resource_type_counts").unwrap();
        let deltas_pos = scalar.find("resource_type_count_deltas").unwrap();
        assert!(counts_pos < deltas_pos);

        let grouped = fast_type_count_grouped_sql("resource_type", Some("tenant_id = $1"));
        assert!(
            grouped.find("resource_type_counts").unwrap()
                < grouped.find("resource_type_count_deltas").unwrap()
        );
        assert_eq!(
            COUNT_BY_TENANT_FAST_SQL,
            fast_type_count_grouped_sql("tenant_id", None)
        );
    }

    #[test]
    fn compactor_failure_tracker_warns_once_per_streak_and_logs_recovery() {
        use std::sync::{Arc, Mutex};

        const TARGET: &str = "helios_persistence::backends::postgres::schema";

        struct KeepSchemaCallsites;
        impl tracing::Subscriber for KeepSchemaCallsites {
            fn register_callsite(
                &self,
                meta: &'static tracing::Metadata<'static>,
            ) -> tracing::subscriber::Interest {
                if meta.target() == TARGET {
                    tracing::subscriber::Interest::sometimes()
                } else {
                    tracing::subscriber::Interest::never()
                }
            }
            fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
                false
            }
            fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }
            fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
            fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
            fn event(&self, _: &tracing::Event<'_>) {}
            fn enter(&self, _: &tracing::span::Id) {}
            fn exit(&self, _: &tracing::span::Id) {}
        }

        type Captured = Arc<Mutex<Vec<(tracing::Level, String)>>>;
        struct Capture(Captured);
        impl tracing::Subscriber for Capture {
            fn register_callsite(
                &self,
                meta: &'static tracing::Metadata<'static>,
            ) -> tracing::subscriber::Interest {
                if meta.target() == TARGET {
                    tracing::subscriber::Interest::sometimes()
                } else {
                    tracing::subscriber::Interest::never()
                }
            }
            fn enabled(&self, meta: &tracing::Metadata<'_>) -> bool {
                meta.target() == TARGET && *meta.level() <= tracing::Level::INFO
            }
            fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }
            fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
            fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
            fn event(&self, event: &tracing::Event<'_>) {
                if event.metadata().target() != TARGET {
                    return;
                }
                let level = *event.metadata().level();
                if level <= tracing::Level::INFO {
                    struct Msg(String);
                    impl tracing::field::Visit for Msg {
                        fn record_debug(
                            &mut self,
                            field: &tracing::field::Field,
                            value: &dyn std::fmt::Debug,
                        ) {
                            self.0.push_str(&format!("{}={:?} ", field.name(), value));
                        }
                    }
                    let mut msg = Msg(String::new());
                    event.record(&mut msg);
                    self.0.lock().unwrap().push((level, msg.0));
                }
            }
            fn enter(&self, _: &tracing::span::Id) {}
            fn exit(&self, _: &tracing::span::Id) {}
        }

        static PINNED: std::sync::OnceLock<[tracing::Dispatch; 2]> = std::sync::OnceLock::new();
        PINNED.get_or_init(|| {
            [
                tracing::Dispatch::new(KeepSchemaCallsites),
                tracing::Dispatch::new(KeepSchemaCallsites),
            ]
        });

        let events: Captured = Arc::new(Mutex::new(Vec::new()));
        let _guard = tracing::subscriber::set_default(Capture(Arc::clone(&events)));
        tracing::callsite::rebuild_interest_cache();

        let mut tracker = CompactorFailureTracker::default();
        // Healthy ticks stay silent.
        for _ in 0..5 {
            log_fast_type_counts_compactor_outcome(&mut tracker, Ok(0));
        }
        assert!(events.lock().unwrap().is_empty());

        // Short failure streak below threshold stays silent on failure and recovery.
        for _ in 0..(FAST_TYPE_COUNTS_COMPACT_WARN_THRESHOLD - 1) {
            log_fast_type_counts_compactor_outcome(&mut tracker, Err(pg_error("busy".into())));
        }
        log_fast_type_counts_compactor_outcome(&mut tracker, Ok(3));
        assert!(events.lock().unwrap().is_empty());

        // Reaching the threshold emits exactly one WARN for the whole streak.
        for _ in 0..(FAST_TYPE_COUNTS_COMPACT_WARN_THRESHOLD + 8) {
            log_fast_type_counts_compactor_outcome(&mut tracker, Err(pg_error("down".into())));
        }
        {
            let recorded = events.lock().unwrap();
            assert_eq!(recorded.len(), 1, "expected 1 WARN, got {recorded:?}");
            assert_eq!(recorded[0].0, tracing::Level::WARN);
            assert!(recorded[0].1.contains("consecutive ticks"));
        }

        // First healthy tick after a warned streak logs one INFO recovery; later ticks stay silent.
        log_fast_type_counts_compactor_outcome(&mut tracker, Ok(10));
        log_fast_type_counts_compactor_outcome(&mut tracker, Ok(0));
        {
            let recorded = events.lock().unwrap();
            assert_eq!(recorded.len(), 2, "expected WARN + INFO, got {recorded:?}");
            assert_eq!(recorded[1].0, tracing::Level::INFO);
            assert!(recorded[1].1.contains("recovered"));
        }

        // A second prolonged streak warns once again.
        for _ in 0..FAST_TYPE_COUNTS_COMPACT_WARN_THRESHOLD {
            log_fast_type_counts_compactor_outcome(&mut tracker, Err(pg_error("down2".into())));
        }
        let recorded = events.lock().unwrap();
        assert_eq!(recorded.len(), 3, "expected second WARN, got {recorded:?}");
        assert_eq!(recorded[2].0, tracing::Level::WARN);
    }
}

#[cfg(test)]
mod postgres_integration_migrations {
    use super::*;
    use chrono::Utc;
    use testcontainers::ImageExt;
    use testcontainers::runners::AsyncRunner;
    use testcontainers_modules::postgres::Postgres;
    use tokio::sync::{Mutex, OnceCell};
    use tokio_postgres::NoTls;

    use crate::backends::postgres::{
        PostgresBackend, PostgresConfig, PostgresPatientExportIndexMode,
    };
    use crate::core::bulk_submit_legacy::{
        LEGACY_REASON_CONFLICTING_DUPLICATE, LEGACY_REASON_EXACT_DUPLICATE,
        LEGACY_REASON_INVALID_DOMAIN,
    };
    use crate::error::{StorageError, StorageResult};

    struct SharedPg {
        host: String,
        port: u16,
        /// Kept alive for the test binary; the `container_cleanup` exit hook
        /// removes it at process exit.
        _container: testcontainers::ContainerAsync<Postgres>,
    }

    static SHARED_PG: OnceCell<SharedPg> = OnceCell::const_new();
    static POSTGRES_TEST_LOCK: Mutex<()> = Mutex::const_new(());

    async fn shared_pg() -> &'static SharedPg {
        SHARED_PG
            .get_or_init(|| async {
                let run_id = std::env::var("GITHUB_RUN_ID").unwrap_or_default();
                // `SHARED_PG` is a static and never dropped; the cleanup label
                // lets the exit hook remove the container.
                let container = crate::container_cleanup::with_cleanup_label(
                    Postgres::default()
                        .with_tag("16-alpine")
                        .with_label("github.run_id", &run_id),
                )
                .start()
                .await
                .expect("start PostgreSQL container");
                let host = container
                    .get_host()
                    .await
                    .expect("get PostgreSQL host")
                    .to_string();
                let port = container
                    .get_host_port_ipv4(5432)
                    .await
                    .expect("get PostgreSQL port");
                SharedPg {
                    host,
                    port,
                    _container: container,
                }
            })
            .await
    }

    async fn create_database(pg: &SharedPg, name: &str) -> PostgresBackend {
        let (admin, connection) = tokio_postgres::connect(
            &format!(
                "host={} port={} dbname=postgres user=postgres password=postgres",
                pg.host, pg.port
            ),
            NoTls,
        )
        .await
        .expect("connect to administrative PostgreSQL");
        tokio::spawn(connection);
        admin
            .execute(&format!("CREATE DATABASE {name}"), &[])
            .await
            .expect("create migration database");
        drop(admin);

        PostgresBackend::new(PostgresConfig {
            host: pg.host.clone(),
            port: pg.port,
            dbname: name.to_string(),
            user: "postgres".to_string(),
            password: Some("postgres".to_string()),
            max_connections: 2,
            ..Default::default()
        })
        .await
        .expect("connect migration test backend")
    }

    /// Records `version` unconditionally, lowering it if need be. This is how a
    /// fixture rewinds a database so a migration runs again, or plays a newer
    /// build; production writes go through [`set_schema_version`], which never
    /// lowers (#2367).
    async fn force_schema_version(
        client: &deadpool_postgres::Client,
        version: i32,
    ) -> StorageResult<()> {
        client
            .execute("DELETE FROM schema_version", &[])
            .await
            .map_err(|e| pg_error(format!("Failed to clear schema_version: {}", e)))?;

        client
            .execute(
                "INSERT INTO schema_version (version) VALUES ($1)",
                &[&version],
            )
            .await
            .map_err(|e| pg_error(format!("Failed to set schema_version: {}", e)))?;

        Ok(())
    }

    async fn create_v41_database(pg: &SharedPg, name: &str) -> PostgresBackend {
        let backend = create_database(pg, name).await;
        let mut client = backend.get_client().await.unwrap();
        initialize_schema(&mut client)
            .await
            .expect("initialize current schema fixture");
        client
            .execute("DROP INDEX idx_search_reference_target_id", &[])
            .await
            .expect("remove the v42 index from the fixture");
        force_schema_version(&client, 41)
            .await
            .expect("mark fixture as v41");
        assert_eq!(get_schema_version(&client).await.unwrap(), 41);
        backend
    }

    /// A database at v42: the current schema with v43's column, indexes and
    /// statistic taken back out and the two date indexes in their v42 form.
    async fn create_v42_database(pg: &SharedPg, name: &str) -> PostgresBackend {
        let backend = create_database(pg, name).await;
        let mut client = backend.get_client().await.unwrap();
        initialize_schema(&mut client)
            .await
            .expect("initialize current schema fixture");
        client
            .batch_execute(
                "DROP STATISTICS stx_search_type_param_date_end;
                 DROP INDEX idx_search_date_end;
                 DROP INDEX idx_search_date;
                 DROP INDEX idx_search_date_recent;
                 ALTER TABLE search_index DROP COLUMN value_date_end;
                 CREATE INDEX idx_search_date
                 ON search_index (tenant_id, resource_type, param_name, value_date)
                 INCLUDE (resource_id, last_updated)
                 WHERE value_date IS NOT NULL;
                 CREATE INDEX idx_search_date_recent
                 ON search_index (tenant_id, resource_type, param_name, last_updated DESC, resource_id ASC)
                 INCLUDE (value_date)
                 WHERE value_date IS NOT NULL;",
            )
            .await
            .expect("take v43 back out of the fixture");
        force_schema_version(&client, 42)
            .await
            .expect("mark fixture as v42");
        backend
    }

    /// A database at v48: the current schema without v49's live-tenant count
    /// index.
    async fn create_v48_database(pg: &SharedPg, name: &str) -> PostgresBackend {
        let backend = create_database(pg, name).await;
        let mut client = backend.get_client().await.unwrap();
        initialize_schema(&mut client)
            .await
            .expect("initialize current schema fixture");
        client
            .batch_execute("DROP INDEX idx_resources_live_tenant")
            .await
            .expect("remove the v49 index from the fixture");
        force_schema_version(&client, 48)
            .await
            .expect("mark fixture as v48");
        assert_eq!(live_tenant_count_index_state(&client).await.unwrap(), None);
        backend
    }

    async fn index_oid(client: &deadpool_postgres::Client, name: &str) -> u32 {
        client
            .query_one("SELECT to_regclass($1)::oid", &[&name])
            .await
            .expect("read index oid")
            .get(0)
    }

    async fn index_definition(client: &deadpool_postgres::Client, name: &str) -> Option<String> {
        client
            .query_opt(
                "SELECT indexdef FROM pg_indexes
                 WHERE schemaname = current_schema() AND indexname = $1",
                &[&name],
            )
            .await
            .expect("read index definition")
            .map(|row| row.get(0))
    }

    /// Every index of the current schema as `(name, definition)`, by name.
    async fn schema_indexes(client: &deadpool_postgres::Client) -> Vec<(String, String)> {
        client
            .query(
                "SELECT indexname::text, indexdef FROM pg_indexes
                 WHERE schemaname = current_schema() ORDER BY indexname",
                &[],
            )
            .await
            .expect("list indexes")
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect()
    }

    /// The rows of `schema_version`, ascending.
    async fn recorded_versions(client: &deadpool_postgres::Client) -> Vec<i32> {
        client
            .query("SELECT version FROM schema_version ORDER BY version", &[])
            .await
            .expect("read schema_version rows")
            .iter()
            .map(|row| row.get(0))
            .collect()
    }

    #[derive(Debug, PartialEq, Eq)]
    struct ReferenceTargetIndex {
        oid: i64,
        valid: bool,
        expression: String,
        predicate: String,
    }

    async fn reference_target_index(
        client: &deadpool_postgres::Client,
    ) -> Option<ReferenceTargetIndex> {
        client
            .query_opt(
                "SELECT i.indexrelid::oid::bigint,
                        i.indisvalid,
                        pg_get_expr(i.indexprs, i.indrelid, true),
                        pg_get_expr(i.indpred, i.indrelid, true)
                 FROM pg_index i
                 JOIN pg_class c ON c.oid = i.indexrelid
                 JOIN pg_namespace n ON n.oid = c.relnamespace
                 WHERE n.nspname = current_schema()
                   AND c.relname = 'idx_search_reference_target_id'",
                &[],
            )
            .await
            .expect("inspect reference target index")
            .map(|row| ReferenceTargetIndex {
                oid: row.get(0),
                valid: row.get(1),
                expression: row.get(2),
                predicate: row.get(3),
            })
    }

    async fn statement_timeout(client: &deadpool_postgres::Client) -> String {
        client
            .query_one("SELECT current_setting('statement_timeout')", &[])
            .await
            .expect("read statement_timeout")
            .get(0)
    }

    #[tokio::test]
    async fn postgres_integration_patient_export_index_startup_modes() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let backend = create_database(
            shared_pg().await,
            &format!("patient_export_modes_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        backend
            .init_schema_without_patient_export_index()
            .await
            .unwrap();
        let client = backend.get_client().await.unwrap();
        assert_eq!(get_schema_version(&client).await.unwrap(), SCHEMA_VERSION);
        assert_eq!(patient_export_index_state(&client).await.unwrap(), None);
        assert!(!backend.has_patient_export_index());
        // The live-tenant count index is a schema step, not an optional
        // capability: audit-only startup builds it too (#1911).
        assert_eq!(
            live_tenant_count_index_state(&client).await.unwrap(),
            Some(true)
        );

        // Search-offloaded (pg-es) initialization still builds and uses the
        // index: `$export` reads compartments from PostgreSQL (#1663).
        let mut offloaded = backend.clone();
        offloaded.set_search_offloaded(true);
        drop(client);
        offloaded.init_schema().await.unwrap();
        let client = backend.get_client().await.unwrap();
        assert_eq!(
            patient_export_index_state(&client).await.unwrap(),
            Some(true)
        );
        assert!(offloaded.has_patient_export_index());
        assert_eq!(
            live_tenant_count_index_state(&client).await.unwrap(),
            Some(true)
        );

        drop(client);
        backend.init_schema().await.unwrap();
        let client = backend.get_client().await.unwrap();
        assert!(backend.has_patient_export_index());
        assert!(offloaded.has_patient_export_index());
        let index_oid: u32 = client
            .query_one("SELECT 'idx_resources_patient_refs_v1'::regclass::oid", &[])
            .await
            .unwrap()
            .get(0);
        drop(client);
        backend.init_schema().await.unwrap();
        let client = backend.get_client().await.unwrap();
        assert_eq!(
            client
                .query_one("SELECT 'idx_resources_patient_refs_v1'::regclass::oid", &[])
                .await
                .unwrap()
                .get::<_, u32>(0),
            index_oid,
            "reinitialization must reuse the valid index"
        );

        // Audit-only initialization clears a capability already shared by clones.
        drop(client);
        backend
            .init_schema_without_patient_export_index()
            .await
            .unwrap();
        let client = backend.get_client().await.unwrap();
        assert!(!backend.has_patient_export_index());
        assert_eq!(
            patient_export_index_state(&client).await.unwrap(),
            Some(true)
        );
    }

    #[tokio::test]
    async fn postgres_integration_composite_slot_migration_and_layout_probe_index() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let backend = create_database(
            shared_pg().await,
            &format!("hfs1407_r1_slots_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        let mut client = backend.get_client().await.unwrap();
        initialize_schema(&mut client).await.unwrap();
        assert_eq!(read_index_layout(&client).await, IndexLayout::Denormalized);
        for name in [
            "idx_search_composite_legacy_token",
            "idx_search_composite_legacy_number",
        ] {
            assert!(index_definition(&client, name).await.is_none());
        }
        assert!(
            index_definition(&client, "idx_search_composite_legacy")
                .await
                .is_none()
        );
        assert!(
            index_definition(&client, "idx_search_contained_composite_legacy")
                .await
                .is_some()
        );
        client.batch_execute(
            "ALTER TABLE search_index DROP COLUMN composite_slot CASCADE;
             INSERT INTO search_index (tenant_id, resource_type, resource_id, param_name,
                 composite_group, value_token_code)
             VALUES ('t', 'Observation', 'old', 'pair', 7, 'A');
             INSERT INTO search_index (tenant_id, resource_type, resource_id, param_name,
                 composite_group, value_token_code, is_contained, contained_type, contained_local_id)
             VALUES ('t', 'Observation', 'container', 'pair', 7, 'A', TRUE, 'Observation', 'child');",
        ).await.unwrap();
        force_schema_version(&client, 47).await.unwrap();
        initialize_schema(&mut client).await.unwrap();
        assert_eq!(get_schema_version(&client).await.unwrap(), SCHEMA_VERSION);
        assert_eq!(client.query_one("SELECT COUNT(*) FROM search_index WHERE composite_group = 7 AND value_token_code = 'A' AND composite_slot IS NULL", &[]).await.unwrap().get::<_, i64>(0), 2);
        assert!(
            index_definition(&client, "idx_search_composite_legacy")
                .await
                .is_none()
        );
        client
            .execute(
                "UPDATE search_index SET composite_slot = 2 WHERE resource_id = 'old'",
                &[],
            )
            .await
            .unwrap();
        migrate_v47_to_v48(&mut client).await.unwrap();
        assert_eq!(
            client
                .query_one(
                    "SELECT composite_slot FROM search_index WHERE resource_id = 'old'",
                    &[]
                )
                .await
                .unwrap()
                .get::<_, i32>(0),
            2
        );

        // Changing the recorded layout after migration must acquire the
        // ordinary probe index on the next locked initialization.
        let timeout_before: String = client
            .query_one("SHOW statement_timeout", &[])
            .await
            .unwrap()
            .get(0);
        client
            .batch_execute(
                "CREATE TABLE probe_ddl_timeouts (setting TEXT NOT NULL);
             CREATE FUNCTION capture_probe_timeout() RETURNS event_trigger LANGUAGE plpgsql AS $$
             BEGIN
                INSERT INTO probe_ddl_timeouts SELECT current_setting('statement_timeout')
                FROM pg_event_trigger_ddl_commands()
                WHERE object_identity LIKE 'public.idx_search_composite_legacy%';
             END $$;
             CREATE EVENT TRIGGER capture_probe_timeout ON ddl_command_end
             WHEN TAG IN ('CREATE INDEX') EXECUTE FUNCTION capture_probe_timeout()",
            )
            .await
            .unwrap();
        client
            .execute("UPDATE search_index_layout SET layout = 'legacy'", &[])
            .await
            .unwrap();
        initialize_schema(&mut client).await.unwrap();
        let timeout_after: String = client
            .query_one("SHOW statement_timeout", &[])
            .await
            .unwrap()
            .get(0);
        let ddl_timeouts: Vec<String> = client
            .query("SELECT setting FROM probe_ddl_timeouts", &[])
            .await
            .unwrap()
            .iter()
            .map(|row| row.get(0))
            .collect();
        assert_eq!(
            ddl_timeouts,
            vec!["0"; 3],
            "all three ordinary DDL scans must be outside the query timeout"
        );
        assert_eq!(
            timeout_after, timeout_before,
            "SET LOCAL restores the caller's timeout"
        );
        eprintln!(
            "legacy probe DDL timeouts={ddl_timeouts:?}; restored statement_timeout={timeout_after}"
        );
        let definition = index_definition(&client, "idx_search_composite_legacy")
            .await
            .unwrap();
        for predicate in [
            "composite_slot IS NULL",
            "composite_group IS NOT NULL",
            "is_contained = false",
        ] {
            assert!(
                definition.contains(predicate),
                "missing {predicate}: {definition}"
            );
        }
        for (name, predicates) in [
            (
                "idx_search_composite_legacy_token",
                vec!["value_token_code_2 IS NULL", "value_token_system_2 IS NULL"],
            ),
            (
                "idx_search_composite_legacy_number",
                vec!["value_number_2 IS NULL"],
            ),
        ] {
            let definition = index_definition(&client, name).await.unwrap();
            for predicate in predicates {
                assert!(definition.contains(predicate), "{definition}");
            }
        }
        let oid: u32 = client
            .query_one("SELECT 'idx_search_composite_legacy'::regclass::oid", &[])
            .await
            .unwrap()
            .get(0);
        initialize_schema(&mut client).await.unwrap();
        assert_eq!(
            client
                .query_one("SELECT 'idx_search_composite_legacy'::regclass::oid", &[])
                .await
                .unwrap()
                .get::<_, u32>(0),
            oid
        );
        assert!(
            index_definition(&client, "idx_search_contained_composite_legacy")
                .await
                .is_some()
        );
    }

    #[tokio::test]
    async fn postgres_integration_patient_export_index_repairs_unusable_indexes() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let backend = create_database(
            shared_pg().await,
            &format!("patient_export_repair_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        backend.init_schema().await.unwrap();
        let client = backend.get_client().await.unwrap();
        // Simulate the catalog state left by an interrupted concurrent build.
        client
            .execute(
                "UPDATE pg_index SET indisvalid = FALSE
                 WHERE indexrelid = 'idx_resources_patient_refs_v1'::regclass",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(
            patient_export_index_state(&client).await.unwrap(),
            Some(false)
        );
        drop(client);
        backend.init_schema().await.unwrap();
        let client = backend.get_client().await.unwrap();
        assert!(backend.has_patient_export_index());
        assert_eq!(
            patient_export_index_state(&client).await.unwrap(),
            Some(true)
        );

        // A valid index under the expected name must also have the right shape.
        client
            .batch_execute(
                "DROP INDEX idx_resources_patient_refs_v1;
                 CREATE INDEX idx_resources_patient_refs_v1 ON resources (id)",
            )
            .await
            .unwrap();
        assert_eq!(
            patient_export_index_state(&client).await.unwrap(),
            Some(false)
        );
        drop(client);
        backend.init_schema().await.unwrap();
        let client = backend.get_client().await.unwrap();
        assert!(backend.has_patient_export_index());
        assert_eq!(
            patient_export_index_state(&client).await.unwrap(),
            Some(true)
        );
    }

    #[tokio::test]
    async fn postgres_integration_patient_export_index_build_failure_retries() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let backend = create_database(
            shared_pg().await,
            &format!("patient_export_retry_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        backend
            .init_schema_without_patient_export_index()
            .await
            .unwrap();
        let client = backend.get_client().await.unwrap();
        // A conflicting relation lets migrations succeed but rejects CREATE INDEX.
        client
            .batch_execute("CREATE TABLE idx_resources_patient_refs_v1 (id text)")
            .await
            .unwrap();
        assert_eq!(patient_export_index_state(&client).await.unwrap(), None);
        drop(client);
        backend.init_schema().await.unwrap();
        assert!(!backend.has_patient_export_index());
        let client = backend.get_client().await.unwrap();
        assert_eq!(patient_export_index_state(&client).await.unwrap(), None);
        // Inspect both pool sessions, including the one used for the index build.
        let other_client = backend.get_client().await.unwrap();
        assert_eq!(statement_timeout(&client).await, "30s");
        assert_eq!(statement_timeout(&other_client).await, "30s");
        drop(other_client);

        client
            .batch_execute("DROP TABLE idx_resources_patient_refs_v1")
            .await
            .unwrap();
        drop(client);
        backend.init_schema().await.unwrap();
        assert!(backend.has_patient_export_index());
        let client = backend.get_client().await.unwrap();
        assert_eq!(
            patient_export_index_state(&client).await.unwrap(),
            Some(true)
        );
        // Inspect both pool sessions, including the one used for the index build.
        let other_client = backend.get_client().await.unwrap();
        assert_eq!(statement_timeout(&client).await, "30s");
        assert_eq!(statement_timeout(&other_client).await, "30s");
        drop(other_client);
    }

    async fn migrate_through_v36(client: &deadpool_postgres::Client) -> StorageResult<()> {
        assert_eq!(get_schema_version(client).await?, 0);
        create_schema_v1(client).await?;
        set_schema_version(client, 1).await?;
        migrate_v1_to_v2(client).await?;
        set_schema_version(client, 2).await?;
        migrate_v2_to_v3(client).await?;
        set_schema_version(client, 3).await?;
        migrate_v3_to_v4(client).await?;
        set_schema_version(client, 4).await?;
        migrate_v4_to_v5(client).await?;
        set_schema_version(client, 5).await?;
        migrate_v5_to_v6(client).await?;
        set_schema_version(client, 6).await?;
        migrate_v6_to_v7(client).await?;
        set_schema_version(client, 7).await?;
        migrate_v7_to_v8(client).await?;
        set_schema_version(client, 8).await?;
        migrate_v8_to_v9(client).await?;
        set_schema_version(client, 9).await?;
        migrate_v9_to_v10(client).await?;
        set_schema_version(client, 10).await?;
        migrate_v10_to_v11(client).await?;
        set_schema_version(client, 11).await?;
        migrate_v11_to_v12(client).await?;
        set_schema_version(client, 12).await?;
        migrate_v12_to_v13(client).await?;
        set_schema_version(client, 13).await?;
        migrate_v13_to_v14(client).await?;
        set_schema_version(client, 14).await?;
        migrate_v14_to_v15(client).await?;
        set_schema_version(client, 15).await?;
        migrate_v15_to_v16(client).await?;
        set_schema_version(client, 16).await?;
        migrate_v16_to_v17(client).await?;
        set_schema_version(client, 17).await?;
        migrate_v17_to_v18(client).await?;
        set_schema_version(client, 18).await?;
        migrate_v18_to_v19(client).await?;
        set_schema_version(client, 19).await?;
        migrate_v19_to_v20(client).await?;
        set_schema_version(client, 20).await?;
        migrate_v20_to_v21(client).await?;
        set_schema_version(client, 21).await?;
        migrate_v21_to_v22(client).await?;
        set_schema_version(client, 22).await?;
        migrate_v22_to_v23(client).await?;
        set_schema_version(client, 23).await?;
        migrate_v23_to_v24(client).await?;
        set_schema_version(client, 24).await?;
        migrate_v24_to_v25(client).await?;
        set_schema_version(client, 25).await?;
        migrate_v25_to_v26(client).await?;
        set_schema_version(client, 26).await?;
        migrate_v26_to_v27(client).await?;
        set_schema_version(client, 27).await?;
        migrate_v27_to_v28(client).await?;
        set_schema_version(client, 28).await?;
        migrate_v28_to_v29(client).await?;
        set_schema_version(client, 29).await?;
        migrate_v29_to_v30(client).await?;
        set_schema_version(client, 30).await?;
        migrate_v30_to_v31(client).await?;
        set_schema_version(client, 31).await?;
        migrate_v31_to_v32(client).await?;
        set_schema_version(client, 32).await?;
        migrate_v32_to_v33(client).await?;
        set_schema_version(client, 33).await?;
        migrate_v33_to_v34(client).await?;
        set_schema_version(client, 34).await?;
        migrate_v34_to_v35(client).await?;
        set_schema_version(client, 35).await?;
        migrate_v35_to_v36(client).await?;
        set_schema_version(client, 36).await?;
        assert_eq!(get_schema_version(client).await?, 36);
        Ok(())
    }

    async fn seed_submission(
        client: &deadpool_postgres::Client,
        tenant: &str,
        submitter: &str,
        submission: &str,
    ) {
        client
            .execute(
                "INSERT INTO bulk_submissions
                 (tenant_id, submitter, submission_id, status, created_at, updated_at)
                 VALUES ($1, $2, $3, 'complete', $4, $4)",
                &[&tenant, &submitter, &submission, &Utc::now()],
            )
            .await
            .expect("seed submission");
    }

    #[allow(clippy::too_many_arguments)] // Explicit legacy-schema fixture columns.
    async fn seed_manifest(
        client: &deadpool_postgres::Client,
        tenant: &str,
        submitter: &str,
        submission: &str,
        manifest: &str,
        url: Option<&str>,
        status: &str,
        fencing_token: i64,
    ) {
        client
            .execute(
                "INSERT INTO bulk_manifests
                 (tenant_id, submitter, submission_id, manifest_id, manifest_url,
                  status, added_at, fencing_token)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
                &[
                    &tenant,
                    &submitter,
                    &submission,
                    &manifest,
                    &url,
                    &status,
                    &Utc::now(),
                    &fencing_token,
                ],
            )
            .await
            .expect("seed manifest");
    }

    #[allow(clippy::too_many_arguments)] // Explicit legacy-schema fixture columns.
    async fn seed_file(
        client: &deadpool_postgres::Client,
        tenant: &str,
        submitter: &str,
        submission: &str,
        url: Option<&str>,
        file_type: &str,
        resource_type: Option<&str>,
        part_index: i32,
        fencing_token: i64,
        file_path: &str,
        line_count: i64,
        byte_count: i64,
        count_severity: Option<&str>,
    ) -> i64 {
        client
            .query_one(
                "INSERT INTO bulk_submit_files
                 (tenant_id, submitter, submission_id, manifest_url, file_type,
                  resource_type, part_index, fencing_token, file_path, line_count,
                  byte_count, count_severity, created_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
                 RETURNING id",
                &[
                    &tenant,
                    &submitter,
                    &submission,
                    &url,
                    &file_type,
                    &resource_type,
                    &part_index,
                    &fencing_token,
                    &file_path,
                    &line_count,
                    &byte_count,
                    &count_severity,
                    &Utc::now(),
                ],
            )
            .await
            .expect("seed file")
            .get::<_, i64>(0)
    }

    async fn classification(
        client: &deadpool_postgres::Client,
        id: i64,
    ) -> (Option<String>, Option<String>) {
        let row = client
            .query_one(
                "SELECT manifest_id, publication_excluded_reason
                 FROM bulk_submit_files WHERE id = $1",
                &[&id],
            )
            .await
            .expect("read artifact classification");
        (row.get(0), row.get(1))
    }

    async fn publication_marker(
        client: &deadpool_postgres::Client,
        tenant: &str,
        submitter: &str,
        submission: &str,
        manifest: &str,
    ) -> (Option<i64>, Option<String>, Option<String>, Option<String>) {
        let row = client
            .query_one(
                "SELECT published_token, publication_status, publication_error_message,
                        publication_worker_id
                 FROM bulk_manifests
                 WHERE tenant_id = $1 AND submitter = $2
                   AND submission_id = $3 AND manifest_id = $4",
                &[&tenant, &submitter, &submission, &manifest],
            )
            .await
            .expect("read publication marker");
        (row.get(0), row.get(1), row.get(2), row.get(3))
    }

    async fn index_count(client: &deadpool_postgres::Client) -> i64 {
        client
            .query_one(
                "SELECT COUNT(*) FROM pg_indexes
                 WHERE schemaname = current_schema()
                   AND indexname IN (
                       'idx_bulk_submit_files_artifact_null',
                       'idx_bulk_submit_files_artifact_not_null'
                   )",
                &[],
            )
            .await
            .expect("count publication indexes")
            .get::<_, i64>(0)
    }

    async fn column_type(
        client: &deadpool_postgres::Client,
        table: &str,
        column: &str,
    ) -> Option<String> {
        client
            .query_opt(
                "SELECT data_type FROM information_schema.columns
                 WHERE table_schema = current_schema()
                   AND table_name = $1 AND column_name = $2",
                &[&table, &column],
            )
            .await
            .expect("read column type")
            .map(|row| row.get(0))
    }

    #[tokio::test]
    async fn postgres_integration_v36_to_v37_classifies_and_enforces_uniqueness() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let pg = shared_pg().await;
        let backend = create_database(
            pg,
            &format!("hfs_v37_test_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        let client = backend.get_client().await.unwrap();
        migrate_through_v36(&client).await.unwrap();

        // Same submitter/submission/URL/token in two tenant scopes must both
        // be assigned. This is a direct regression for cross-scope bleed.
        let mut shared_rows = Vec::new();
        for tenant in ["tenant-a", "tenant-b"] {
            seed_submission(&client, tenant, "alice", "shared-submission").await;
            seed_manifest(
                &client,
                tenant,
                "alice",
                "shared-submission",
                "shared-manifest",
                Some("https://provider/shared.json"),
                "completed",
                1,
            )
            .await;
            let shared = seed_file(
                &client,
                tenant,
                "alice",
                "shared-submission",
                Some("https://provider/shared.json"),
                "output",
                Some("Patient"),
                0,
                1,
                "shared/path.ndjson",
                1,
                10,
                None,
            )
            .await;
            shared_rows.push(shared);
        }

        seed_submission(&client, "tenant-a", "alice", "terminal-submission").await;
        seed_manifest(
            &client,
            "tenant-a",
            "alice",
            "terminal-submission",
            "manifest-completed",
            Some("https://provider/completed.json"),
            "completed",
            2,
        )
        .await;
        seed_manifest(
            &client,
            "tenant-a",
            "alice",
            "terminal-submission",
            "manifest-failed",
            Some("https://provider/failed.json"),
            "failed",
            3,
        )
        .await;
        let completed = seed_file(
            &client,
            "tenant-a",
            "alice",
            "terminal-submission",
            Some("https://provider/completed.json"),
            "output",
            Some("Patient"),
            0,
            2,
            "completed/output-0.ndjson",
            1,
            10,
            None,
        )
        .await;
        let failed = seed_file(
            &client,
            "tenant-a",
            "alice",
            "terminal-submission",
            Some("https://provider/failed.json"),
            "error",
            Some("OperationOutcome"),
            0,
            3,
            "failed/error-0.ndjson",
            2,
            20,
            Some(r#"{"error":2,"warning":1}"#),
        )
        .await;
        let exact_duplicate = seed_file(
            &client,
            "tenant-a",
            "alice",
            "terminal-submission",
            Some("https://provider/completed.json"),
            "output",
            Some("Patient"),
            0,
            2,
            "completed/output-0.ndjson",
            1,
            10,
            None,
        )
        .await;

        seed_submission(&client, "tenant-a", "alice", "typed-submission").await;
        seed_manifest(
            &client,
            "tenant-a",
            "alice",
            "typed-submission",
            "manifest-typed",
            Some("https://provider/types.json"),
            "completed",
            4,
        )
        .await;
        let null_type = seed_file(
            &client,
            "tenant-a",
            "alice",
            "typed-submission",
            Some("https://provider/types.json"),
            "output",
            None,
            0,
            4,
            "types/null.ndjson",
            1,
            10,
            None,
        )
        .await;
        let empty_type = seed_file(
            &client,
            "tenant-a",
            "alice",
            "typed-submission",
            Some("https://provider/types.json"),
            "output",
            Some(""),
            0,
            4,
            "types/empty.ndjson",
            1,
            10,
            None,
        )
        .await;

        let mut quarantined = Vec::new();
        for (submission, malformed) in [("conflict", false), ("malformed", true)] {
            seed_submission(&client, "tenant-a", "alice", submission).await;
            seed_manifest(
                &client,
                "tenant-a",
                "alice",
                submission,
                submission,
                Some("https://provider/quarantine"),
                "completed",
                9,
            )
            .await;
            let row = seed_file(
                &client,
                "tenant-a",
                "alice",
                submission,
                Some("https://provider/quarantine"),
                "error",
                Some("OperationOutcome"),
                0,
                9,
                "legacy-path",
                1,
                10,
                if malformed { Some("{broken") } else { None },
            )
            .await;
            quarantined.push((
                row,
                if malformed {
                    LEGACY_REASON_INVALID_DOMAIN
                } else {
                    LEGACY_REASON_CONFLICTING_DUPLICATE
                },
            ));
            if !malformed {
                let duplicate = seed_file(
                    &client,
                    "tenant-a",
                    "alice",
                    submission,
                    Some("https://provider/quarantine"),
                    "error",
                    Some("OperationOutcome"),
                    0,
                    9,
                    "conflicting-path",
                    1,
                    10,
                    None,
                )
                .await;
                quarantined.push((duplicate, LEGACY_REASON_CONFLICTING_DUPLICATE));
            }
        }
        let before_count: i64 = client
            .query_one("SELECT COUNT(*) FROM bulk_submit_files", &[])
            .await
            .unwrap()
            .get(0);
        let mut migration_client = backend.get_client().await.unwrap();
        initialize_schema(&mut migration_client)
            .await
            .expect("initialize v37");
        for row in shared_rows {
            assert_eq!(
                classification(&client, row).await,
                (Some("shared-manifest".into()), None)
            );
        }
        for (row, reason) in quarantined {
            assert_eq!(
                classification(&client, row).await,
                (None, Some(reason.into()))
            );
        }
        let after_count: i64 = client
            .query_one("SELECT COUNT(*) FROM bulk_submit_files", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(before_count, after_count);
        let malformed: String = client
            .query_one(
                "SELECT count_severity FROM bulk_submit_files WHERE submission_id = 'malformed'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(malformed, "{broken");

        // `initialize_schema` runs every migration after v37 as well, so the
        // database lands on the current version, not on v37 itself.
        assert_eq!(get_schema_version(&client).await.unwrap(), SCHEMA_VERSION);
        assert_eq!(index_count(&client).await, 2);
        assert_eq!(
            column_type(&client, "bulk_manifests", "published_token").await,
            Some("bigint".to_string())
        );
        assert_eq!(
            column_type(&client, "bulk_manifests", "publication_status").await,
            Some("text".to_string())
        );
        assert_eq!(
            column_type(&client, "bulk_manifests", "publication_error_message").await,
            Some("text".to_string())
        );
        assert_eq!(
            column_type(&client, "bulk_manifests", "publication_worker_id").await,
            Some("text".to_string())
        );
        assert_eq!(
            column_type(&client, "bulk_submit_files", "manifest_id").await,
            Some("text".to_string())
        );
        assert_eq!(
            column_type(&client, "bulk_submit_files", "publication_excluded_reason").await,
            Some("text".to_string())
        );
        // v39 (#1127): re-walk-proof per-file progress and a skip counter.
        assert_eq!(
            column_type(&client, "bulk_manifests", "skipped_entries").await,
            Some("integer".to_string())
        );
        assert_eq!(
            column_type(&client, "bulk_manifest_file_progress", "max_line").await,
            Some("bigint".to_string())
        );
        // v46 (#1610): the whole-file resume marker.
        assert_eq!(
            column_type(&client, "bulk_manifest_file_progress", "completed").await,
            Some("boolean".to_string())
        );
        assert_eq!(
            classification(&client, completed).await,
            (Some("manifest-completed".to_string()), None)
        );
        assert_eq!(
            classification(&client, failed).await,
            (Some("manifest-failed".to_string()), None)
        );
        assert_eq!(
            classification(&client, exact_duplicate).await,
            (None, Some(LEGACY_REASON_EXACT_DUPLICATE.to_string()))
        );
        assert_eq!(
            classification(&client, null_type).await,
            (Some("manifest-typed".to_string()), None)
        );
        assert_eq!(
            classification(&client, empty_type).await,
            (Some("manifest-typed".to_string()), None)
        );
        assert_eq!(
            publication_marker(
                &client,
                "tenant-a",
                "alice",
                "terminal-submission",
                "manifest-completed"
            )
            .await,
            (Some(2), Some("completed".to_string()), None, None)
        );
        assert_eq!(
            publication_marker(
                &client,
                "tenant-a",
                "alice",
                "terminal-submission",
                "manifest-failed"
            )
            .await,
            (Some(3), Some("failed".to_string()), None, None)
        );

        for resource_type in [None::<&str>, Some("")] {
            let error = client
                .execute(
                    "INSERT INTO bulk_submit_files
                     (tenant_id, submitter, submission_id, manifest_id, manifest_url,
                      file_type, resource_type, part_index, fencing_token, file_path,
                      line_count, byte_count, created_at)
                     VALUES ('tenant-a', 'alice', 'typed-submission', 'manifest-typed',
                             'https://provider/types.json', 'output', $1, 0, 4,
                             'types/duplicate.ndjson', 1, 10, $2)",
                    &[&resource_type, &Utc::now()],
                )
                .await
                .expect_err("duplicate resource_type must violate the partial index");
            assert_eq!(
                error.code(),
                Some(&tokio_postgres::error::SqlState::UNIQUE_VIOLATION)
            );
        }
        let null_count = client
            .query_one(
                "SELECT COUNT(*) FROM bulk_submit_files
                 WHERE manifest_id = 'manifest-typed'
                   AND publication_excluded_reason IS NULL AND resource_type IS NULL",
                &[],
            )
            .await
            .unwrap()
            .get::<_, i64>(0);
        let empty_count = client
            .query_one(
                "SELECT COUNT(*) FROM bulk_submit_files
                 WHERE manifest_id = 'manifest-typed'
                   AND publication_excluded_reason IS NULL AND resource_type = ''",
                &[],
            )
            .await
            .unwrap()
            .get::<_, i64>(0);
        assert_eq!(null_count, 1);
        assert_eq!(empty_count, 1);
        assert_eq!(index_count(&client).await, 2);
    }

    #[tokio::test]
    async fn postgres_integration_v36_to_v37_rolls_back_trigger_failure_and_replays() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let pg = shared_pg().await;
        let backend = create_database(
            pg,
            &format!("hfs_v37_test_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        let client = backend.get_client().await.unwrap();
        migrate_through_v36(&client).await.unwrap();
        seed_submission(&client, "tenant-a", "alice", "submission-rollback").await;
        seed_manifest(
            &client,
            "tenant-a",
            "alice",
            "submission-rollback",
            "manifest-rollback",
            Some("https://provider/rollback.json"),
            "completed",
            5,
        )
        .await;
        let output = seed_file(
            &client,
            "tenant-a",
            "alice",
            "submission-rollback",
            Some("https://provider/rollback.json"),
            "output",
            Some("Patient"),
            0,
            5,
            "rollback/output-0.ndjson",
            1,
            10,
            None,
        )
        .await;
        let before = client
            .query_one(
                "SELECT to_jsonb(f) FROM bulk_submit_files f WHERE id = $1",
                &[&output],
            )
            .await
            .unwrap();

        client
            .batch_execute(&format!(
                "CREATE FUNCTION fail_v37_update() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN RAISE EXCEPTION 'injected v37 publication failure'; END $$;
                 CREATE TRIGGER fail_v37_classification BEFORE UPDATE ON bulk_submit_files
                 FOR EACH ROW WHEN (OLD.id = {output})
                 EXECUTE FUNCTION fail_v37_update();"
            ))
            .await
            .expect("create failing trigger");
        let mut migration_client = backend.get_client().await.unwrap();
        let error = initialize_schema(&mut migration_client)
            .await
            .expect_err("rollback expected");
        assert!(error.to_string().contains("assign artifact"), "{error}");

        // Because all DDL, classification, indexes, and the version marker run
        // in one transaction, none of them survive the trigger failure.
        assert_eq!(get_schema_version(&client).await.unwrap(), 36);
        for (table, column) in [
            ("bulk_manifests", "published_token"),
            ("bulk_manifests", "publication_status"),
            ("bulk_manifests", "publication_error_message"),
            ("bulk_manifests", "publication_worker_id"),
            ("bulk_submit_files", "manifest_id"),
            ("bulk_submit_files", "publication_excluded_reason"),
        ] {
            assert_eq!(
                column_type(&client, table, column).await,
                None,
                "{table}.{column} must roll back"
            );
        }
        assert_eq!(index_count(&client).await, 0);
        let after = client
            .query_one(
                "SELECT to_jsonb(f) FROM bulk_submit_files f WHERE id = $1",
                &[&output],
            )
            .await
            .unwrap();
        assert_eq!(after.get::<_, Value>(0), before.get::<_, Value>(0));

        client
            .batch_execute(
                "DROP TRIGGER fail_v37_classification ON bulk_submit_files;
                 DROP FUNCTION fail_v37_update();",
            )
            .await
            .expect("drop failing trigger");
        initialize_schema(&mut migration_client)
            .await
            .expect("retry v37");
        assert_eq!(get_schema_version(&client).await.unwrap(), SCHEMA_VERSION);
        assert_eq!(
            classification(&client, output).await,
            (Some("manifest-rollback".to_string()), None)
        );
        assert_eq!(
            publication_marker(
                &client,
                "tenant-a",
                "alice",
                "submission-rollback",
                "manifest-rollback"
            )
            .await,
            (Some(5), Some("completed".to_string()), None, None)
        );
        assert_eq!(index_count(&client).await, 2);
    }

    #[tokio::test]
    async fn postgres_integration_v36_to_v37_replays_without_reclassification() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let pg = shared_pg().await;
        let backend = create_database(
            pg,
            &format!("hfs_v37_test_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        let client = backend.get_client().await.unwrap();
        migrate_through_v36(&client).await.unwrap();
        seed_submission(&client, "tenant-a", "alice", "submission-replay").await;
        seed_manifest(
            &client,
            "tenant-a",
            "alice",
            "submission-replay",
            "manifest-replay",
            Some("https://provider/replay.json"),
            "completed",
            6,
        )
        .await;
        let output = seed_file(
            &client,
            "tenant-a",
            "alice",
            "submission-replay",
            Some("https://provider/replay.json"),
            "output",
            Some("Patient"),
            0,
            6,
            "replay/output-0.ndjson",
            1,
            10,
            None,
        )
        .await;
        let mut migration_client = backend.get_client().await.unwrap();
        initialize_schema(&mut migration_client)
            .await
            .expect("initialize v37");
        let first_marker = publication_marker(
            &client,
            "tenant-a",
            "alice",
            "submission-replay",
            "manifest-replay",
        )
        .await;
        let first_classification = classification(&client, output).await;
        assert_eq!(
            first_classification,
            (Some("manifest-replay".to_string()), None)
        );

        // A current database must not re-run legacy classification and must
        // preserve both the artifact assignment and publication marker.
        client
            .execute(
                "UPDATE bulk_manifests SET publication_worker_id = 'preserved-publisher'",
                &[],
            )
            .await
            .unwrap();
        migrate_v36_to_v37(&mut migration_client)
            .await
            .expect("replay current");
        // The replay's v37 marker write never lowers the recorded version
        // (#2367), so a current database stays at SCHEMA_VERSION.
        assert_eq!(get_schema_version(&client).await.unwrap(), SCHEMA_VERSION);
        assert_eq!(
            publication_marker(
                &client,
                "tenant-a",
                "alice",
                "submission-replay",
                "manifest-replay"
            )
            .await,
            (
                first_marker.0,
                first_marker.1,
                first_marker.2,
                Some("preserved-publisher".into())
            )
        );
        assert_eq!(classification(&client, output).await, first_classification);
        assert_eq!(index_count(&client).await, 2);
    }

    /// Every reference shape the Rust function is tested with, plus edges
    /// (empty base, query/fragment, `_history`, 64/65-char ids, `%` in id).
    fn reference_target_vectors() -> Vec<String> {
        let mut v: Vec<String> = [
            "http://example.org/fhir/Patient/p1",
            "https://ehr.example.com/r4/Patient/p1",
            "https://ehr.example.com/r4/Patient/p1/_history/2",
            "http://h/Patient/p.1?x=1#f",
            "http://h/Patient/p-1/",
            "Patient/p1",
            "Patient/p1/_history/3",
            "urn:uuid:1234",
            "http://example.org/",
            "http://example.org/foo",
            "http://Patient/p1",
            "http://h/patient/p1",
            "http://h/Pat_ient/p1",
            "http:///Patient/p1",
            "http://h//Patient/p1",
            "https://h/a/b/c/Observation/o-1.2",
            "https://h/Patient/p1#frag/Patient/p2",
            "https://h/Patient/p1?next=/Patient/p2",
            "https://h/Patient/p%201",
            "https://h/Patient/",
            "https://h/Patient/p_1",
            "HTTP://h/Patient/p1",
            "https://",
            "http://h/Patient/p1/_history/",
            "http://h/_history/Patient/p1",
            "bare-id",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        v.push(format!("http://h/Patient/{}", "a".repeat(64)));
        v.push(format!("http://h/Patient/{}", "a".repeat(65)));
        v
    }

    /// The v55 backfill expression gives exactly what
    /// `absolute_reference_target` gives, for every vector.
    #[tokio::test]
    async fn postgres_integration_reference_target_sql_matches_rust() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let pg = shared_pg().await;
        let backend = create_database(
            pg,
            &format!("hfs_reftarget_sql_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        let client = backend.get_client().await.unwrap();
        let sql = format!("SELECT {}", absolute_reference_target_sql("$1::text"));
        for vector in reference_target_vectors() {
            let got: Option<String> = client
                .query_one(sql.as_str(), &[&vector])
                .await
                .expect("evaluate the SQL expression")
                .get(0);
            assert_eq!(
                got,
                crate::types::absolute_reference_target(&vector),
                "SQL and Rust disagree on {vector:?}"
            );
        }
    }

    /// v57 -> v58 on an existing database: the epoch table and triggers are
    /// created, every tenant that already stores SearchParameters gets a row
    /// (so `TRUNCATE` moves it), the triggers bump from then on, and a replay
    /// of the migration leaves exactly one of each trigger and the epochs as
    /// they were.
    #[tokio::test]
    async fn postgres_integration_v57_to_v58_adds_search_parameter_epoch() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let pg = shared_pg().await;
        let backend = create_database(
            pg,
            &format!("hfs_v58_test_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        let mut client = backend.get_client().await.unwrap();
        initialize_schema(&mut client)
            .await
            .expect("initialize current schema fixture");
        let mut drop = String::new();
        for (name, _, _) in SP_EPOCH_ROW_TRIGGERS {
            drop.push_str(&format!("DROP TRIGGER {name} ON resources;"));
        }
        drop.push_str(&format!(
            "DROP TRIGGER {SP_EPOCH_TRUNCATE_TRIGGER} ON resources;
             DROP TABLE {SEARCH_PARAMETER_EPOCH_TABLE};"
        ));
        client
            .batch_execute(&drop)
            .await
            .expect("take v58 back out of the fixture");
        force_schema_version(&client, 57).await.unwrap();
        for (tenant, rtype, id) in [
            ("with-sp", "SearchParameter", "a"),
            ("with-sp", "Patient", "p"),
            ("without-sp", "Patient", "p"),
        ] {
            client
                .execute(
                    "INSERT INTO resources
                         (tenant_id, resource_type, id, version_id, data, last_updated, is_deleted)
                     VALUES ($1, $2, $3, '1', '{}'::jsonb, now(), FALSE)",
                    &[&tenant, &rtype, &id],
                )
                .await
                .expect("seed a pre-v58 row");
        }

        initialize_schema(&mut client)
            .await
            .expect("migrate v57 to v58");
        assert_eq!(get_schema_version(&client).await.unwrap(), SCHEMA_VERSION);
        assert_eq!(SCHEMA_VERSION, 60);

        async fn epochs(client: &deadpool_postgres::Client) -> Vec<(String, i64)> {
            client
                .query(
                    "SELECT tenant_id, epoch FROM search_parameter_epoch ORDER BY tenant_id",
                    &[],
                )
                .await
                .unwrap()
                .iter()
                .map(|row| (row.get(0), row.get(1)))
                .collect()
        }
        assert_eq!(epochs(&client).await, vec![("with-sp".to_string(), 0)]);

        client
            .execute(
                "INSERT INTO resources
                     (tenant_id, resource_type, id, version_id, data, last_updated, is_deleted)
                 VALUES ('with-sp', 'SearchParameter', 'b', '1', '{}'::jsonb, now(), FALSE)",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(epochs(&client).await, vec![("with-sp".to_string(), 1)]);

        // A replay (another instance, or a crash before the version stamp)
        // keeps the epochs and leaves one trigger of each.
        migrate_v57_to_v58(&mut client).await.expect("replay v58");
        assert_eq!(epochs(&client).await, vec![("with-sp".to_string(), 1)]);
        let triggers: i64 = client
            .query_one(
                "SELECT count(*) FROM pg_trigger
                  WHERE tgrelid = 'resources'::regclass AND tgname LIKE 'hfs_sp_epoch_%'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(triggers, SP_EPOCH_ROW_TRIGGERS.len() as i64 + 1);

        client.batch_execute("TRUNCATE resources").await.unwrap();
        assert_eq!(epochs(&client).await, vec![("with-sp".to_string(), 2)]);
    }

    #[tokio::test]
    async fn postgres_integration_v54_to_v55_backfills_reference_target() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let pg = shared_pg().await;
        let backend = create_database(
            pg,
            &format!("hfs_v55_test_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        let mut client = backend.get_client().await.unwrap();
        initialize_schema(&mut client)
            .await
            .expect("initialize current schema fixture");
        client
            .batch_execute(
                "DROP INDEX idx_search_reference_target_v2;
                 ALTER TABLE search_index DROP COLUMN value_reference_target;",
            )
            .await
            .expect("take v55 back out of the fixture");
        force_schema_version(&client, 54).await.unwrap();
        let vectors = reference_target_vectors();
        for (i, vector) in vectors.iter().enumerate() {
            client
                .execute(
                    "INSERT INTO search_index
                     (tenant_id, resource_type, resource_id, param_name, value_reference)
                     VALUES ('t', 'Provenance', $1, 'target', $2)",
                    &[&format!("pv{i}"), vector],
                )
                .await
                .expect("seed a pre-v55 reference row");
        }

        initialize_schema(&mut client)
            .await
            .expect("migrate v54 to v55");
        assert_eq!(get_schema_version(&client).await.unwrap(), SCHEMA_VERSION);
        assert_eq!(SCHEMA_VERSION, 60);
        for (i, vector) in vectors.iter().enumerate() {
            let got: Option<String> = client
                .query_one(
                    "SELECT value_reference_target FROM search_index
                     WHERE tenant_id = 't' AND resource_id = $1",
                    &[&format!("pv{i}")],
                )
                .await
                .unwrap()
                .get(0);
            assert_eq!(
                got,
                crate::types::absolute_reference_target(vector),
                "backfill of {vector:?}"
            );
        }
        let definition = index_definition(&client, "idx_search_reference_target_v2")
            .await
            .expect("v55 index must exist");
        assert!(
            definition.contains("value_reference_target")
                && definition.contains("WHERE (value_reference_target IS NOT NULL)"),
            "unexpected v55 index: {definition}"
        );

        // A restart that kept the column and index but lost the marker.
        force_schema_version(&client, 54).await.unwrap();
        initialize_schema(&mut client).await.expect("re-run v55");
        assert_eq!(get_schema_version(&client).await.unwrap(), SCHEMA_VERSION);
    }

    /// The temporary quantity trigger protects rolling upgrades; a database
    /// the ladder creates has no older writer, so it gets neither the trigger
    /// nor its function (and still gets the v56 columns and indexes).
    #[tokio::test]
    async fn postgres_integration_fresh_database_has_no_quantity_high_trigger() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let pg = shared_pg().await;
        let backend = create_database(
            pg,
            &format!("hfs_v56_fresh_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        let mut client = backend.get_client().await.unwrap();
        initialize_schema(&mut client)
            .await
            .expect("initialize a fresh database");
        assert_eq!(get_schema_version(&client).await.unwrap(), SCHEMA_VERSION);
        let triggers: i64 = client
            .query_one(
                "SELECT count(*) FROM pg_trigger
                 WHERE tgname = 'trg_search_index_quantity_high' AND NOT tgisinternal",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        let functions: i64 = client
            .query_one(
                "SELECT count(*) FROM pg_proc WHERE proname = 'hfs_search_index_quantity_high'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!((triggers, functions), (0, 0), "no trigger, no function");
        // A restart (the version is current) must not add it either.
        initialize_schema(&mut client).await.expect("restart");
        let indexes: i64 = client
            .query_one(
                "SELECT count(*) FROM pg_indexes
                 WHERE indexname IN ('idx_search_quantity_high', 'idx_search_quantity_recent',
                                     'idx_search_quantity_range',
                                     'idx_search_quantity_canonical_range')",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(indexes, 4, "the v56 indexes exist on a fresh database");
        let triggers: i64 = client
            .query_one(
                "SELECT count(*) FROM pg_trigger WHERE tgname = 'trg_search_index_quantity_high'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(triggers, 0);
    }

    #[tokio::test]
    async fn postgres_integration_v55_to_v56_backfills_quantity_high() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let pg = shared_pg().await;
        let backend = create_database(
            pg,
            &format!("hfs_v56_test_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        let mut client = backend.get_client().await.unwrap();
        initialize_schema(&mut client)
            .await
            .expect("initialize current schema fixture");
        // A fresh database has no trigger; rewinding to v55 and migrating is
        // the upgrade path, the only one that installs it.
        client
            .batch_execute(
                "DROP TRIGGER IF EXISTS trg_search_index_quantity_high ON search_index;
                 DROP FUNCTION IF EXISTS hfs_search_index_quantity_high();
                 DROP INDEX idx_search_quantity_high;
                 DROP INDEX idx_search_quantity_canonical_high;
                 DROP INDEX idx_search_quantity_range;
                 DROP INDEX idx_search_quantity_canonical_range;
                 ALTER TABLE search_index
                     DROP COLUMN value_quantity_high,
                     DROP COLUMN value_quantity_canonical_high;
                 DROP INDEX IF EXISTS idx_search_quantity_recent;
                 CREATE INDEX idx_search_quantity_recent
                     ON search_index (tenant_id, resource_type, param_name,
                                      last_updated DESC, resource_id ASC)
                     INCLUDE (value_quantity_value, value_quantity_unit)
                     WHERE value_quantity_value IS NOT NULL;",
            )
            .await
            .expect("take v56 back out of the fixture");
        force_schema_version(&client, 55).await.unwrap();
        for (id, value, canonical) in [("q0", 5.0_f64, 5000.0_f64), ("q1", -2.5, -2.5)] {
            client
                .execute(
                    "INSERT INTO search_index
                     (tenant_id, resource_type, resource_id, param_name,
                      value_quantity_value, value_quantity_canonical_value,
                      value_quantity_canonical_unit)
                     VALUES ('t', 'Observation', $1, 'value-quantity', $2, $3, 'g')",
                    &[&id, &value, &canonical],
                )
                .await
                .expect("seed a pre-v56 quantity row");
        }
        client
            .execute(
                "INSERT INTO search_index
                 (tenant_id, resource_type, resource_id, param_name, value_string)
                 VALUES ('t', 'Patient', 'p0', 'family', 'Smith')",
                &[],
            )
            .await
            .expect("seed a non-quantity row");
        // A failed CONCURRENTLY build leaves an INVALID index of the same name
        // (and the half-added column that build ran against).
        client
            .batch_execute(
                "ALTER TABLE search_index ADD COLUMN value_quantity_high DOUBLE PRECISION;
                 CREATE INDEX idx_search_quantity_high ON search_index (value_quantity_high);
                 UPDATE pg_index SET indisvalid = false
                  WHERE indexrelid = 'idx_search_quantity_high'::regclass;",
            )
            .await
            .expect("stage an invalid leftover index");
        let stale_oid: u32 = index_oid(&client, "idx_search_quantity_high").await;

        initialize_schema(&mut client)
            .await
            .expect("migrate v55 to v56");
        assert_eq!(get_schema_version(&client).await.unwrap(), SCHEMA_VERSION);
        assert_eq!(SCHEMA_VERSION, 60);

        async fn assert_state(client: &deadpool_postgres::Client) {
            {
                for (id, value, canonical) in [("q0", 5.0_f64, 5000.0_f64), ("q1", -2.5, -2.5)] {
                    let row = client
                        .query_one(
                            "SELECT value_quantity_value, value_quantity_high,
                                    value_quantity_canonical_value,
                                    value_quantity_canonical_high
                             FROM search_index WHERE tenant_id = 't' AND resource_id = $1",
                            &[&id],
                        )
                        .await
                        .unwrap();
                    assert_eq!(row.get::<_, Option<f64>>(1), Some(value), "{id} high");
                    assert_eq!(
                        row.get::<_, Option<f64>>(3),
                        Some(canonical),
                        "{id} canonical"
                    );
                }
                let row = client
                    .query_one(
                        "SELECT value_quantity_high, value_quantity_canonical_high
                         FROM search_index WHERE tenant_id = 't' AND resource_id = 'p0'",
                        &[],
                    )
                    .await
                    .unwrap();
                assert_eq!(row.get::<_, Option<f64>>(0), None);
                assert_eq!(row.get::<_, Option<f64>>(1), None);
                for name in [
                    "idx_search_quantity_high",
                    "idx_search_quantity_canonical_high",
                    "idx_search_quantity_range",
                    "idx_search_quantity_canonical_range",
                    "idx_search_quantity_recent",
                ] {
                    let valid: bool = client
                        .query_one(
                            "SELECT i.indisvalid AND i.indisready FROM pg_index i
                             JOIN pg_class c ON c.oid = i.indexrelid
                             WHERE c.relname = $1 AND c.relnamespace = current_schema()::regnamespace",
                            &[&name],
                        )
                        .await
                        .unwrap_or_else(|e| panic!("{name} must exist: {e}"))
                        .get(0);
                    assert!(valid, "{name} must be valid");
                }
            }
        }
        assert_state(&client).await;
        assert_ne!(
            index_oid(&client, "idx_search_quantity_high").await,
            stale_oid,
            "the invalid leftover must have been dropped and rebuilt"
        );
        // The newest-first index now carries both bounds and is partial on
        // either; the Range-only indexes hold only `high > value` rows.
        for (name, expected) in [
            (
                "idx_search_quantity_recent",
                "INCLUDE (value_quantity_value, value_quantity_high, value_quantity_unit) \
                 WHERE ((value_quantity_value IS NOT NULL) OR (value_quantity_high IS NOT NULL))",
            ),
            (
                "idx_search_quantity_range",
                "(tenant_id, resource_type, param_name, value_quantity_high, value_quantity_value) \
                 INCLUDE (resource_id, last_updated) \
                 WHERE (value_quantity_high > value_quantity_value)",
            ),
            (
                "idx_search_quantity_canonical_range",
                "(tenant_id, resource_type, param_name, value_quantity_canonical_unit, \
                 value_quantity_canonical_high, value_quantity_canonical_value) \
                 WHERE (value_quantity_canonical_high > value_quantity_canonical_value)",
            ),
        ] {
            let definition: String = client
                .query_one("SELECT pg_get_indexdef($1::text::regclass)", &[&name])
                .await
                .unwrap()
                .get(0);
            assert!(
                definition.ends_with(expected),
                "{name}: unexpected definition {definition}"
            );
        }
        assert!(
            !client
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_class
                      WHERE relname = 'idx_search_quantity_recent_v56_new')",
                    &[],
                )
                .await
                .unwrap()
                .get::<_, bool>(0),
            "the temporary index name must not survive the swap"
        );

        // A row written with NULL high before the sweep (an old instance) is
        // filled by a replay, and a replay changes nothing else.
        client
            .execute(
                "INSERT INTO search_index
                 (tenant_id, resource_type, resource_id, param_name,
                  value_quantity_value, value_quantity_canonical_value,
                  value_quantity_canonical_unit)
                 VALUES ('t', 'Observation', 'q2', 'value-quantity', 7.0, 7.0, 'g')",
                &[],
            )
            .await
            .unwrap();
        force_schema_version(&client, 55).await.unwrap();
        initialize_schema(&mut client).await.expect("replay v56");
        let row = client
            .query_one(
                "SELECT value_quantity_high, value_quantity_canonical_high
                 FROM search_index WHERE resource_id = 'q2'",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(row.get::<_, Option<f64>>(0), Some(7.0));
        assert_eq!(row.get::<_, Option<f64>>(1), Some(7.0));
        assert_state(&client).await;
        assert_eq!(get_schema_version(&client).await.unwrap(), SCHEMA_VERSION);

        // The temporary trigger: an old build inserts value with NULL high and
        // the row is filled at once; a Range and a non-quantity row are not.
        let triggers: i64 = client
            .query_one(
                "SELECT count(*) FROM pg_trigger
                 WHERE tgname = 'trg_search_index_quantity_high'
                   AND tgrelid = 'search_index'::regclass AND NOT tgisinternal",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(triggers, 1, "exactly one trigger after a replay");
        client
            .batch_execute(
                "INSERT INTO search_index
                 (tenant_id, resource_type, resource_id, param_name,
                  value_quantity_value, value_quantity_canonical_value,
                  value_quantity_canonical_unit)
                 VALUES ('t', 'Observation', 'old', 'value-quantity', 9.0, 9000.0, 'g');
                 INSERT INTO search_index
                 (tenant_id, resource_type, resource_id, param_name,
                  value_quantity_value, value_quantity_high,
                  value_quantity_canonical_value, value_quantity_canonical_high,
                  value_quantity_canonical_unit)
                 VALUES ('t', 'Observation', 'range', 'value-quantity', 1.0, 4.0, 1.0, 4.0, 'g');
                 INSERT INTO search_index
                 (tenant_id, resource_type, resource_id, param_name,
                  value_quantity_value, value_quantity_high)
                 VALUES ('t', 'Observation', 'nocanon', 'value-quantity', 3.0, NULL);
                 INSERT INTO search_index
                 (tenant_id, resource_type, resource_id, param_name, value_string)
                 VALUES ('t', 'Patient', 'p1', 'family', 'Jones');",
            )
            .await
            .unwrap();
        for (id, expected) in [
            ("old", (Some(9.0), Some(9000.0))),
            ("range", (Some(4.0), Some(4.0))),
            ("nocanon", (Some(3.0), None)),
            ("p1", (None, None)),
        ] {
            let row = client
                .query_one(
                    "SELECT value_quantity_high, value_quantity_canonical_high
                     FROM search_index WHERE tenant_id = 't' AND resource_id = $1",
                    &[&id],
                )
                .await
                .unwrap();
            assert_eq!(
                (row.get::<_, Option<f64>>(0), row.get::<_, Option<f64>>(1)),
                expected,
                "{id}"
            );
        }
    }

    #[tokio::test]
    async fn postgres_integration_v41_to_v42_builds_valid_idempotent_index() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let pg = shared_pg().await;
        let backend = create_v41_database(
            pg,
            &format!("hfs_v42_test_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        let mut client = backend.get_client().await.unwrap();

        let server_version: i32 = client
            .query_one("SHOW server_version_num", &[])
            .await
            .expect("read PostgreSQL version")
            .get::<_, String>(0)
            .parse()
            .expect("numeric PostgreSQL version");
        assert!(
            (160_000..170_000).contains(&server_version),
            "migration tests require PostgreSQL 16, got {server_version}"
        );
        client
            .execute(
                "INSERT INTO search_index
                 (tenant_id, resource_type, resource_id, param_name, value_reference)
                 VALUES ('tenant-a', 'Observation', 'preexisting-observation',
                         'subject', 'Patient/preexisting-id')",
                &[],
            )
            .await
            .expect("seed a pre-v42 reference row");
        client
            .batch_execute(
                "SET statement_timeout = '50ms';
                 CREATE FUNCTION delay_v42_create_index() RETURNS event_trigger
                 LANGUAGE plpgsql AS $$
                 BEGIN
                     PERFORM pg_sleep(0.2);
                 END
                 $$;
                 CREATE EVENT TRIGGER delay_v42_create_index
                 ON ddl_command_start WHEN TAG IN ('CREATE INDEX')
                 EXECUTE FUNCTION delay_v42_create_index();",
            )
            .await
            .expect("install delayed v42 CREATE INDEX injection");
        assert_eq!(statement_timeout(&client).await, "50ms");

        let migration_started = tokio::time::Instant::now();
        initialize_schema(&mut client)
            .await
            .expect("migrate v41 to v42");
        let migration_elapsed = migration_started.elapsed();
        assert!(
            migration_elapsed >= Duration::from_millis(150),
            "CREATE INDEX injection did not outlast the session timeout: {migration_elapsed:?}"
        );
        client
            .batch_execute(
                "DROP EVENT TRIGGER delay_v42_create_index;
                 DROP FUNCTION delay_v42_create_index();",
            )
            .await
            .expect("remove delayed v42 CREATE INDEX injection");
        assert_eq!(get_schema_version(&client).await.unwrap(), SCHEMA_VERSION);
        assert_eq!(statement_timeout(&client).await, "50ms");
        let preexisting_matches: i64 = client
            .query_one(
                "SELECT COUNT(*) FROM search_index
                 WHERE tenant_id = 'tenant-a'
                   AND resource_type = 'Observation'
                   AND param_name = 'subject'
                   AND split_part(value_reference, '/', -1) = 'preexisting-id'",
                &[],
            )
            .await
            .expect("find the preexisting row through the indexed expression")
            .get(0);
        assert_eq!(preexisting_matches, 1);

        let first = reference_target_index(&client)
            .await
            .expect("v42 index must exist");
        assert!(first.valid, "v42 index must be valid: {first:?}");
        assert!(
            first.expression.contains("split_part(value_reference")
                && first.expression.contains("'/'::text")
                && first.expression.contains("-1"),
            "unexpected v42 index expression: {}",
            first.expression
        );
        assert!(
            first.predicate.contains("value_reference IS NOT NULL"),
            "unexpected v42 partial predicate: {}",
            first.predicate
        );

        initialize_schema(&mut client)
            .await
            .expect("reinitialize current schema");
        assert_eq!(
            reference_target_index(&client).await,
            Some(first),
            "reinitialization must preserve the same valid index"
        );
        assert_eq!(statement_timeout(&client).await, "50ms");
    }

    #[tokio::test]
    async fn postgres_integration_v41_to_v42_lock_wait_ignores_statement_timeout() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let pg = shared_pg().await;
        let backend = create_v41_database(
            pg,
            &format!("hfs_v42_test_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        let lock_holder = backend.get_client().await.unwrap();
        let mut migration_client = backend.get_client().await.unwrap();
        lock_holder
            .execute("SELECT pg_advisory_lock($1)", &[&MIGRATION_LOCK_KEY])
            .await
            .expect("hold migration lock");
        migration_client
            .execute("SET statement_timeout = '50ms'", &[])
            .await
            .expect("set short migration timeout");

        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(250)).await;
            lock_holder
                .query_one("SELECT pg_advisory_unlock($1)", &[&MIGRATION_LOCK_KEY])
                .await
                .expect("release held migration lock")
                .get::<_, bool>(0)
        });
        let migration_started = tokio::time::Instant::now();
        initialize_schema(&mut migration_client)
            .await
            .expect("wait for lock and migrate v41 to v42");
        let migration_elapsed = migration_started.elapsed();
        assert!(release.await.expect("join lock release task"));

        assert!(
            migration_elapsed >= Duration::from_millis(200),
            "migration did not wait beyond its session timeout: {migration_elapsed:?}"
        );
        assert_eq!(statement_timeout(&migration_client).await, "50ms");
        assert_eq!(
            get_schema_version(&migration_client).await.unwrap(),
            SCHEMA_VERSION
        );
        assert!(
            reference_target_index(&migration_client)
                .await
                .is_some_and(|index| index.valid),
            "migration after the lock wait must build a valid index"
        );
    }

    #[tokio::test]
    async fn postgres_integration_v41_to_v42_analyze_timeout_is_bounded_and_local() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let pg = shared_pg().await;
        let backend = create_v41_database(
            pg,
            &format!("hfs_v42_test_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        let mut migration_client = backend.get_client().await.unwrap();
        initialize_schema(&mut migration_client)
            .await
            .expect("migrate fixture to v42");
        let committed_index = reference_target_index(&migration_client)
            .await
            .expect("v42 index must be committed before analyze timeout test");
        drop(migration_client);

        let mut lock_client = backend.get_client().await.unwrap();
        let mut analyze_client = backend.get_client().await.unwrap();
        analyze_client
            .execute("SET statement_timeout = '900ms'", &[])
            .await
            .expect("set analyze session timeout");
        let lock_tx = lock_client
            .transaction()
            .await
            .expect("begin incompatible lock transaction");
        lock_tx
            .execute("LOCK TABLE search_index IN ACCESS EXCLUSIVE MODE", &[])
            .await
            .expect("block ANALYZE on search_index");

        let analyze_started = tokio::time::Instant::now();
        let error = analyze_search_index_with_timeout(&mut analyze_client, "50ms")
            .await
            .expect_err("blocked ANALYZE must hit its explicit timeout");
        let analyze_elapsed = analyze_started.elapsed();
        assert!(
            analyze_elapsed >= Duration::from_millis(40),
            "ANALYZE failed before its configured timeout: {analyze_elapsed:?}"
        );
        assert!(
            analyze_elapsed < Duration::from_secs(2),
            "ANALYZE timeout did not bound startup delay: {analyze_elapsed:?}"
        );
        assert!(
            error
                .to_string()
                .contains("analyze search_index after migration"),
            "unexpected ANALYZE error: {error}"
        );
        lock_tx
            .rollback()
            .await
            .expect("release incompatible table lock");

        assert_eq!(statement_timeout(&analyze_client).await, "900ms");
        assert_eq!(
            get_schema_version(&analyze_client).await.unwrap(),
            SCHEMA_VERSION
        );
        assert_eq!(
            reference_target_index(&analyze_client).await,
            Some(committed_index),
            "a best-effort ANALYZE timeout must not alter the committed v42 index"
        );
    }

    #[tokio::test]
    async fn postgres_integration_v41_to_v42_rolls_back_index_failure_and_retries() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let pg = shared_pg().await;
        let backend = create_v41_database(
            pg,
            &format!("hfs_v42_test_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        let mut client = backend.get_client().await.unwrap();
        client
            .batch_execute(
                "SET statement_timeout = '900ms';
                 CREATE FUNCTION fail_v42_create_index() RETURNS event_trigger
                 LANGUAGE plpgsql AS $$
                 BEGIN
                     RAISE EXCEPTION 'injected v42 CREATE INDEX failure';
                 END
                 $$;
                 CREATE EVENT TRIGGER fail_v42_create_index
                 ON ddl_command_start WHEN TAG IN ('CREATE INDEX')
                 EXECUTE FUNCTION fail_v42_create_index();",
            )
            .await
            .expect("install v42 CREATE INDEX failure injection");

        let error = initialize_schema(&mut client)
            .await
            .expect_err("injected CREATE INDEX failure must abort v42");
        assert!(
            error.to_string().contains("Migration v41->v42 failed"),
            "unexpected migration error: {error}"
        );
        assert_eq!(get_schema_version(&client).await.unwrap(), 41);
        assert!(
            reference_target_index(&client).await.is_none(),
            "a failed transactional build must leave no valid index"
        );
        assert_eq!(
            statement_timeout(&client).await,
            "900ms",
            "rollback must restore the session timeout"
        );

        client
            .batch_execute(
                "DROP EVENT TRIGGER fail_v42_create_index;
                 DROP FUNCTION fail_v42_create_index();",
            )
            .await
            .expect("remove v42 CREATE INDEX failure injection");
        initialize_schema(&mut client)
            .await
            .expect("retry v41 to v42");
        assert_eq!(get_schema_version(&client).await.unwrap(), SCHEMA_VERSION);
        assert!(
            reference_target_index(&client)
                .await
                .is_some_and(|index| index.valid),
            "the retry must build a valid index"
        );
        assert_eq!(statement_timeout(&client).await, "900ms");
    }

    /// #1391: a sparse `gt` on a date parameter seeks on `idx_search_date_end`.
    /// The predicate is the one the query builder really emits (`value_date_end
    /// > $n`, nothing on `value_date`), so this fails if the index's own
    /// predicate stops being implied by it — PostgreSQL then ignores the index
    /// and scans the whole table.
    #[tokio::test]
    async fn postgres_integration_sparse_gt_seeks_on_the_end_index() {
        use crate::backends::postgres::search::query_builder::{SqlParam, date_range_predicate};
        use crate::types::SearchPrefix;

        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let pg = shared_pg().await;
        let backend = create_database(
            pg,
            &format!("hfs_gt_index_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        let mut client = backend.get_client().await.unwrap();
        initialize_schema(&mut client)
            .await
            .expect("create the current schema");

        // Enough rows, over several parameters, for the planner to prefer a
        // seek over a scan for a predicate that matches almost nothing.
        client
            .batch_execute(
                "INSERT INTO search_index
                   (tenant_id, resource_type, resource_id, param_name, value_date,
                    value_date_precision, value_date_end, last_updated)
                 SELECT 'tenant-a', 'Encounter', 'd-' || g, 'date', d, 'day',
                        d + interval '1 day', now() - (g || ' seconds')::interval
                   FROM (SELECT g, timestamptz '1950-01-01' + (g % 29000) * interval '1 day' AS d
                           FROM generate_series(1, 60000) g) s;
                 INSERT INTO search_index
                   (tenant_id, resource_type, resource_id, param_name, value_token_code, last_updated)
                 SELECT 'tenant-a', 'Encounter', 'd-' || g, 'status', 'finished',
                        now() - (g || ' seconds')::interval
                   FROM generate_series(1, 60000) g;
                 ANALYZE search_index;",
            )
            .await
            .expect("seed date and token rows");

        let mut next = 0;
        let (predicate, params) = date_range_predicate(
            "value_date",
            "value_date_end",
            SearchPrefix::Gt,
            "2031",
            &mut next,
        );
        let [SqlParam::Timestamp(bound)] = params.as_slice() else {
            panic!("gt binds one instant, got {params:?}");
        };
        let sql = format!(
            "EXPLAIN (FORMAT JSON)
             SELECT DISTINCT resource_id, last_updated FROM search_index
              WHERE tenant_id = 'tenant-a' AND resource_type = 'Encounter'
                AND param_name = 'date' AND {predicate}
              ORDER BY last_updated DESC, resource_id ASC LIMIT 21"
        );
        let plan: serde_json::Value = client
            .query_one(sql.as_str(), &[bound])
            .await
            .expect("explain the gt query")
            .get(0);
        let plan = plan.to_string();
        assert!(
            plan.contains("idx_search_date_end"),
            "a sparse gt must seek on the end index: {plan}"
        );
        assert!(
            !plan.contains("Seq Scan"),
            "a sparse gt must not scan the table: {plan}"
        );
    }

    /// Writes the binds of a builder predicate into its text, so a test can
    /// `EXPLAIN` it and compare rows without a parameter vector. Highest
    /// placeholder first, so `$1` never rewrites the front of `$10`.
    fn inline_binds(
        sql: &str,
        params: &[crate::backends::postgres::search::query_builder::SqlParam],
    ) -> String {
        use crate::backends::postgres::search::query_builder::SqlParam;
        let mut sql = sql.to_string();
        for (i, param) in params.iter().enumerate().rev() {
            let literal = match param {
                SqlParam::Float(v) => format!("({v:?}::float8)"),
                SqlParam::Text(t) => format!("'{}'", t.replace('\'', "''")),
                other => panic!("unexpected bind {other:?}"),
            };
            sql = sql.replace(&format!("${}", i + 1), &literal);
        }
        sql
    }

    /// `(Node Type, Index Name)` of every node of an `EXPLAIN (FORMAT JSON)`.
    fn plan_nodes(plan: &serde_json::Value) -> Vec<(String, Option<String>)> {
        fn walk(node: &serde_json::Value, out: &mut Vec<(String, Option<String>)>) {
            out.push((
                node["Node Type"].as_str().unwrap_or_default().to_string(),
                node["Index Name"].as_str().map(str::to_string),
            ));
            if let Some(children) = node["Plans"].as_array() {
                for child in children {
                    walk(child, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(&plan[0]["Plan"], &mut out);
        out
    }

    /// #2602: every quantity prefix must be answerable by the newest-first
    /// index with no sort. The predicates are the ones the builder emits
    /// (`gt`/`ge`/`eb` read `value_quantity_high` alone, `ne` is `value < s OR
    /// high >= e`), so this fails if `idx_search_quantity_recent` stops
    /// implying them: PostgreSQL then cannot use it and the fast path sorts every
    /// match (measured 0.12 ms -> 211-330 ms for a broad `gt`). Plans are forced
    /// (no seq/bitmap scan, no sort) so the answer does not depend on statistics.
    #[tokio::test]
    async fn postgres_integration_quantity_recent_index_serves_every_prefix_without_a_sort() {
        use crate::backends::postgres::search::query_builder::quantity_predicate;
        use crate::types::SearchPrefix;

        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let backend = create_database(
            shared_pg().await,
            &format!("hfs_qrecent_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        let mut client = backend.get_client().await.unwrap();
        initialize_schema(&mut client)
            .await
            .expect("create the current schema");
        client
            .batch_execute(
                "INSERT INTO search_index
                   (tenant_id, resource_type, resource_id, param_name, value_quantity_value,
                    value_quantity_high, value_quantity_unit, last_updated)
                 SELECT 'tenant-a', 'Observation', 'q-' || g, 'value-quantity',
                        (g * 37 % 10000) / 10.0, (g * 37 % 10000) / 10.0, 'mg',
                        now() - (g || ' seconds')::interval
                   FROM generate_series(1, 60000) g;
                 INSERT INTO search_index
                   (tenant_id, resource_type, resource_id, param_name, value_token_code, last_updated)
                 SELECT 'tenant-a', 'Observation', 'q-' || g, 'status' || k, 'final',
                        now() - (g || ' seconds')::interval
                   FROM generate_series(1, 60000) g, generate_series(1, 3) k;
                 ANALYZE search_index;
                 SET enable_seqscan = off;
                 SET enable_bitmapscan = off;
                 SET enable_sort = off;",
            )
            .await
            .expect("seed quantity and token rows");

        for prefix in [
            SearchPrefix::Eq,
            SearchPrefix::Ne,
            SearchPrefix::Gt,
            SearchPrefix::Ge,
            SearchPrefix::Lt,
            SearchPrefix::Le,
            SearchPrefix::Sa,
            SearchPrefix::Eb,
            SearchPrefix::Ap,
        ] {
            let mut next = 0;
            let (predicate, params) =
                quantity_predicate("", prefix, "500", &mut next).expect("a numeric search value");
            let predicate = inline_binds(&predicate, &params);
            let sql = format!(
                "EXPLAIN (FORMAT JSON)
                 SELECT DISTINCT resource_id, last_updated FROM search_index
                  WHERE tenant_id = 'tenant-a' AND resource_type = 'Observation'
                    AND param_name = 'value-quantity' AND {predicate}
                  ORDER BY last_updated DESC, resource_id ASC LIMIT 21"
            );
            let plan: serde_json::Value = client
                .query_one(sql.as_str(), &[])
                .await
                .unwrap_or_else(|e| panic!("{prefix:?}: {e}: {sql}"))
                .get(0);
            let nodes = plan_nodes(&plan);
            assert!(
                nodes.iter().any(|(kind, index)| kind == "Index Only Scan"
                    && index.as_deref() == Some("idx_search_quantity_recent")),
                "{prefix:?}: expected an Index Only Scan on idx_search_quantity_recent: {nodes:?}\n{sql}"
            );
            assert!(
                nodes.iter().all(|(kind, _)| !kind.contains("Sort")),
                "{prefix:?}: the newest-first scan must not need a sort: {nodes:?}\n{sql}"
            );
        }
        client
            .batch_execute("RESET enable_seqscan; RESET enable_bitmapscan; RESET enable_sort")
            .await
            .unwrap();
    }

    /// #2602 `ap`: a selective one is two index arms — the points by a two-sided
    /// range on `idx_search_quantity`, the proper Ranges on the tiny
    /// `idx_search_quantity_range` (its partial predicate is proven by the
    /// literal `high > value` conjunct) — and never a table scan.
    #[tokio::test]
    async fn postgres_integration_quantity_ap_uses_the_value_and_range_indexes() {
        use crate::backends::postgres::search::query_builder::quantity_predicate;
        use crate::types::SearchPrefix;

        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let backend = create_database(
            shared_pg().await,
            &format!("hfs_qap_plan_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        let mut client = backend.get_client().await.unwrap();
        initialize_schema(&mut client)
            .await
            .expect("create the current schema");
        // Mostly points, a few Ranges, plus other parameters so the slice is
        // a small part of the table. Values 0..1000 in steps of 0.1.
        client
            .batch_execute(
                "INSERT INTO search_index
                   (tenant_id, resource_type, resource_id, param_name, value_quantity_value,
                    value_quantity_high, value_quantity_unit, value_quantity_canonical_value,
                    value_quantity_canonical_high, value_quantity_canonical_unit, last_updated)
                 SELECT 'tenant-a', 'Observation', 'q-' || g, 'value-quantity', v,
                        CASE WHEN g % 500 = 0 THEN v + 40 ELSE v END, 'mg',
                        v / 1000, CASE WHEN g % 500 = 0 THEN (v + 40) / 1000 ELSE v / 1000 END, 'g',
                        now() - (g || ' seconds')::interval
                   FROM (SELECT g, (g * 37 % 10000) / 10.0 AS v FROM generate_series(1, 100000) g) s;
                 INSERT INTO search_index
                   (tenant_id, resource_type, resource_id, param_name, value_token_code, last_updated)
                 SELECT 'tenant-a', 'Observation', 'q-' || g, 'status' || k, 'final',
                        now() - (g || ' seconds')::interval
                   FROM generate_series(1, 100000) g, generate_series(1, 3) k;
                 ANALYZE search_index;",
            )
            .await
            .expect("seed points, ranges and filler");

        let mut next = 0;
        // Selective: a 0.1 % window of the values, with a unit so the canonical
        // arm is built too.
        let (predicate, params) =
            quantity_predicate("", SearchPrefix::Ap, "700.0|mg", &mut next).expect("number");
        let predicate = inline_binds(&predicate, &params);
        for (shape, tail) in [
            (
                "page",
                "ORDER BY last_updated DESC, resource_id ASC LIMIT 21",
            ),
            ("count", ""),
        ] {
            let select = if shape == "page" {
                "SELECT DISTINCT resource_id, last_updated FROM search_index"
            } else {
                "SELECT resource_id FROM search_index"
            };
            let sql = format!(
                "EXPLAIN (FORMAT JSON) {select}
                  WHERE tenant_id = 'tenant-a' AND resource_type = 'Observation'
                    AND param_name = 'value-quantity' AND {predicate} {tail}"
            );
            let plan: serde_json::Value = client.query_one(sql.as_str(), &[]).await.unwrap().get(0);
            let nodes = plan_nodes(&plan);
            let indexes: Vec<&str> = nodes.iter().filter_map(|(_, i)| i.as_deref()).collect();
            assert!(
                indexes.contains(&"idx_search_quantity"),
                "{shape}: the point arm must use idx_search_quantity: {nodes:?}\n{sql}"
            );
            assert!(
                indexes.contains(&"idx_search_quantity_range"),
                "{shape}: the Range arm must use idx_search_quantity_range: {nodes:?}\n{sql}"
            );
            assert!(
                nodes.iter().all(|(kind, _)| kind != "Seq Scan"),
                "{shape}: no table scan: {nodes:?}\n{sql}"
            );
        }
    }

    /// #2602: the quantity prefixes agree with a brute-force evaluation of the
    /// stored closed interval over points, Ranges (open sides included), rows
    /// with only one bound or none (an old writer, a malformed row), and a
    /// different unit that matches only through its canonical value — whichever
    /// index the planner is given. Each mode runs in a rolled-back transaction.
    #[tokio::test]
    async fn postgres_integration_quantity_prefixes_match_brute_force_on_every_index_set() {
        use crate::backends::postgres::search::query_builder::quantity_predicate;
        use crate::search::{
            Cmp, FhirQuantityValue, QUANTITY_OPEN_HIGH, QUANTITY_OPEN_LOW, QuantityBound,
            QuantityIntervalPredicate, canonical_range,
        };
        use crate::types::SearchPrefix;

        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let backend = create_database(
            shared_pg().await,
            &format!("hfs_qbrute_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        let mut client = backend.get_client().await.unwrap();
        initialize_schema(&mut client)
            .await
            .expect("create the current schema");

        let (open_low, open_high) = (QUANTITY_OPEN_LOW, QUANTITY_OPEN_HIGH);
        let canon = |x: f64, unit: &str| {
            helios_fhirpath::ucum::canonicalize_quantity(x, unit)
                .map(|(v, _)| v)
                .expect("a UCUM unit")
        };
        // (unit, low, high); `None` is a missing bound (an old writer's high, a
        // high-only row, a row with neither).
        type Row = (&'static str, Option<f64>, Option<f64>);
        let rows: Vec<Row> = vec![
            ("mg", Some(50.0), Some(50.0)),
            ("mg", Some(94.9), Some(94.9)),
            ("mg", Some(95.0), Some(95.0)),
            ("mg", Some(99.95), Some(99.95)),
            ("mg", Some(100.0), Some(100.0)),
            ("mg", Some(100.04), Some(100.04)),
            ("mg", Some(100.5), Some(100.5)),
            ("mg", Some(105.0), Some(105.0)),
            ("mg", Some(105.1), Some(105.1)),
            ("mg", Some(500.0), Some(500.0)),
            ("g", Some(0.1), Some(0.1)),
            ("g", Some(0.2), Some(0.2)),
            ("mg", Some(80.0), Some(120.0)),
            ("mg", Some(100.0), Some(200.0)),
            ("mg", Some(120.0), Some(130.0)),
            ("mg", Some(90.0), Some(99.0)),
            ("mg", Some(90.0), Some(95.0)),
            ("mg", Some(0.0), Some(1000.0)),
            ("g", Some(0.05), Some(0.15)),
            ("mg", Some(open_low), Some(50.0)),
            ("mg", Some(open_low), Some(100.0)),
            ("mg", Some(150.0), Some(open_high)),
            ("mg", Some(100.0), Some(open_high)),
            ("mg", Some(open_low), Some(open_high)),
            ("mg", Some(100.0), None),
            ("mg", Some(90.0), None),
            ("mg", None, Some(100.0)),
            ("mg", None, None),
        ];
        for (n, (unit, low, high)) in rows.iter().enumerate() {
            let canonical = |bound: Option<f64>| bound.map(|b| canon(b, unit));
            // Open sides are never converted (`canonical_range`).
            let (clow, chigh) = match (low, high) {
                (Some(l), Some(h)) => {
                    let (a, b) = canonical_range(*l, *h, |x| canon(x, unit));
                    (Some(a), Some(b))
                }
                _ => (
                    low.map(|l| if l == open_low { l } else { canon(l, unit) }),
                    canonical(*high),
                ),
            };
            let cunit = helios_fhirpath::ucum::canonicalize_quantity(1.0, unit)
                .map(|(_, u)| u)
                .unwrap();
            client
                .execute(
                    "INSERT INTO search_index
                       (tenant_id, resource_type, resource_id, param_name,
                        value_quantity_value, value_quantity_high, value_quantity_unit,
                        value_quantity_canonical_value, value_quantity_canonical_high,
                        value_quantity_canonical_unit, last_updated)
                     VALUES ('rt', 'Observation', $1, 'value-quantity', $2, $3, $4, $5, $6, $7,
                             timestamptz '2026-01-01+00' + ($8::int * interval '1 minute'))",
                    &[
                        &format!("r{n:02}"),
                        low,
                        high,
                        unit,
                        &clow,
                        &chigh,
                        &cunit,
                        &((n as i32 * 7) % 29),
                    ],
                )
                .await
                .unwrap_or_else(|e| panic!("insert row {n}: {e}"));
        }
        client.batch_execute("ANALYZE search_index").await.unwrap();

        // `NULL` never satisfies a comparison, whatever the index.
        fn holds(cmp: Cmp, stored: f64, bound: f64) -> bool {
            match cmp {
                Cmp::Lt => stored < bound,
                Cmp::Le => stored <= bound,
                Cmp::Gt => stored > bound,
                Cmp::Ge => stored >= bound,
            }
        }
        fn matches(p: &QuantityIntervalPredicate, low: Option<f64>, high: Option<f64>) -> bool {
            p.any_of.iter().any(|group| {
                group.iter().all(|bound| match *bound {
                    QuantityBound::Low(c, v) => low.is_some_and(|l| holds(c, l, v)),
                    QuantityBound::High(c, v) => high.is_some_and(|h| holds(c, h, v)),
                    QuantityBound::RangeOnly => {
                        matches!((low, high), (Some(l), Some(h)) if l < h)
                    }
                })
            })
        }

        let modes: [(&str, &str); 4] = [
            ("default", "BEGIN"),
            (
                "recent only",
                "BEGIN; DROP INDEX idx_search_quantity; DROP INDEX idx_search_quantity_high; \
                 DROP INDEX idx_search_quantity_range; DROP INDEX idx_search_quantity_canonical; \
                 DROP INDEX idx_search_quantity_canonical_high; \
                 DROP INDEX idx_search_quantity_canonical_range; SET LOCAL enable_seqscan = off; \
                 SET LOCAL enable_bitmapscan = off",
            ),
            (
                "value and range indexes",
                "BEGIN; DROP INDEX idx_search_quantity_recent; SET LOCAL enable_seqscan = off",
            ),
            (
                "table scan",
                "BEGIN; SET LOCAL enable_indexscan = off; SET LOCAL enable_bitmapscan = off; SET LOCAL enable_indexonlyscan = off",
            ),
        ];
        for prefix in [
            SearchPrefix::Eq,
            SearchPrefix::Ne,
            SearchPrefix::Gt,
            SearchPrefix::Ge,
            SearchPrefix::Lt,
            SearchPrefix::Le,
            SearchPrefix::Sa,
            SearchPrefix::Eb,
            SearchPrefix::Ap,
        ] {
            for search in ["100|mg", "100.0|mg", "0.1|g"] {
                let quantity = FhirQuantityValue::parse(search).expect("a quantity");
                let code = quantity.code.clone().unwrap();
                let interval = quantity.number.interval_predicate(prefix);
                let (_, cunit) =
                    helios_fhirpath::ucum::canonicalize_quantity(quantity.number.value, &code)
                        .unwrap();
                let mapped = QuantityIntervalPredicate {
                    any_of: interval
                        .any_of
                        .iter()
                        .map(|group| {
                            group
                                .iter()
                                .map(|bound| match *bound {
                                    QuantityBound::Low(c, v) => {
                                        QuantityBound::Low(c, canon(v, &code))
                                    }
                                    QuantityBound::High(c, v) => {
                                        QuantityBound::High(c, canon(v, &code))
                                    }
                                    QuantityBound::RangeOnly => QuantityBound::RangeOnly,
                                })
                                .collect()
                        })
                        .collect(),
                };
                let mut expected: Vec<String> = Vec::new();
                for (n, (unit, low, high)) in rows.iter().enumerate() {
                    let (clow, chigh) = match (low, high) {
                        (Some(l), Some(h)) => {
                            let (a, b) = canonical_range(*l, *h, |x| canon(x, unit));
                            (Some(a), Some(b))
                        }
                        _ => (
                            low.map(|l| if l == open_low { l } else { canon(l, unit) }),
                            high.map(|h| canon(h, unit)),
                        ),
                    };
                    let row_cunit = helios_fhirpath::ucum::canonicalize_quantity(1.0, unit)
                        .map(|(_, u)| u)
                        .unwrap();
                    let raw = *unit == code && matches(&interval, *low, *high);
                    let canonical = row_cunit == cunit && matches(&mapped, clow, chigh);
                    if raw || canonical {
                        expected.push(format!("r{n:02}"));
                    }
                }

                let mut next = 0;
                let (predicate, params) = quantity_predicate("", prefix, search, &mut next)
                    .expect("a numeric search value");
                let predicate = inline_binds(&predicate, &params);
                for (mode, setup) in modes {
                    for (shape, sql) in [
                        (
                            "ids",
                            format!(
                                "SELECT resource_id FROM search_index WHERE tenant_id = 'rt'
                                   AND resource_type = 'Observation'
                                   AND param_name = 'value-quantity' AND {predicate}"
                            ),
                        ),
                        (
                            "page",
                            format!(
                                "SELECT DISTINCT resource_id, last_updated FROM search_index
                                  WHERE tenant_id = 'rt' AND resource_type = 'Observation'
                                    AND param_name = 'value-quantity' AND {predicate}
                                  ORDER BY last_updated DESC, resource_id ASC LIMIT 1000"
                            ),
                        ),
                    ] {
                        client.batch_execute(setup).await.unwrap();
                        let result = client.query(sql.as_str(), &[]).await;
                        client.batch_execute("ROLLBACK").await.unwrap();
                        let mut got: Vec<String> = result
                            .unwrap_or_else(|e| panic!("{prefix:?} {search} {mode}: {e}\n{sql}"))
                            .iter()
                            .map(|r| r.get::<_, String>(0))
                            .collect();
                        got.sort();
                        assert_eq!(
                            got, expected,
                            "{prefix:?} {search} via {mode} ({shape})\n{sql}"
                        );
                    }
                }
            }
        }
    }

    /// v43 backfills the end of every existing date row from its own
    /// precision, in UTC whatever the session zone, clamps at the supported
    /// limit, leaves non-date rows alone, and puts the end on the date indexes.
    #[tokio::test]
    async fn postgres_integration_v42_to_v43_backfills_date_range_ends() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let pg = shared_pg().await;
        let backend = create_v42_database(
            pg,
            &format!("hfs_v43_test_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        let mut client = backend.get_client().await.unwrap();
        let at = |s: &str| {
            chrono::DateTime::parse_from_rfc3339(s)
                .expect("fixture instant")
                .with_timezone(&Utc)
        };

        // (id, precision, value_date, expected value_date_end). The day row
        // is the US spring-forward date: with the session zone below, local
        // arithmetic would make that day 23 hours long.
        let rows: &[(&str, Option<&str>, &str, &str)] = &[
            (
                "year",
                Some("year"),
                "2020-01-01T00:00:00Z",
                "2021-01-01T00:00:00Z",
            ),
            (
                "month",
                Some("month"),
                "2020-02-01T00:00:00Z",
                "2020-03-01T00:00:00Z",
            ),
            (
                "day",
                Some("day"),
                "2020-03-08T00:00:00Z",
                "2020-03-09T00:00:00Z",
            ),
            (
                "hour",
                Some("hour"),
                "2020-03-08T05:00:00Z",
                "2020-03-08T06:00:00Z",
            ),
            (
                "minute",
                Some("minute"),
                "2020-03-08T05:30:00Z",
                "2020-03-08T05:31:00Z",
            ),
            (
                "second",
                Some("second"),
                "2020-03-08T05:30:10Z",
                "2020-03-08T05:30:11Z",
            ),
            (
                "millisecond",
                Some("millisecond"),
                "2020-03-08T05:30:10.123Z",
                "2020-03-08T05:30:10.124Z",
            ),
            (
                "composite",
                None,
                "2020-03-08T05:30:10Z",
                "2020-03-08T05:30:10.000001Z",
            ),
            (
                "last-year",
                Some("year"),
                "9999-01-01T00:00:00Z",
                "9999-12-31T23:59:59.999999Z",
            ),
        ];
        for (id, precision, value, _) in rows {
            client
                .execute(
                    "INSERT INTO search_index
                     (tenant_id, resource_type, resource_id, param_name, value_date, value_date_precision)
                     VALUES ('tenant-a', 'Encounter', $1, 'date', $2, $3)",
                    &[id, &at(value), precision],
                )
                .await
                .expect("seed a pre-v43 date row");
        }
        client
            .execute(
                "INSERT INTO search_index
                 (tenant_id, resource_type, resource_id, param_name, value_token_code)
                 VALUES ('tenant-a', 'Encounter', 'token', 'status', 'finished')",
                &[],
            )
            .await
            .expect("seed a pre-v43 token row");
        client
            .execute("SET TimeZone = 'America/New_York'", &[])
            .await
            .expect("set a zone with DST");

        initialize_schema(&mut client)
            .await
            .expect("migrate v42 to v43");
        assert_eq!(get_schema_version(&client).await.unwrap(), SCHEMA_VERSION);
        assert_eq!(
            column_type(&client, "search_index", "value_date_end")
                .await
                .as_deref(),
            Some("timestamp with time zone")
        );

        for (id, _, _, expected) in rows {
            let end: Option<chrono::DateTime<Utc>> = client
                .query_one(
                    "SELECT value_date_end FROM search_index WHERE resource_id = $1",
                    &[id],
                )
                .await
                .expect("read backfilled end")
                .get(0);
            assert_eq!(end, Some(at(expected)), "{id}");
        }
        let token_end: Option<chrono::DateTime<Utc>> = client
            .query_one(
                "SELECT value_date_end FROM search_index WHERE resource_id = 'token'",
                &[],
            )
            .await
            .expect("read the token row")
            .get(0);
        assert_eq!(token_end, None, "a non-date row has no range");

        for (name, include) in [
            (
                "idx_search_date",
                "INCLUDE (resource_id, last_updated, value_date_end)",
            ),
            (
                "idx_search_date_recent",
                "INCLUDE (value_date, value_date_end)",
            ),
            ("idx_search_date_end", "INCLUDE (resource_id, last_updated)"),
        ] {
            let definition = index_definition(&client, name)
                .await
                .unwrap_or_else(|| panic!("{name} must exist after v43"));
            assert!(definition.contains(include), "{name}: {definition}");
            // The end index is partial on the end itself: see the v43 docs.
            let predicate = if name == "idx_search_date_end" {
                "WHERE (value_date_end IS NOT NULL)"
            } else {
                "WHERE (value_date IS NOT NULL)"
            };
            assert!(definition.contains(predicate), "{name}: {definition}");
        }
        assert!(
            index_definition(&client, "idx_search_date_end")
                .await
                .is_some_and(|d| d.contains("param_name, value_date_end)")),
            "idx_search_date_end is keyed on the end"
        );

        // Idempotent: a restart at v43 migrates nothing and keeps the ends.
        initialize_schema(&mut client)
            .await
            .expect("reinitialize current schema");
        let backfilled: i64 = client
            .query_one(
                "SELECT COUNT(*) FROM search_index WHERE value_date_end IS NOT NULL",
                &[],
            )
            .await
            .expect("count backfilled rows")
            .get(0);
        assert_eq!(backfilled, rows.len() as i64);
    }

    /// Seeds `count` date rows of mixed precisions into a v42 `search_index`.
    async fn seed_v42_date_rows(client: &deadpool_postgres::Client, count: i64) {
        client
            .execute(
                "INSERT INTO search_index
                     (tenant_id, resource_type, resource_id, param_name, value_date,
                      value_date_precision, last_updated)
                 SELECT 'tenant-a', 'Encounter', 'd-' || g, 'date',
                        timestamptz '1990-01-01' + (g % 9000) * interval '1 day' + (g % 86400) * interval '1 second',
                        (ARRAY['year','month','day','hour','minute','second','millisecond'])[1 + g % 7],
                        now()
                 FROM generate_series(1, $1::bigint) g",
                &[&count],
            )
            .await
            .expect("seed v42 date rows");
    }

    async fn date_range_fingerprint(client: &deadpool_postgres::Client) -> (i64, String) {
        let row = client
            .query_one(
                "SELECT COUNT(value_date_end),
                        md5(string_agg(resource_id || '=' || coalesce(value_date_end::text, 'null'),
                                       ',' ORDER BY resource_id))
                 FROM search_index",
                &[],
            )
            .await
            .expect("fingerprint value_date_end");
        (row.get(0), row.get(1))
    }

    async fn assert_v43_indexes_are_final(client: &deadpool_postgres::Client) {
        for spec in &DATE_END_INDEXES {
            assert_eq!(
                date_index_state(client, spec.name, spec.definition)
                    .await
                    .unwrap(),
                Some(true),
                "{} must be valid and in its v43 shape",
                spec.name
            );
            assert_eq!(
                date_index_state(client, spec.temp_name, spec.definition)
                    .await
                    .unwrap(),
                None,
                "{} must not be left behind",
                spec.temp_name
            );
        }
    }

    #[tokio::test]
    async fn postgres_integration_v42_to_v43_resumes_from_a_half_backfilled_table() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let pg = shared_pg().await;
        let rows = 30_000;

        let direct = create_v42_database(
            pg,
            &format!("hfs_v43_direct_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        let mut direct_client = direct.get_client().await.unwrap();
        seed_v42_date_rows(&direct_client, rows).await;
        initialize_schema(&mut direct_client)
            .await
            .expect("migrate in one pass");
        let expected = date_range_fingerprint(&direct_client).await;
        assert_eq!(expected.0, rows, "every date row gets an end");

        let resumed = create_v42_database(
            pg,
            &format!("hfs_v43_resumed_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        let mut client = resumed.get_client().await.unwrap();
        seed_v42_date_rows(&client, rows).await;
        // What a crash after a few committed batches leaves behind: the column
        // and part of the backfill, still at v42.
        client
            .batch_execute("ALTER TABLE search_index ADD COLUMN value_date_end TIMESTAMPTZ")
            .await
            .expect("add the column");
        let filled = backfill_date_range_end_batch(&client, 0, 20)
            .await
            .expect("backfill one batch");
        assert!(filled > 0 && (filled as i64) < rows, "partial: {filled}");
        assert_eq!(get_schema_version(&client).await.unwrap(), 42);

        initialize_schema(&mut client)
            .await
            .expect("resume the migration");
        assert_eq!(get_schema_version(&client).await.unwrap(), SCHEMA_VERSION);
        assert_eq!(date_range_fingerprint(&client).await, expected);
        assert_v43_indexes_are_final(&client).await;
    }

    #[tokio::test]
    async fn postgres_integration_v42_to_v43_rebuilds_an_interrupted_index_build() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let backend = create_v42_database(
            shared_pg().await,
            &format!("hfs_v43_invalid_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        let mut client = backend.get_client().await.unwrap();
        // The leftover of a concurrent build that was cut short: invalid, and
        // the wrong shape besides.
        client
            .batch_execute("CREATE INDEX idx_search_date_end_v43_new ON search_index (tenant_id)")
            .await
            .expect("create the leftover");
        client
            .batch_execute(
                "UPDATE pg_index SET indisvalid = FALSE
                 WHERE indexrelid = 'idx_search_date_end_v43_new'::regclass",
            )
            .await
            .expect("invalidate the leftover");

        initialize_schema(&mut client)
            .await
            .expect("migrate over the leftover");
        assert_eq!(get_schema_version(&client).await.unwrap(), SCHEMA_VERSION);
        assert_v43_indexes_are_final(&client).await;
    }

    #[tokio::test]
    async fn postgres_integration_v42_to_v43_failure_keeps_the_marker_at_v42() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let backend = create_v42_database(
            shared_pg().await,
            &format!("hfs_v43_failure_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        let mut client = backend.get_client().await.unwrap();
        seed_v42_date_rows(&client, 2_000).await;
        client
            .batch_execute(
                "SET statement_timeout = '900ms'; CREATE TABLE idx_search_date_end (x INT)",
            )
            .await
            .expect("occupy the index name");

        let error = initialize_schema(&mut client)
            .await
            .expect_err("a table named like the index must fail the step");
        assert!(
            error.to_string().contains("Migration v42->v43 failed"),
            "unexpected migration error: {error}"
        );
        assert_eq!(get_schema_version(&client).await.unwrap(), 42);
        assert_eq!(statement_timeout(&client).await, "900ms");
        // The backfill had already committed.
        let (filled, _) = date_range_fingerprint(&client).await;
        assert_eq!(filled, 2_000);

        client
            .batch_execute("DROP TABLE idx_search_date_end")
            .await
            .expect("free the name");
        initialize_schema(&mut client).await.expect("retry");
        assert_eq!(get_schema_version(&client).await.unwrap(), SCHEMA_VERSION);
        assert_v43_indexes_are_final(&client).await;
    }

    /// #1506: v43's closing `ANALYZE` is best-effort and bounded. Held past
    /// its bound it is cancelled, and still the step completes and is stamped,
    /// a warning says autovacuum will fill in the statistics, and the session
    /// gets its own `statement_timeout` back — neither the `ANALYZE` bound nor
    /// the 0 the backfill ran under stays on the pooled connection.
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn postgres_integration_v42_to_v43_analyze_timeout_is_bounded_and_best_effort() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let backend = create_v42_database(
            shared_pg().await,
            &format!("hfs_v43_analyze_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        let mut client = backend.get_client().await.unwrap();
        // No autovacuum ANALYZE may fill in the statistics behind the test.
        client
            .batch_execute("ALTER TABLE search_index SET (autovacuum_enabled = false)")
            .await
            .expect("keep autovacuum off search_index");
        seed_v42_date_rows(&client, 1_000).await;
        // ANALYZE evaluates the predicate of every partial index on each
        // sampled row. This one sleeps 50 ms a row while the session runs the
        // migration's `ANALYZE search_index` — 50 s for the 1,000-row sample —
        // and returns at once in every other statement, so nothing but that
        // ANALYZE is held.
        client
            .batch_execute(
                "CREATE FUNCTION hold_v43_analyze(t text) RETURNS boolean
                 LANGUAGE plpgsql IMMUTABLE AS $$
                 BEGIN
                     IF upper(current_query()) = 'ANALYZE SEARCH_INDEX' THEN
                         PERFORM pg_sleep(0.05);
                     END IF;
                     RETURN true;
                 END
                 $$;
                 CREATE INDEX hold_v43_analyze ON search_index (tenant_id)
                 WHERE hold_v43_analyze(tenant_id);
                 SET statement_timeout = '20s';",
            )
            .await
            .expect("hold the post-migration ANALYZE");
        let session: i32 = client
            .query_one("SELECT pg_backend_pid()", &[])
            .await
            .unwrap()
            .get(0);

        let started = tokio::time::Instant::now();
        POST_MIGRATION_ANALYZE_TIMEOUT_OVERRIDE
            .scope("300ms", initialize_schema(&mut client))
            .await
            .expect("an ANALYZE timeout must not fail the migration");
        let elapsed = started.elapsed();

        // Bounded: the ANALYZE waited for its own bound, and that bound — not
        // the session's 20 s, nor the 50 s the hold lasts — ended it.
        assert!(
            elapsed >= Duration::from_millis(300),
            "the ANALYZE was not held until its bound: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(10),
            "the ANALYZE bound did not bound startup: {elapsed:?}"
        );
        // Best-effort: v43 is stamped and complete, without the statistics
        // the cancelled ANALYZE would have written.
        assert_eq!(get_schema_version(&client).await.unwrap(), SCHEMA_VERSION);
        assert_v43_indexes_are_final(&client).await;
        assert_eq!(date_range_fingerprint(&client).await.0, 1_000);
        let end_statistics: i64 = client
            .query_one(
                "SELECT COUNT(*) FROM pg_stats
                 WHERE schemaname = current_schema() AND tablename = 'search_index'
                   AND attname = 'value_date_end'",
                &[],
            )
            .await
            .expect("read value_date_end statistics")
            .get(0);
        assert_eq!(end_statistics, 0, "the ANALYZE must have been cancelled");
        logs_assert(|lines: &[&str]| {
            let warning = lines
                .iter()
                .find(|line| line.contains("Migration v42->v43: optional ANALYZE failed"))
                .ok_or_else(|| format!("no ANALYZE warning in {lines:?}"))?;
            for needle in [" WARN ", "statement timeout", "autovacuum"] {
                if !warning.contains(needle) {
                    return Err(format!("{needle:?} missing from {warning}"));
                }
            }
            Ok(())
        });

        // The session's own timeout is back, and the pool hands that session
        // out again with it; its other sessions never saw a change.
        assert_eq!(statement_timeout(&client).await, "20s");
        drop(client);
        let client = backend.get_client().await.unwrap();
        let reused: i32 = client
            .query_one("SELECT pg_backend_pid()", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(reused, session, "the pool must hand out the same session");
        assert_eq!(statement_timeout(&client).await, "20s");
        let other_client = backend.get_client().await.unwrap();
        assert_eq!(statement_timeout(&other_client).await, "30s");
        drop(other_client);

        client
            .batch_execute(
                "DROP INDEX hold_v43_analyze;
                 DROP FUNCTION hold_v43_analyze(text);",
            )
            .await
            .expect("release the ANALYZE hold");
    }

    /// #1506: the version floor startup enforces — PostgreSQL 14, the first
    /// release with negative `split_part` positions (v42) and TID range scans
    /// (the v43 backfill).
    #[test]
    fn server_version_floor_is_postgresql_14() {
        for (version_num, version) in [(90_624, "9.6.24"), (120_022, "12.22"), (130_023, "13.23")] {
            let error = check_server_version(version_num, version)
                .expect_err(version)
                .to_string();
            assert!(
                error.contains(&format!(
                    "PostgreSQL {version} (server_version_num {version_num})"
                )) && error.contains("HFS needs PostgreSQL 14 or later")
                    && error.contains("The schema was not changed"),
                "{error}"
            );
        }
        for (version_num, version) in [
            (140_000, "14.0"),
            (140_024, "14.24"),
            (160_015, "16.15"),
            (180_000, "18.0"),
        ] {
            check_server_version(version_num, version).expect(version);
        }
    }

    #[test]
    fn legacy_stored_view_drop_order_and_timeout_formatting() {
        let present = PresentLegacyStoredViews {
            triggers: LEGACY_STORED_VIEW_TRIGGERS
                .iter()
                .map(|n| ("my\"schema".to_string(), (*n).to_string()))
                .collect(),
            functions: LEGACY_STORED_VIEW_FUNCTIONS
                .iter()
                .map(|n| ("public".to_string(), (*n).to_string()))
                .collect(),
            schema: true,
            tables: LEGACY_STORED_VIEW_TABLES
                .iter()
                .map(|n| ("public".to_string(), (*n).to_string()))
                .collect(),
        };
        assert_eq!(
            present.tx1_sql(),
            concat!(
                "DROP TRIGGER IF EXISTS \"hfs_sof_views_insert\" ON \"my\"\"schema\".\"resources\";\n",
                "DROP TRIGGER IF EXISTS \"hfs_sof_views_update\" ON \"my\"\"schema\".\"resources\";\n",
                "DROP TRIGGER IF EXISTS \"hfs_sof_views_delete\" ON \"my\"\"schema\".\"resources\";\n",
                "DROP TRIGGER IF EXISTS \"hfs_sof_views_truncate\" ON \"my\"\"schema\".\"resources\";\n",
                "DROP FUNCTION IF EXISTS \"public\".\"hfs_sof_views_maintain\"();\n",
                "DROP FUNCTION IF EXISTS \"public\".\"hfs_sof_views_truncated\"();\n",
            )
        );
        assert_eq!(
            present.tx2_sql(),
            concat!(
                "DROP SCHEMA IF EXISTS \"hfs_sof_views\" CASCADE;\n",
                "DROP TABLE IF EXISTS \"public\".\"sof_stored_view_pending\";\n",
                "DROP TABLE IF EXISTS \"public\".\"sof_stored_view_stale\";\n",
                "DROP TABLE IF EXISTS \"public\".\"sof_stored_views\";\n",
            )
        );
        assert_eq!(format_pg_timeout(Duration::from_secs(10)), "10s");
        assert_eq!(format_pg_timeout(Duration::from_millis(200)), "200ms");
        assert_eq!(format_pg_timeout(Duration::ZERO), "1ms");

        // Backoff doubles up to the 15-minute cap.
        let cap = LEGACY_STORED_VIEW_RETRY_MAX_INTERVAL;
        let mut delay = LEGACY_STORED_VIEW_RETRY_INTERVAL;
        let expected = [60, 120, 240, 480, 900, 900];
        for secs in expected {
            delay = next_legacy_cleanup_backoff(delay, cap);
            assert_eq!(delay, Duration::from_secs(secs));
        }

        // Only lock timeout, query canceled, deadlock, serialization failure,
        // and connection/shutdown states retry.
        assert!(is_retryable_sqlstate(
            &tokio_postgres::error::SqlState::LOCK_NOT_AVAILABLE
        ));
        assert!(is_retryable_sqlstate(
            &tokio_postgres::error::SqlState::QUERY_CANCELED
        ));
        assert!(is_retryable_sqlstate(
            &tokio_postgres::error::SqlState::T_R_DEADLOCK_DETECTED
        ));
        assert!(is_retryable_sqlstate(
            &tokio_postgres::error::SqlState::T_R_SERIALIZATION_FAILURE
        ));
        assert!(is_retryable_sqlstate(
            &tokio_postgres::error::SqlState::CONNECTION_FAILURE
        ));
        assert!(!is_retryable_sqlstate(
            &tokio_postgres::error::SqlState::INSUFFICIENT_PRIVILEGE
        ));
        assert!(!is_retryable_sqlstate(
            &tokio_postgres::error::SqlState::OUT_OF_MEMORY
        ));
    }

    /// #1506: on a real PostgreSQL 13 startup fails with the version error
    /// before it takes the migration lock or creates anything. Ignored by
    /// default because it pulls an end-of-life image nothing else in CI needs.
    #[tokio::test]
    #[ignore = "pulls postgres:13-alpine; run with --ignored to check the version guard end to end"]
    async fn postgres_integration_postgresql_13_is_refused_before_any_change() {
        let run_id = std::env::var("GITHUB_RUN_ID").unwrap_or_default();
        let container = crate::container_cleanup::with_cleanup_label(
            Postgres::default()
                .with_tag("13-alpine")
                .with_label("github.run_id", &run_id),
        )
        .start()
        .await
        .expect("start PostgreSQL 13 container");
        let pg = SharedPg {
            host: container.get_host().await.expect("host").to_string(),
            port: container.get_host_port_ipv4(5432).await.expect("port"),
            _container: container,
        };
        let backend = create_database(&pg, "hfs_pg13_refused").await;
        let mut client = backend.get_client().await.unwrap();

        let error = initialize_schema(&mut client)
            .await
            .expect_err("PostgreSQL 13 must be refused")
            .to_string();
        assert!(
            error.contains("PostgreSQL 13.") && error.contains("HFS needs PostgreSQL 14 or later"),
            "{error}"
        );
        let schema_version: Option<String> = client
            .query_one("SELECT to_regclass('schema_version')::text", &[])
            .await
            .expect("look for schema_version")
            .get(0);
        assert_eq!(schema_version, None, "nothing may be created");
        let advisory_locks: i64 = client
            .query_one(
                "SELECT COUNT(*) FROM pg_locks WHERE locktype = 'advisory'",
                &[],
            )
            .await
            .expect("count advisory locks")
            .get(0);
        assert_eq!(advisory_locks, 0, "the migration lock must not be taken");
    }

    /// Asserts `error` is the startup refusal of a database that records a
    /// newer schema version than this build's, for the database `database`.
    fn assert_newer_schema_refusal(error: StorageError, database: &str) {
        assert!(
            matches!(
                &error,
                StorageError::Backend(BackendError::Internal { backend_name, .. })
                    if backend_name == "postgres"
            ),
            "{error:?}"
        );
        let message = error.to_string();
        for expected in [
            format!("'{database}'"),
            format!("has schema_version {}", SCHEMA_VERSION + 1),
            format!("the {SCHEMA_VERSION} this HFS build supports"),
            "written by a newer HFS".to_string(),
            "The schema was not changed".to_string(),
        ] {
            assert!(message.contains(&expected), "{expected:?} not in {message}");
        }
    }

    /// #2367: a database that records a newer schema version than this build's
    /// is refused under the migration lock before anything is written; neither
    /// the version nor any index changes, not even through the `ensure_*` steps
    /// that follow the migrations.
    #[tokio::test]
    async fn postgres_integration_newer_schema_version_is_refused_before_any_change() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let name = format!("hfs_newer_schema_{}", uuid::Uuid::new_v4().simple());
        let backend = create_database(shared_pg().await, &name).await;
        let mut client = backend.get_client().await.unwrap();
        initialize_schema(&mut client)
            .await
            .expect("initialize current schema fixture");

        // The patient export index is what `ensure_patient_export_index`
        // recreates, so a refused start that still ran the ensure steps would
        // bring it back.
        client
            .batch_execute(&format!("DROP INDEX {PATIENT_EXPORT_INDEX_NAME}"))
            .await
            .expect("drop the probe index");
        force_schema_version(&client, SCHEMA_VERSION + 1)
            .await
            .expect("play a newer build");
        let before = schema_indexes(&client).await;
        assert_eq!(patient_export_index_state(&client).await.unwrap(), None);

        let error = initialize_schema(&mut client)
            .await
            .expect_err("a newer schema_version must be refused");
        assert_newer_schema_refusal(error, &name);
        assert_eq!(recorded_versions(&client).await, vec![SCHEMA_VERSION + 1]);
        assert_eq!(schema_indexes(&client).await, before);
        assert_eq!(
            patient_export_index_state(&client).await.unwrap(),
            None,
            "the ensure steps must not run"
        );
        let advisory_locks: i64 = client
            .query_one(
                "SELECT COUNT(*) FROM pg_locks
                 WHERE locktype = 'advisory' AND pid = pg_backend_pid()",
                &[],
            )
            .await
            .expect("count advisory locks")
            .get(0);
        assert_eq!(advisory_locks, 0, "the migration lock must be released");

        // The path `hfs` takes is refused the same way.
        let error = backend
            .init_schema()
            .await
            .expect_err("the hfs startup path must be refused");
        assert_newer_schema_refusal(error, &name);
        assert!(!backend.has_patient_export_index());
        assert_eq!(recorded_versions(&client).await, vec![SCHEMA_VERSION + 1]);
        assert_eq!(schema_indexes(&client).await, before);

        // At this build's version the same database initializes again, and
        // the ensure steps run.
        force_schema_version(&client, SCHEMA_VERSION)
            .await
            .expect("play this build");
        initialize_schema(&mut client)
            .await
            .expect("a database at this build's version initializes");
        assert_eq!(get_schema_version(&client).await.unwrap(), SCHEMA_VERSION);
        assert_eq!(
            patient_export_index_state(&client).await.unwrap(),
            Some(true)
        );
    }

    /// #2367: `set_schema_version` records a version unless the table already
    /// records it or a newer one, as a single statement that always leaves one
    /// row, through a plain client and through a transaction alike.
    #[tokio::test]
    async fn postgres_integration_schema_version_write_never_lowers() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let backend = create_database(
            shared_pg().await,
            &format!("hfs_version_write_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        let mut client = backend.get_client().await.unwrap();
        assert_eq!(get_schema_version(&client).await.unwrap(), 0);
        assert_eq!(recorded_versions(&client).await, Vec::<i32>::new());

        set_schema_version(&client, 5).await.expect("first write");
        assert_eq!(recorded_versions(&client).await, vec![5]);
        set_schema_version(&client, 3).await.expect("lower write");
        assert_eq!(recorded_versions(&client).await, vec![5]);
        set_schema_version(&client, 5).await.expect("equal write");
        assert_eq!(recorded_versions(&client).await, vec![5]);
        set_schema_version(&client, 7).await.expect("higher write");
        assert_eq!(recorded_versions(&client).await, vec![7]);

        let tx = client.transaction().await.unwrap();
        set_schema_version(&tx, 6)
            .await
            .expect("lower write in a transaction");
        tx.commit().await.unwrap();
        assert_eq!(recorded_versions(&client).await, vec![7]);

        force_schema_version(&client, SCHEMA_VERSION + 1)
            .await
            .expect("play a newer build");
        set_schema_version(&client, SCHEMA_VERSION)
            .await
            .expect("this build's write");
        assert_eq!(recorded_versions(&client).await, vec![SCHEMA_VERSION + 1]);
    }

    /// #1283: v51 -> v52 adds the deferred-rebuild marker to `bulk_manifests`
    /// even under a session `statement_timeout` shorter than the index build,
    /// stamps its own marker, gives the session its timeout back, and is a
    /// no-op on a restart that finds the columns and index but not the marker.
    #[tokio::test]
    async fn postgres_integration_v51_to_v52_adds_index_pending_under_a_short_timeout() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let backend = create_database(
            shared_pg().await,
            &format!("hfs_v52_test_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        let mut client = backend.get_client().await.unwrap();
        initialize_schema(&mut client)
            .await
            .expect("initialize current schema fixture");
        client
            .batch_execute(
                "DROP INDEX idx_bulk_manifests_index_pending;
                 ALTER TABLE bulk_manifests
                     DROP COLUMN index_pending, DROP COLUMN index_pending_types",
            )
            .await
            .expect("remove the v52 marker from the fixture");
        force_schema_version(&client, 51)
            .await
            .expect("mark fixture as v51");
        client
            .batch_execute(
                "SET statement_timeout = '50ms';
                 CREATE FUNCTION delay_v52_create_index() RETURNS event_trigger
                 LANGUAGE plpgsql AS $$
                 BEGIN
                     PERFORM pg_sleep(0.2);
                 END
                 $$;
                 CREATE EVENT TRIGGER delay_v52_create_index
                 ON ddl_command_start WHEN TAG IN ('CREATE INDEX')
                 EXECUTE FUNCTION delay_v52_create_index();",
            )
            .await
            .expect("install delayed v52 CREATE INDEX injection");

        initialize_schema(&mut client)
            .await
            .expect("migrate v51 to v52");
        client
            .batch_execute(
                "DROP EVENT TRIGGER delay_v52_create_index;
                 DROP FUNCTION delay_v52_create_index();",
            )
            .await
            .expect("remove delayed v52 CREATE INDEX injection");
        assert_eq!(get_schema_version(&client).await.unwrap(), SCHEMA_VERSION);
        assert_eq!(statement_timeout(&client).await, "50ms");
        let definition = index_definition(&client, "idx_bulk_manifests_index_pending")
            .await
            .expect("v52 index must exist");
        assert!(
            definition.contains("(added_at)") && definition.contains("WHERE index_pending"),
            "unexpected v52 index: {definition}"
        );

        // A restart that finds the columns and index but lost the marker.
        force_schema_version(&client, 51).await.unwrap();
        initialize_schema(&mut client)
            .await
            .expect("re-run v52 over an applied schema");
        assert_eq!(get_schema_version(&client).await.unwrap(), SCHEMA_VERSION);
    }

    /// Seeds live and soft-deleted rows for two tenants.
    async fn seed_live_and_deleted_resources(client: &deadpool_postgres::Client) {
        client
            .batch_execute(
                "INSERT INTO resources
                     (tenant_id, resource_type, id, version_id, data, last_updated,
                      fhir_version, is_deleted)
                 SELECT t, 'Patient', t || '-' || n, '1',
                        jsonb_build_object('resourceType', 'Patient'), now(), '4.0', n % 4 = 0
                 FROM unnest(ARRAY['tenant-a', 'tenant-b']) AS t,
                      generate_series(1, 40) AS n",
            )
            .await
            .expect("seed live and deleted resources");
    }

    /// #1911: v48 -> v49 builds `idx_resources_live_tenant` concurrently even
    /// under a session `statement_timeout` shorter than the build, restores
    /// that timeout afterwards, and leaves a valid index alone on every later
    /// run — including a restart that finds the index but not the marker.
    #[tokio::test]
    async fn postgres_integration_v48_to_v49_builds_valid_idempotent_live_tenant_index() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let backend = create_v48_database(
            shared_pg().await,
            &format!("hfs_v49_test_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        let mut client = backend.get_client().await.unwrap();
        seed_live_and_deleted_resources(&client).await;
        client
            .batch_execute(
                "SET statement_timeout = '900ms';
                 CREATE FUNCTION delay_v49_create_index() RETURNS event_trigger
                 LANGUAGE plpgsql AS $$
                 BEGIN
                     PERFORM pg_sleep(1.2);
                 END
                 $$;
                 CREATE EVENT TRIGGER delay_v49_create_index
                 ON ddl_command_start WHEN TAG IN ('CREATE INDEX')
                 EXECUTE FUNCTION delay_v49_create_index();",
            )
            .await
            .expect("install delayed v49 CREATE INDEX injection");

        let started = tokio::time::Instant::now();
        initialize_schema(&mut client)
            .await
            .expect("migrate v48 to v49");
        let elapsed = started.elapsed();
        client
            .batch_execute(
                "DROP EVENT TRIGGER delay_v49_create_index;
                 DROP FUNCTION delay_v49_create_index();",
            )
            .await
            .expect("remove delayed v49 CREATE INDEX injection");
        assert!(
            elapsed >= Duration::from_millis(1_100),
            "CREATE INDEX injection did not outlast the session timeout: {elapsed:?}"
        );
        assert_eq!(get_schema_version(&client).await.unwrap(), SCHEMA_VERSION);
        assert_eq!(SCHEMA_VERSION, 60);
        assert_eq!(
            live_tenant_count_index_state(&client).await.unwrap(),
            Some(true)
        );
        let definition = index_definition(&client, LIVE_TENANT_COUNT_INDEX_NAME)
            .await
            .expect("v49/v60 index must exist");
        assert!(
            definition.contains("USING btree (tenant_id, fhir_version, resource_type)")
                && definition.contains("WHERE (is_deleted = false)"),
            "unexpected live-tenant index: {definition}"
        );
        // The migration session gets its own timeout back; the pool's other
        // sessions never saw the change.
        assert_eq!(statement_timeout(&client).await, "900ms");
        let other_client = backend.get_client().await.unwrap();
        assert_eq!(statement_timeout(&other_client).await, "30s");
        drop(other_client);

        let oid = index_oid(&client, LIVE_TENANT_COUNT_INDEX_NAME).await;
        initialize_schema(&mut client)
            .await
            .expect("reinitialize current schema");
        assert_eq!(
            index_oid(&client, LIVE_TENANT_COUNT_INDEX_NAME).await,
            oid,
            "reinitialization must keep the valid index"
        );

        // A crash after the build but before the marker, or an operator who
        // pre-built the index: the step finds it valid and only stamps v49.
        force_schema_version(&client, 48).await.unwrap();
        initialize_schema(&mut client)
            .await
            .expect("re-run v48 to v49 over a valid index");
        assert_eq!(get_schema_version(&client).await.unwrap(), SCHEMA_VERSION);
        assert_eq!(
            index_oid(&client, LIVE_TENANT_COUNT_INDEX_NAME).await,
            oid,
            "a valid pre-built index must be reused, not rebuilt"
        );
        assert_eq!(statement_timeout(&client).await, "900ms");
    }

    /// #1911: an index under the v49 name that cannot be trusted — invalid, as
    /// an interrupted `CREATE INDEX CONCURRENTLY` leaves it, or valid but of
    /// another shape — is dropped and rebuilt before v49 is stamped.
    #[tokio::test]
    async fn postgres_integration_v48_to_v49_repairs_unusable_index() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let backend = create_v48_database(
            shared_pg().await,
            &format!("hfs_v49_repair_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        let mut client = backend.get_client().await.unwrap();
        seed_live_and_deleted_resources(&client).await;

        client
            .batch_execute(
                "CREATE INDEX idx_resources_live_tenant ON resources (tenant_id)
                 WHERE is_deleted = FALSE;
                 UPDATE pg_index SET indisvalid = FALSE
                 WHERE indexrelid = 'idx_resources_live_tenant'::regclass",
            )
            .await
            .expect("leave an invalid index under the v49 name");
        assert_eq!(
            live_tenant_count_index_state(&client).await.unwrap(),
            Some(false)
        );
        let invalid_oid = index_oid(&client, LIVE_TENANT_COUNT_INDEX_NAME).await;
        initialize_schema(&mut client)
            .await
            .expect("repair the invalid index");
        assert_eq!(get_schema_version(&client).await.unwrap(), SCHEMA_VERSION);
        assert_eq!(
            live_tenant_count_index_state(&client).await.unwrap(),
            Some(true)
        );
        assert_ne!(
            index_oid(&client, LIVE_TENANT_COUNT_INDEX_NAME).await,
            invalid_oid,
            "the invalid index must be rebuilt"
        );

        for wrong_shape in [
            "CREATE INDEX idx_resources_live_tenant ON resources (id)",
            "CREATE INDEX idx_resources_live_tenant ON resources (tenant_id)",
            "CREATE INDEX idx_resources_live_tenant ON resources (tenant_id)
             WHERE is_deleted = FALSE",
            "CREATE INDEX idx_resources_live_tenant ON resources (tenant_id, resource_type)
             WHERE is_deleted = FALSE",
            "CREATE INDEX idx_resources_live_tenant ON resources (tenant_id, fhir_version, resource_type)",
            "CREATE INDEX idx_resources_live_tenant ON resources (tenant_id COLLATE \"C\", fhir_version, resource_type)
             WHERE is_deleted = FALSE",
        ] {
            client
                .batch_execute(&format!(
                    "DROP INDEX idx_resources_live_tenant; {wrong_shape}"
                ))
                .await
                .expect("replace the index with a wrong shape");
            assert_eq!(
                live_tenant_count_index_state(&client).await.unwrap(),
                Some(false),
                "{wrong_shape}"
            );
            force_schema_version(&client, 48).await.unwrap();
            initialize_schema(&mut client)
                .await
                .expect("repair the wrong-shape index");
            assert_eq!(get_schema_version(&client).await.unwrap(), SCHEMA_VERSION);
            assert_eq!(
                live_tenant_count_index_state(&client).await.unwrap(),
                Some(true),
                "{wrong_shape}"
            );
        }
    }

    /// #1911: a failed build surfaces as a migration error, leaves the marker
    /// at v48 and both timeouts as they were, and the next startup retries. A
    /// same-named table makes `CREATE INDEX` fail; it must not be mistaken for
    /// the index (no `IF NOT EXISTS`).
    #[tokio::test]
    async fn postgres_integration_v48_to_v49_build_failure_keeps_v48_and_retries() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let backend = create_v48_database(
            shared_pg().await,
            &format!("hfs_v49_retry_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        let mut client = backend.get_client().await.unwrap();
        client
            .batch_execute(
                "CREATE TABLE idx_resources_live_tenant (id text);
                 SET statement_timeout = '900ms'",
            )
            .await
            .expect("block the v49 index name with a table");

        let error = initialize_schema(&mut client)
            .await
            .expect_err("a blocked index name must fail v49");
        assert!(
            error.to_string().contains("Migration v48->v49 failed"),
            "unexpected migration error: {error}"
        );
        assert_eq!(get_schema_version(&client).await.unwrap(), 48);
        assert_eq!(live_tenant_count_index_state(&client).await.unwrap(), None);
        assert_eq!(
            statement_timeout(&client).await,
            "900ms",
            "a failed build must restore the session timeout"
        );
        let other_client = backend.get_client().await.unwrap();
        assert_eq!(statement_timeout(&other_client).await, "30s");
        drop(other_client);

        client
            .batch_execute("DROP TABLE idx_resources_live_tenant")
            .await
            .unwrap();
        initialize_schema(&mut client)
            .await
            .expect("retry v48 to v49");
        assert_eq!(get_schema_version(&client).await.unwrap(), SCHEMA_VERSION);
        assert_eq!(
            live_tenant_count_index_state(&client).await.unwrap(),
            Some(true)
        );
        assert_eq!(statement_timeout(&client).await, "900ms");
    }

    /// v59 -> v60 widens an existing v49 `(tenant_id)` index online via a
    /// concurrent `_v60` temp build + swap, survives a short `statement_timeout`,
    /// restores the session timeout, is idempotent on replay, and recovers from
    /// both an invalid `_v60` leftover and a crash between `DROP` and `RENAME`.
    #[tokio::test]
    async fn postgres_integration_v59_to_v60_widens_live_tenant_index_and_recovers() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let backend = create_database(
            shared_pg().await,
            &format!("hfs_v60_test_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        let mut client = backend.get_client().await.unwrap();
        initialize_schema(&mut client)
            .await
            .expect("initialize current schema fixture");
        seed_live_and_deleted_resources(&client).await;

        // Rewind the fixture to v59 with the legacy 1-column v49 index.
        client
            .batch_execute(
                "DROP INDEX idx_resources_live_tenant;
                 CREATE INDEX idx_resources_live_tenant ON resources (tenant_id)
                     WHERE is_deleted = FALSE;",
            )
            .await
            .expect("stage legacy v49 live-tenant index");
        force_schema_version(&client, 59)
            .await
            .expect("mark fixture as v59");
        assert_eq!(
            live_tenant_count_index_state(&client).await.unwrap(),
            Some(false)
        );

        // Migrate under a short statement_timeout with a delayed CREATE INDEX.
        client
            .batch_execute(
                "SET statement_timeout = '900ms';
                 CREATE FUNCTION delay_v60_create_index() RETURNS event_trigger
                 LANGUAGE plpgsql AS $$
                 BEGIN
                     PERFORM pg_sleep(1.2);
                 END
                 $$;
                 CREATE EVENT TRIGGER delay_v60_create_index
                 ON ddl_command_start WHEN TAG IN ('CREATE INDEX')
                 EXECUTE FUNCTION delay_v60_create_index();",
            )
            .await
            .expect("install delayed v60 CREATE INDEX injection");

        let started = tokio::time::Instant::now();
        initialize_schema(&mut client)
            .await
            .expect("migrate v59 to v60");
        let elapsed = started.elapsed();
        client
            .batch_execute(
                "DROP EVENT TRIGGER delay_v60_create_index;
                 DROP FUNCTION delay_v60_create_index();",
            )
            .await
            .expect("remove delayed v60 CREATE INDEX injection");
        assert!(
            elapsed >= Duration::from_millis(1_100),
            "CREATE INDEX injection did not outlast the session timeout: {elapsed:?}"
        );
        assert_eq!(get_schema_version(&client).await.unwrap(), SCHEMA_VERSION);
        assert_eq!(
            live_tenant_count_index_state(&client).await.unwrap(),
            Some(true)
        );
        assert_eq!(
            live_tenant_count_index_v60_state(&client, LIVE_TENANT_COUNT_INDEX_V60_TEMP_NAME)
                .await
                .unwrap(),
            None,
            "temp index must be renamed away after swap"
        );
        assert_eq!(statement_timeout(&client).await, "900ms");

        // Idempotent replay from v59 keeps the exact same valid OID.
        let oid = index_oid(&client, LIVE_TENANT_COUNT_INDEX_NAME).await;
        force_schema_version(&client, 59).await.unwrap();
        initialize_schema(&mut client)
            .await
            .expect("replay v59 to v60 over valid v60 index");
        assert_eq!(index_oid(&client, LIVE_TENANT_COUNT_INDEX_NAME).await, oid);
        assert_eq!(statement_timeout(&client).await, "900ms");

        // Recovery 1: invalid leftover `_v60` alongside legacy 1-column index.
        client
            .batch_execute(
                "DROP INDEX idx_resources_live_tenant;
                 CREATE INDEX idx_resources_live_tenant ON resources (tenant_id)
                     WHERE is_deleted = FALSE;
                 CREATE INDEX idx_resources_live_tenant_v60
                     ON resources (tenant_id, fhir_version, resource_type)
                     WHERE is_deleted = FALSE;
                 UPDATE pg_index SET indisvalid = FALSE
                     WHERE indexrelid = 'idx_resources_live_tenant_v60'::regclass;",
            )
            .await
            .expect("stage invalid v60 temp index");
        force_schema_version(&client, 59).await.unwrap();
        initialize_schema(&mut client)
            .await
            .expect("recover from invalid v60 temp index");
        assert_eq!(
            live_tenant_count_index_state(&client).await.unwrap(),
            Some(true)
        );
        assert_eq!(
            live_tenant_count_index_v60_state(&client, LIVE_TENANT_COUNT_INDEX_V60_TEMP_NAME)
                .await
                .unwrap(),
            None
        );

        // Recovery 2: crash between DROP old and RENAME temp reuses the temp OID.
        client
            .batch_execute(
                "ALTER INDEX idx_resources_live_tenant RENAME TO idx_resources_live_tenant_v60;",
            )
            .await
            .expect("stage post-drop pre-rename state");
        let temp_oid = index_oid(&client, LIVE_TENANT_COUNT_INDEX_V60_TEMP_NAME).await;
        force_schema_version(&client, 59).await.unwrap();
        initialize_schema(&mut client)
            .await
            .expect("finish rename without rebuilding");
        assert_eq!(
            index_oid(&client, LIVE_TENANT_COUNT_INDEX_NAME).await,
            temp_oid,
            "a valid pre-built temp index must be renamed, not rebuilt"
        );
        assert_eq!(statement_timeout(&client).await, "900ms");
    }

    /// v49 -> v50 builds `idx_search_date_recent_end` (also on a fresh database,
    /// which migrates from v1), restores the session timeout, and is a no-op on
    /// a repeat run.
    #[tokio::test]
    async fn postgres_integration_v49_to_v50_builds_recent_end_index() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let backend = create_database(
            shared_pg().await,
            &format!("hfs_v50_test_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        let mut client = backend.get_client().await.unwrap();
        initialize_schema(&mut client)
            .await
            .expect("fresh database reaches the current schema");
        let expected = DATE_RECENT_END_INDEX.definition;
        let fresh = index_definition(&client, "idx_search_date_recent_end")
            .await
            .expect("a fresh database has the index");
        assert!(fresh.ends_with(expected), "{fresh}");

        client
            .batch_execute("DROP INDEX idx_search_date_recent_end; SET statement_timeout = '777ms'")
            .await
            .unwrap();
        force_schema_version(&client, 49).await.unwrap();
        initialize_schema(&mut client).await.expect("v49 to v50");
        assert_eq!(get_schema_version(&client).await.unwrap(), SCHEMA_VERSION);
        assert_eq!(statement_timeout(&client).await, "777ms");
        let rebuilt = index_definition(&client, "idx_search_date_recent_end")
            .await
            .expect("v50 rebuilds the index");
        assert!(rebuilt.ends_with(expected), "{rebuilt}");

        force_schema_version(&client, 49).await.unwrap();
        initialize_schema(&mut client).await.expect("repeat v50");
        assert_eq!(get_schema_version(&client).await.unwrap(), SCHEMA_VERSION);
    }

    /// v52 -> v53 makes both composite indexes partial on `is_contained = FALSE`
    /// (#1952), on a fresh database and over the v28 shape, and the composite
    /// fast path is index-only against them again.
    #[tokio::test]
    async fn postgres_integration_v52_to_v53_composite_indexes_exclude_contained_rows() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let backend = create_database(
            shared_pg().await,
            &format!("hfs_v53_test_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        let mut client = backend.get_client().await.unwrap();
        initialize_schema(&mut client)
            .await
            .expect("fresh database reaches the current schema");
        for spec in &COMPOSITE_UNCONTAINED_INDEXES {
            let fresh = index_definition(&client, spec.name)
                .await
                .expect("a fresh database has the index");
            assert!(fresh.ends_with(spec.definition), "{fresh}");
        }

        // Put back the v28 shapes, which do not store `is_contained`.
        client
            .batch_execute(
                "DROP INDEX idx_search_composite_token_quantity;
                 CREATE INDEX idx_search_composite_token_quantity ON search_index
                   (tenant_id, resource_type, param_name, value_token_code,
                    last_updated DESC, resource_id ASC)
                   INCLUDE (value_quantity_value, value_token_system)
                   WHERE composite_group IS NOT NULL AND value_quantity_value IS NOT NULL;
                 DROP INDEX idx_search_composite_token_token;
                 CREATE INDEX idx_search_composite_token_token ON search_index
                   (tenant_id, resource_type, param_name, value_token_code,
                    value_token_code_2, last_updated DESC, resource_id ASC)
                   INCLUDE (value_token_system, value_token_system_2)
                   WHERE composite_group IS NOT NULL
                     AND (value_token_code_2 IS NOT NULL OR value_token_system_2 IS NOT NULL);
                 SET statement_timeout = '777ms'",
            )
            .await
            .unwrap();
        force_schema_version(&client, 52).await.unwrap();
        initialize_schema(&mut client).await.expect("v52 to v53");
        assert_eq!(get_schema_version(&client).await.unwrap(), SCHEMA_VERSION);
        assert_eq!(statement_timeout(&client).await, "777ms");
        for spec in &COMPOSITE_UNCONTAINED_INDEXES {
            let rebuilt = index_definition(&client, spec.name)
                .await
                .expect("v53 rebuilds the index");
            assert!(rebuilt.ends_with(spec.definition), "{rebuilt}");
        }

        // The statement `build_composite_condition` feeds the fast path, which
        // filters `is_contained = FALSE`. It must not need the heap for it.
        let explain = |sql: &str| {
            format!(
                "EXPLAIN (FORMAT TEXT) SELECT DISTINCT resource_id, last_updated FROM search_index \
                 WHERE tenant_id = 't' AND resource_type = 'Observation' \
                 AND param_name = 'p' AND is_contained = FALSE \
                 AND composite_group IS NOT NULL AND {sql} \
                 ORDER BY last_updated DESC, resource_id ASC LIMIT 21"
            )
        };
        client
            .batch_execute("SET enable_seqscan = off; SET enable_bitmapscan = off")
            .await
            .unwrap();
        for (index, predicate) in [
            (
                "idx_search_composite_token_quantity",
                "(value_token_code = 'A') AND (value_quantity_value > 5)",
            ),
            (
                "idx_search_composite_token_token",
                "(value_token_code = 'A') AND (value_token_code_2 = 'B')",
            ),
        ] {
            let plan: Vec<String> = client
                .query(&explain(predicate), &[])
                .await
                .unwrap()
                .iter()
                .map(|row| row.get(0))
                .collect();
            let plan = plan.join("\n");
            assert!(
                plan.contains(&format!("Index Only Scan using {index}")),
                "{plan}"
            );
            assert!(!plan.contains("is_contained"), "{plan}");
        }
        client
            .batch_execute("RESET enable_seqscan; RESET enable_bitmapscan")
            .await
            .unwrap();

        force_schema_version(&client, 52).await.unwrap();
        initialize_schema(&mut client).await.expect("repeat v53");
        assert_eq!(get_schema_version(&client).await.unwrap(), SCHEMA_VERSION);
    }

    /// A crashed `CONCURRENTLY` build leaves INVALID indexes under the temporary
    /// and/or final name; the next startup must replace both with a usable one.
    #[tokio::test]
    async fn postgres_integration_v49_to_v50_recovers_from_invalid_index() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let backend = create_database(
            shared_pg().await,
            &format!("hfs_v50_inv_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        let mut client = backend.get_client().await.unwrap();
        initialize_schema(&mut client)
            .await
            .expect("fresh database");
        let spec = &DATE_RECENT_END_INDEX;
        client
            .batch_execute(&format!(
                "DROP INDEX {name};
                 CREATE INDEX {tmp} ON search_index {create};
                 CREATE INDEX {name} ON search_index {create};
                 UPDATE pg_index SET indisvalid = false
                   WHERE indexrelid IN ('{tmp}'::regclass, '{name}'::regclass);",
                name = spec.name,
                tmp = spec.temp_name,
                create = spec.create,
            ))
            .await
            .unwrap();
        assert_eq!(
            date_index_state(&client, spec.temp_name, spec.definition)
                .await
                .unwrap(),
            Some(false)
        );
        force_schema_version(&client, 49).await.unwrap();
        initialize_schema(&mut client)
            .await
            .expect("v50 repairs invalid indexes");
        assert_eq!(get_schema_version(&client).await.unwrap(), SCHEMA_VERSION);
        assert_eq!(
            date_index_state(&client, spec.name, spec.definition)
                .await
                .unwrap(),
            Some(true)
        );
        assert_eq!(
            date_index_state(&client, spec.temp_name, spec.definition)
                .await
                .unwrap(),
            None
        );
    }

    /// `idx_search_date_recent_end` is partial (`WHERE value_date_end IS NOT NULL`).
    /// The writer always sets both date columns, but the table does not enforce
    /// it, so a row missing one bound must come back from every date prefix
    /// exactly as it does without the index: same ids, same order, whether the
    /// planner is steered onto the index or the index is dropped.
    #[tokio::test]
    async fn postgres_integration_v50_date_index_keeps_rows_with_a_missing_bound() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let backend = create_database(
            shared_pg().await,
            &format!("hfs_v50_null_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        let mut client = backend.get_client().await.unwrap();
        initialize_schema(&mut client)
            .await
            .expect("fresh database reaches the current schema");
        assert!(
            index_definition(&client, "idx_search_date_recent_end")
                .await
                .is_some()
        );

        // Case A: both bounds; B: start only; C: end only; D: neither. Each case
        // carries the same ten ranges around the searched day, 2020-06-15.
        let ranges = [
            ("2020-06-10", "2020-06-11"),
            ("2020-06-15", "2020-06-16"),
            ("2020-06-15 06:00", "2020-06-15 07:00"),
            ("2020-06-14", "2020-06-17"),
            ("2020-06-16", "2020-06-17"),
            ("2020-06-20", "2020-06-21"),
            ("2020-06-15", "2020-06-15 12:00"),
            ("2020-06-01", "2020-07-01"),
            ("2020-06-14", "2020-06-15"),
            ("2021-01-01", "2021-01-02"),
        ];
        let mut values = Vec::new();
        for (k, (case, (start, end))) in ["A", "B", "C", "D"]
            .iter()
            .flat_map(|c| ranges.iter().map(move |r| (c, r)))
            .enumerate()
        {
            let start = if matches!(*case, "A" | "B") {
                format!("'{start}+00'")
            } else {
                "NULL".to_string()
            };
            let end = if matches!(*case, "A" | "C") {
                format!("'{end}+00'")
            } else {
                "NULL".to_string()
            };
            // Distinct, interleaved `last_updated` values make the order meaningful.
            let minutes = (k * 7) % 41;
            values.push(format!(
                "('nulltest', 'Encounter', '{case}{n}', 'nulltest-date', {start}, {end}, \
                 timestamptz '2026-01-01+00' + interval '{minutes} minutes')",
                n = k % ranges.len(),
            ));
        }
        client
            .batch_execute(&format!(
                "INSERT INTO search_index
                   (tenant_id, resource_type, resource_id, param_name, value_date, value_date_end, last_updated)
                 VALUES {}",
                values.join(",")
            ))
            .await
            .expect("insert fixture rows");

        // The predicates `date_range_predicate` emits for `date=<prefix>2020-06-15`,
        // with the binds written out: (prefix, SQL, B rows match, C rows match).
        let s = "'2020-06-15T00:00:00Z'";
        let e = "'2020-06-16T00:00:00Z'";
        let contained =
            format!("(value_date >= {s} AND value_date < {e} AND value_date_end <= {e})");
        let cases: Vec<(&str, String, bool, bool)> =
            vec![
            (
                "eq",
                format!("value_date >= {s} AND value_date < {e} AND value_date_end <= {e}"),
                false,
                false,
            ),
            ("ne", format!("(value_date < {s} OR value_date_end > {e})"), true, true),
            ("gt", format!("value_date_end > {e}"), false, true),
            ("lt", format!("value_date < {s}"), true, false),
            ("ge", format!("(value_date_end > {e} OR ({contained}))"), false, true),
            ("le", format!("(value_date < {s} OR ({contained}))"), true, false),
            ("sa", format!("value_date >= {e}"), true, false),
            ("eb", format!("value_date < {s} AND value_date_end <= {s}"), false, false),
            (
                "ap",
                "value_date < '2020-06-17T00:00:00Z' AND value_date_end > '2020-06-14T00:00:00Z'"
                    .to_string(),
                false,
                false,
            ),
        ];

        // "default": index present, planner free. "forced": the other date indexes
        // are gone and scans are steered onto the index. "dropped": the baseline.
        // Each runs inside a transaction that is rolled back.
        let setup = |mode: &str| match mode {
            "default" => "BEGIN".to_string(),
            "forced" => "BEGIN; DROP INDEX idx_search_date; DROP INDEX idx_search_date_recent; \
                         DROP INDEX idx_search_date_end; SET LOCAL enable_seqscan = off; \
                         SET LOCAL enable_bitmapscan = off; SET LOCAL enable_indexscan = on; \
                         SET LOCAL enable_sort = off"
                .to_string(),
            _ => "BEGIN; DROP INDEX idx_search_date_recent_end".to_string(),
        };
        let select = |pred: &str, limit: u32| {
            format!(
                "SELECT DISTINCT resource_id, last_updated FROM search_index
                 WHERE tenant_id = 'nulltest' AND resource_type = 'Encounter'
                   AND param_name = 'nulltest-date' AND {pred}
                 ORDER BY last_updated DESC, resource_id ASC LIMIT {limit}"
            )
        };

        for (prefix, pred, with_b, with_c) in &cases {
            let mut results: Vec<(&str, u32, Vec<String>)> = Vec::new();
            for mode in ["default", "forced", "dropped"] {
                for limit in [5u32, 1000] {
                    client.batch_execute(&setup(mode)).await.unwrap();
                    let rows = client.query(&select(pred, limit), &[]).await;
                    let plan = if mode == "forced" && limit == 1000 {
                        client
                            .query(&format!("EXPLAIN {}", select(pred, limit)), &[])
                            .await
                            .map(|r| {
                                r.iter()
                                    .map(|x| x.get::<_, String>(0))
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            })
                            .ok()
                    } else {
                        None
                    };
                    client.batch_execute("ROLLBACK").await.unwrap();
                    let ids = rows
                        .unwrap_or_else(|e| panic!("{prefix} {mode}: {e}"))
                        .iter()
                        .map(|r| r.get::<_, String>(0))
                        .collect::<Vec<_>>();
                    if let Some(plan) = plan
                        && matches!(*prefix, "gt" | "ge")
                    {
                        assert!(
                            plan.contains("idx_search_date_recent_end"),
                            "{prefix}: the forced plan must really use the index:\n{plan}"
                        );
                    }
                    results.push((mode, limit, ids));
                }
            }
            let of = |mode: &str, limit: u32| {
                results
                    .iter()
                    .find(|(m, l, _)| *m == mode && *l == limit)
                    .map(|(_, _, ids)| ids.clone())
                    .unwrap()
            };
            for limit in [5u32, 1000] {
                let baseline = of("dropped", limit);
                assert_eq!(
                    of("default", limit),
                    baseline,
                    "{prefix} limit {limit}: default"
                );
                assert_eq!(
                    of("forced", limit),
                    baseline,
                    "{prefix} limit {limit}: forced"
                );
            }
            let full = of("dropped", 1000);
            let has = |case: &str| full.iter().any(|id| id.starts_with(case));
            assert!(!has("D"), "{prefix}: rows with no date never match");
            assert_eq!(has("B"), *with_b, "{prefix}: start-only rows in {full:?}");
            assert_eq!(has("C"), *with_c, "{prefix}: end-only rows in {full:?}");
            assert!(has("A"), "{prefix}: the fixture has complete matching rows");
        }
    }

    #[tokio::test]
    async fn postgres_integration_heal_deferred_indexes_without_scope_column() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let backend = create_database(
            shared_pg().await,
            &format!("heal_legacy_no_scope_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        backend.init_schema().await.unwrap();
        assert_eq!(SCHEMA_VERSION, 60);

        // Simulate upgrading after an interrupted bulk index rebuild from a
        // binary that created `search_index_deferred_indexes` without `scope`:
        // drop a real `search_index` value index, record its definition in the
        // legacy 3-column table, and restart `init_schema()`.
        let probe_index = "idx_search_token_code";
        {
            let client = backend.get_client().await.unwrap();
            let def: String = client
                .query_one(
                    "SELECT pg_get_indexdef(c.oid)
                     FROM pg_class c
                     JOIN pg_namespace n ON n.oid = c.relnamespace
                     WHERE n.nspname = current_schema() AND c.relname = $1",
                    &[&probe_index],
                )
                .await
                .unwrap()
                .get(0);
            client
                .batch_execute(&format!(
                    "DROP INDEX {probe_index};
                     DROP TABLE IF EXISTS search_index_deferred_indexes;
                     CREATE TABLE search_index_deferred_indexes (
                         index_name TEXT PRIMARY KEY,
                         definition TEXT NOT NULL,
                         dropped_at TIMESTAMPTZ NOT NULL DEFAULT now()
                     );"
                ))
                .await
                .unwrap();
            client
                .execute(
                    "INSERT INTO search_index_deferred_indexes (index_name, definition)
                     VALUES ($1, $2)",
                    &[&probe_index, &def],
                )
                .await
                .unwrap();
        }

        backend.init_schema().await.unwrap();

        let client = backend.get_client().await.unwrap();
        let rebuilt: bool = client
            .query_one("SELECT to_regclass($1) IS NOT NULL", &[&probe_index])
            .await
            .unwrap()
            .get(0);
        assert!(
            rebuilt,
            "startup heal must rebuild search_index rows recorded in a table lacking `scope`"
        );
        let remaining: i64 = client
            .query_one("SELECT COUNT(*) FROM search_index_deferred_indexes", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(
            remaining, 0,
            "healed row must be deleted from bookkeeping table"
        );
    }

    #[tokio::test]
    async fn postgres_integration_patient_export_index_eager_default_parity() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;

        // 1. Default `eager` startup leaves `schema_version` unchanged, never creates
        //    `search_index_deferred_indexes`, and neither checks nor acquires
        //    the patient-export advisory lock (HFSI, 2) — even when another
        //    session holds that lock exclusively, eager startup builds the
        //    index normally without opening a second heal session.
        let fresh_cfg = patient_export_index_config(
            "patient_export_eager_parity",
            PostgresPatientExportIndexMode::Eager,
        )
        .await;
        let fresh = PostgresBackend::new(fresh_cfg.clone()).await.unwrap();
        let holder_backend = PostgresBackend::new(fresh_cfg).await.unwrap();
        let holder = deadpool_postgres::Object::take(holder_backend.get_client().await.unwrap());
        assert!(
            super::super::bulk_index_rebuild::try_exclusive_patient_export_lock(&holder)
                .await
                .unwrap(),
            "test fixture must hold the patient-export advisory key exclusively"
        );
        assert_eq!(
            fresh.config().patient_export_index,
            PostgresPatientExportIndexMode::Eager
        );
        fresh.init_schema().await.unwrap();
        assert!(
            fresh.has_patient_export_index(),
            "eager startup must ignore the patient-export advisory lock and build the index directly"
        );
        drop(holder);
        let client = fresh.get_client().await.unwrap();
        assert_eq!(get_schema_version(&client).await.unwrap(), SCHEMA_VERSION);
        let table_exists: bool = client
            .query_one(
                "SELECT to_regclass('search_index_deferred_indexes') IS NOT NULL",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert!(
            !table_exists,
            "default eager startup must not create search_index_deferred_indexes"
        );

        // 2. After a failed startup build in `eager` mode, exports must stay on
        //    the cached `false` flag without querying the catalog per batch,
        //    until a restart: what `eager` did before the other modes existed.
        let failed_cfg = patient_export_index_config(
            "patient_export_eager_fail",
            PostgresPatientExportIndexMode::Eager,
        )
        .await;
        let failed = PostgresBackend::new(failed_cfg).await.unwrap();
        {
            let setup = failed.get_client().await.unwrap();
            setup
                .batch_execute("CREATE TABLE idx_resources_patient_refs_v1 (id text)")
                .await
                .unwrap();
        }
        failed.init_schema().await.unwrap();
        assert!(
            !failed.has_patient_export_index(),
            "conflicting relation must cause eager startup build to fail gracefully"
        );

        // Replace the conflicting table with a real valid index behind the
        // backend's back. In `eager` mode, `ensure_patient_export_index_for_export`
        // must NOT query the catalog to discover it until restart.
        {
            let setup = failed.get_client().await.unwrap();
            setup
                .batch_execute(
                    "DROP TABLE idx_resources_patient_refs_v1;
                     CREATE INDEX idx_resources_patient_refs_v1
                     ON resources USING gin (hfs_patient_references_v1(data))
                     WHERE is_deleted = FALSE",
                )
                .await
                .unwrap();
            assert_eq!(
                patient_export_index_state(&setup).await.unwrap(),
                Some(true)
            );
        }
        assert!(
            !failed.ensure_patient_export_index_for_export().await,
            "eager export must trust cached readiness without querying the catalog after a failed startup build"
        );
        assert!(!failed.has_patient_export_index());

        // Restarting (`init_schema`) picks up the valid index.
        failed.init_schema().await.unwrap();
        assert!(failed.has_patient_export_index());
        assert!(failed.ensure_patient_export_index_for_export().await);
    }

    /// The configuration of a fresh database, `{name_prefix}_<uuid>`, with the
    /// patient export index in `mode`. The schema is not initialized: a test
    /// starts each backend it needs from this configuration, the way separate
    /// processes sharing the database would.
    async fn patient_export_index_config(
        name_prefix: &str,
        mode: PostgresPatientExportIndexMode,
    ) -> PostgresConfig {
        let base = create_database(
            shared_pg().await,
            &format!("{name_prefix}_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        let mut config = base.config().clone();
        config.patient_export_index = mode;
        config
    }

    /// The repository's `data` directory, for `PostgresConfig::data_dir`.
    ///
    /// A patient export decides compartment membership with the
    /// specification's SearchParameters; without them Observation matches no
    /// patient and the batch returns before it asks for the index.
    fn spec_data_dir() -> std::path::PathBuf {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data")
    }

    fn full_access_tenant(id: &str) -> crate::tenant::TenantContext {
        crate::tenant::TenantContext::new(
            crate::tenant::TenantId::new(id),
            crate::tenant::TenantPermissions::full_access(),
        )
    }

    /// Stores `Patient/{patient_id}` and one Observation whose subject it is.
    async fn seed_patient_with_observation(
        backend: &PostgresBackend,
        tenant: &crate::tenant::TenantContext,
        patient_id: &str,
        observation_id: &str,
    ) {
        use crate::core::ResourceStorage;
        use helios_fhir::FhirVersion;
        use serde_json::json;

        backend
            .create(
                tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": patient_id}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        backend
            .create(
                tenant,
                "Observation",
                json!({
                    "resourceType": "Observation",
                    "id": observation_id,
                    "status": "final",
                    "code": {"text": "test"},
                    "subject": {"reference": format!("Patient/{patient_id}")}
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }

    /// One batch of a Patient `$export` of the Observations in the compartment
    /// of `patient_id`: the call that asks for the patient export index.
    async fn export_patient_observations(
        backend: &PostgresBackend,
        tenant: &crate::tenant::TenantContext,
        patient_id: &str,
    ) -> crate::core::bulk_export::NdjsonBatch {
        use crate::core::ExportRequest;
        use crate::core::bulk_export::PatientExportProvider;

        backend
            .fetch_patient_compartment_batch(
                tenant,
                &ExportRequest::patient(),
                "Observation",
                &[patient_id.to_string()],
                None,
                100,
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn postgres_integration_patient_export_index_deferred_window_and_heal() {
        use crate::core::SubmitWorkerStorage;

        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let default_backend = create_database(
            shared_pg().await,
            &format!("patient_export_defer_{}", uuid::Uuid::new_v4().simple()),
        )
        .await;
        // Default mode is `eager` (existing behaviour): index built at startup,
        // bulk ingest opens no window and keeps the index maintained.
        assert_eq!(
            default_backend.config().patient_export_index,
            PostgresPatientExportIndexMode::Eager
        );
        default_backend.init_schema().await.unwrap();
        assert!(default_backend.has_patient_export_index());
        let client = default_backend.get_client().await.unwrap();
        assert_eq!(
            patient_export_index_state(&client).await.unwrap(),
            Some(true)
        );
        assert!(!default_backend.begin_bulk_ingest(Some(1000)).await.unwrap());
        assert_eq!(
            patient_export_index_state(&client).await.unwrap(),
            Some(true)
        );

        // Explicit opt-in to `deferred` drops the index for a qualifying ingest
        // and rebuilds it with `CREATE INDEX CONCURRENTLY` when the window closes.
        let mut deferred_cfg = default_backend.config().clone();
        deferred_cfg.patient_export_index = PostgresPatientExportIndexMode::Deferred;
        let first = PostgresBackend::new(deferred_cfg.clone()).await.unwrap();
        first.init_schema().await.unwrap();
        assert!(first.has_patient_export_index());

        // Opening the window drops the index and records its definition.
        assert!(first.begin_bulk_ingest(Some(1000)).await.unwrap());
        assert!(!first.has_patient_export_index());
        assert_eq!(patient_export_index_state(&client).await.unwrap(), None);
        assert!(is_patient_export_index_deferred(&client).await.unwrap());

        // An instance that starts while the window is open must leave the
        // index dropped: it is neither a fault to repair nor a crash to heal.
        let second = PostgresBackend::new(deferred_cfg.clone()).await.unwrap();
        second.init_schema().await.unwrap();
        assert!(!second.has_patient_export_index());
        assert_eq!(patient_export_index_state(&client).await.unwrap(), None);

        // Closing the window rebuilds the index concurrently and marks it ready.
        first.end_bulk_ingest().await.unwrap();
        assert!(first.has_patient_export_index());
        assert_eq!(
            patient_export_index_state(&client).await.unwrap(),
            Some(true)
        );
        assert!(!is_patient_export_index_deferred(&client).await.unwrap());

        // A process that dies inside the window: dropping the backend closes
        // the session that holds the lock, and the next startup heals the index.
        let crashing = PostgresBackend::new(deferred_cfg.clone()).await.unwrap();
        crashing.init_schema().await.unwrap();
        assert!(crashing.begin_bulk_ingest(Some(1000)).await.unwrap());
        assert_eq!(patient_export_index_state(&client).await.unwrap(), None);
        drop(crashing);

        // PostgreSQL releases the lock when it notices the closed connection,
        // which is not at once, and a startup that still finds the lock held
        // skips the heal. Start again until one heals.
        let healer = PostgresBackend::new(deferred_cfg).await.unwrap();
        let mut healed = false;
        for _ in 0..50 {
            healer.init_schema().await.unwrap();
            if patient_export_index_state(&client).await.unwrap() == Some(true)
                && !is_patient_export_index_deferred(&client).await.unwrap()
            {
                healed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            healed,
            "startup heal must rebuild deferred patient export index"
        );
        assert!(healer.has_patient_export_index());
    }

    #[tokio::test]
    async fn postgres_integration_patient_export_index_left_dropped_rebuilds_on_end() {
        use crate::core::SubmitWorkerStorage;

        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let cfg = patient_export_index_config(
            "patient_export_leftdrop",
            PostgresPatientExportIndexMode::Deferred,
        )
        .await;
        let backend = PostgresBackend::new(cfg).await.unwrap();
        backend.init_schema().await.unwrap();
        let client = backend.get_client().await.unwrap();

        // Simulate an interrupted run that dropped the index and left its
        // bookkeeping row behind (no process holds the advisory lock).
        let def: String = client
            .query_one(
                "SELECT pg_get_indexdef('idx_resources_patient_refs_v1'::regclass)",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        client
            .batch_execute(
                "DROP INDEX idx_resources_patient_refs_v1;
                 CREATE TABLE IF NOT EXISTS search_index_deferred_indexes (
                     index_name TEXT PRIMARY KEY,
                     definition TEXT NOT NULL,
                     dropped_at TIMESTAMPTZ NOT NULL DEFAULT now(),
                     scope TEXT NOT NULL DEFAULT 'search_index'
                 );",
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO search_index_deferred_indexes (index_name, definition, scope)
                 VALUES ($1, $2, 'patient_export_index')",
                &[&PATIENT_EXPORT_INDEX_NAME, &def],
            )
            .await
            .unwrap();
        assert_eq!(patient_export_index_state(&client).await.unwrap(), None);

        // `begin_bulk_ingest` takes the `LeftDropped` path: it opens a window
        // even though the index is already absent, so `end_bulk_ingest` rebuilds it.
        assert!(backend.begin_bulk_ingest(Some(1000)).await.unwrap());
        assert!(!backend.has_patient_export_index());
        backend.end_bulk_ingest().await.unwrap();
        assert!(backend.has_patient_export_index());
        assert_eq!(
            patient_export_index_state(&client).await.unwrap(),
            Some(true)
        );
        assert!(!is_patient_export_index_deferred(&client).await.unwrap());
    }

    #[tokio::test]
    async fn postgres_integration_patient_export_index_drop_lock_timeout_keeps_index() {
        use crate::core::SubmitWorkerStorage;

        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let cfg = patient_export_index_config(
            "patient_export_lockto",
            PostgresPatientExportIndexMode::Deferred,
        )
        .await;
        let backend = PostgresBackend::new(cfg)
            .await
            .unwrap()
            .with_patient_export_drop_timing(Duration::from_millis(50), Duration::from_millis(20));
        backend.init_schema().await.unwrap();

        // Hold an `ACCESS SHARE` lock on `resources` in an open transaction
        // (simulating a long-running reader / export / SQL-on-FHIR scan).
        let mut reader = backend.get_client().await.unwrap();
        let reader_tx = reader.transaction().await.unwrap();
        let _ = reader_tx
            .query("SELECT 1 FROM resources LIMIT 1", &[])
            .await
            .unwrap();

        // `begin_bulk_ingest` must hit `lock_timeout`, retry briefly, and then
        // gracefully keep the index active without hanging or leaving a
        // bookkeeping row behind.
        let started = std::time::Instant::now();
        assert!(!backend.begin_bulk_ingest(Some(1000)).await.unwrap());
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "DROP INDEX must bound its wait with lock_timeout instead of hanging"
        );

        let inspect = backend.get_client().await.unwrap();
        assert_eq!(
            patient_export_index_state(&inspect).await.unwrap(),
            Some(true),
            "index must stay intact after lock_timeout"
        );
        assert!(
            !is_patient_export_index_deferred(&inspect).await.unwrap(),
            "rollback must leave no dangling defer record"
        );

        // Once the reader finishes, the next bulk ingest drops and rebuilds cleanly.
        reader_tx.commit().await.unwrap();
        drop(reader);
        assert!(backend.begin_bulk_ingest(Some(1000)).await.unwrap());
        assert_eq!(patient_export_index_state(&inspect).await.unwrap(), None);
        backend.end_bulk_ingest().await.unwrap();
        assert_eq!(
            patient_export_index_state(&inspect).await.unwrap(),
            Some(true)
        );
    }

    #[tokio::test]
    async fn postgres_integration_patient_export_index_bookkeeping_ddl_lock_timeout_and_steady_state()
     {
        use crate::core::SubmitWorkerStorage;

        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let cfg = patient_export_index_config(
            "patient_export_ddl_lockto",
            PostgresPatientExportIndexMode::Deferred,
        )
        .await;
        let backend = PostgresBackend::new(cfg)
            .await
            .unwrap()
            .with_patient_export_drop_timing(Duration::from_millis(50), Duration::from_millis(20));
        backend.init_schema().await.unwrap();

        // Simulate an older `search_index_deferred_indexes` table lacking
        // `scope`, and hold `ACCESS SHARE` on it so the one-time
        // `ALTER TABLE ... ADD COLUMN scope` hits `lock_timeout`.
        {
            let setup = backend.get_client().await.unwrap();
            setup
                .batch_execute(
                    "DROP TABLE IF EXISTS search_index_deferred_indexes;
                     CREATE TABLE search_index_deferred_indexes (
                         index_name TEXT PRIMARY KEY,
                         definition TEXT NOT NULL,
                         dropped_at TIMESTAMPTZ NOT NULL DEFAULT now()
                     );",
                )
                .await
                .unwrap();
        }

        let mut reader = backend.get_client().await.unwrap();
        let reader_tx = reader.transaction().await.unwrap();
        let _ = reader_tx
            .query("SELECT 1 FROM search_index_deferred_indexes LIMIT 1", &[])
            .await
            .unwrap();

        let started = std::time::Instant::now();
        assert!(
            !backend.begin_bulk_ingest(Some(1000)).await.unwrap(),
            "lock_timeout on bookkeeping ALTER TABLE must keep the index active"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "bookkeeping DDL lock wait must be bounded by lock_timeout"
        );
        reader_tx.commit().await.unwrap();
        drop(reader);
        {
            let inspect = backend.get_client().await.unwrap();
            assert_eq!(
                patient_export_index_state(&inspect).await.unwrap(),
                Some(true),
                "index must stay intact after bookkeeping DDL lock_timeout"
            );
        }

        // Once unblocked, the first defer adds `scope` lazily and drops the index.
        assert!(backend.begin_bulk_ingest(Some(1000)).await.unwrap());
        {
            let inspect = backend.get_client().await.unwrap();
            assert_eq!(patient_export_index_state(&inspect).await.unwrap(), None);
        }
        backend.end_bulk_ingest().await.unwrap();
        {
            let inspect = backend.get_client().await.unwrap();
            assert_eq!(
                patient_export_index_state(&inspect).await.unwrap(),
                Some(true)
            );
        }

        // Steady state: now that `scope` exists, a reader holding `ACCESS SHARE`
        // on `search_index_deferred_indexes` must NOT block subsequent runs
        // (no repeated `ALTER TABLE` / `ACCESS EXCLUSIVE` on the bookkeeping table).
        let mut reader2 = backend.get_client().await.unwrap();
        let reader2_tx = reader2.transaction().await.unwrap();
        let _ = reader2_tx
            .query("SELECT 1 FROM search_index_deferred_indexes LIMIT 1", &[])
            .await
            .unwrap();
        assert!(
            backend.begin_bulk_ingest(Some(1000)).await.unwrap(),
            "steady-state defer must not take ACCESS EXCLUSIVE on search_index_deferred_indexes"
        );
        reader2_tx.commit().await.unwrap();
        drop(reader2);
        backend.end_bulk_ingest().await.unwrap();
        {
            let inspect = backend.get_client().await.unwrap();
            assert_eq!(
                patient_export_index_state(&inspect).await.unwrap(),
                Some(true)
            );
        }
    }

    #[tokio::test]
    async fn postgres_integration_patient_export_index_stale_ready_flag_detects_other_process_drop()
    {
        use crate::core::SubmitWorkerStorage;

        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let cfg = patient_export_index_config(
            "patient_export_stale",
            PostgresPatientExportIndexMode::Deferred,
        )
        .await;

        // Process A (exporter) initializes and caches `ready = true`.
        let exporter = PostgresBackend::new(cfg.clone()).await.unwrap();
        exporter.init_schema().await.unwrap();
        assert!(exporter.has_patient_export_index());

        // Process B (bulk worker) opens the defer window and drops the index.
        let worker = PostgresBackend::new(cfg).await.unwrap();
        worker.init_schema().await.unwrap();
        assert!(worker.begin_bulk_ingest(Some(1000)).await.unwrap());

        // Process A must notice the missing index instead of trusting its stale
        // `ready = true` flag (which would run the tenantless candidate CTE).
        assert!(
            !exporter.ensure_patient_export_index_for_export().await,
            "exporter must fall back to tenant-scoped JSON predicate while index is dropped"
        );
        assert!(!exporter.has_patient_export_index());

        // After Process B closes the window and rebuilds, Process A picks it up.
        worker.end_bulk_ingest().await.unwrap();
        assert!(exporter.ensure_patient_export_index_for_export().await);
        assert!(exporter.has_patient_export_index());
    }

    #[tokio::test]
    async fn postgres_integration_patient_export_index_on_demand_builds_on_first_export() {
        use crate::core::SubmitWorkerStorage;

        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let mut cfg = patient_export_index_config(
            "patient_export_ondemand",
            PostgresPatientExportIndexMode::OnDemand,
        )
        .await;
        cfg.data_dir = Some(spec_data_dir());
        let backend = PostgresBackend::new(cfg).await.unwrap();
        backend.init_schema().await.unwrap();

        let client = backend.get_client().await.unwrap();
        assert!(!backend.has_patient_export_index());
        assert_eq!(
            patient_export_index_state(&client).await.unwrap(),
            None,
            "on_demand startup must not create idx_resources_patient_refs_v1"
        );
        // With no index to drop, a bulk ingest opens no window, so its end
        // does not build the index either.
        assert!(!backend.begin_bulk_ingest(Some(1000)).await.unwrap());
        assert_eq!(patient_export_index_state(&client).await.unwrap(), None);

        let tenant = full_access_tenant("ondemand-tenant");
        seed_patient_with_observation(&backend, &tenant, "p-od-1", "obs-od-1").await;

        // The first patient-scoped export builds the index, then returns the
        // compartment through it.
        let batch = export_patient_observations(&backend, &tenant, "p-od-1").await;
        assert_eq!(batch.lines.len(), 1);
        assert!(batch.lines[0].contains("obs-od-1"));
        assert!(backend.has_patient_export_index());
        assert_eq!(
            patient_export_index_state(&client).await.unwrap(),
            Some(true),
            "first Patient export must build idx_resources_patient_refs_v1 on demand"
        );
    }

    #[tokio::test]
    async fn postgres_integration_patient_export_index_on_demand_restart_inside_window() {
        use crate::core::SubmitWorkerStorage;

        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let mut cfg = patient_export_index_config(
            "patient_export_od_restart",
            PostgresPatientExportIndexMode::OnDemand,
        )
        .await;
        cfg.data_dir = Some(spec_data_dir());
        let initial = PostgresBackend::new(cfg.clone()).await.unwrap();
        initial.init_schema().await.unwrap();

        let tenant = full_access_tenant("od-restart-tenant");
        seed_patient_with_observation(&initial, &tenant, "p-r1", "obs-r1").await;

        // Build the index on the first export.
        let batch = export_patient_observations(&initial, &tenant, "p-r1").await;
        assert_eq!(batch.lines.len(), 1);
        let inspect = initial.get_client().await.unwrap();
        assert_eq!(
            patient_export_index_state(&inspect).await.unwrap(),
            Some(true)
        );

        // Simulate a bulk ingest dropping the index and crashing before `end_bulk_ingest`.
        let crashing = PostgresBackend::new(cfg.clone()).await.unwrap();
        crashing.init_schema().await.unwrap();
        assert!(crashing.begin_bulk_ingest(Some(1000)).await.unwrap());
        assert_eq!(patient_export_index_state(&inspect).await.unwrap(), None);
        assert!(is_patient_export_index_deferred(&inspect).await.unwrap());
        drop(crashing);

        // Wait until PostgreSQL closes the crashed backend's session lock and
        // restarted `on_demand` startup clears the orphaned bookkeeping row
        // WITHOUT building the index at startup.
        let restarted = PostgresBackend::new(cfg.clone()).await.unwrap();
        let mut cleared = false;
        for _ in 0..50 {
            restarted.init_schema().await.unwrap();
            if !is_patient_export_index_deferred(&inspect).await.unwrap() {
                cleared = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            cleared,
            "on_demand startup must clear orphaned patient_export_index defer record"
        );
        assert_eq!(
            patient_export_index_state(&inspect).await.unwrap(),
            None,
            "on_demand startup must still avoid building the index eagerly"
        );

        // The next Patient `$export` must now build the index on demand instead
        // of remaining permanently stuck missing.
        let batch2 = export_patient_observations(&restarted, &tenant, "p-r1").await;
        assert_eq!(batch2.lines.len(), 1);
        assert!(restarted.has_patient_export_index());
        assert_eq!(
            patient_export_index_state(&inspect).await.unwrap(),
            Some(true)
        );

        // Also cover the no-restart case: another process crashes inside the
        // window while `restarted` stays running; the next export on `restarted`
        // acquires the exclusive lock, rebuilds the index, and removes the stale row.
        let crashing2 = PostgresBackend::new(cfg).await.unwrap();
        crashing2.init_schema().await.unwrap();
        assert!(crashing2.begin_bulk_ingest(Some(1000)).await.unwrap());
        assert_eq!(patient_export_index_state(&inspect).await.unwrap(), None);
        assert!(is_patient_export_index_deferred(&inspect).await.unwrap());
        drop(crashing2);

        let mut rebuilt = false;
        for _ in 0..50 {
            if restarted.ensure_patient_export_index_for_export().await {
                rebuilt = true;
                break;
            }
            // Wait past the busy cooldown if the crashed session had not yet closed.
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        assert!(
            rebuilt,
            "running on_demand instance must rebuild after another process crashes inside the window"
        );
        assert_eq!(
            patient_export_index_state(&inspect).await.unwrap(),
            Some(true)
        );
        assert!(!is_patient_export_index_deferred(&inspect).await.unwrap());
    }

    #[tokio::test]
    async fn postgres_integration_patient_export_index_on_demand_lock_and_backoff() {
        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let cfg = patient_export_index_config(
            "patient_export_od_lock",
            PostgresPatientExportIndexMode::OnDemand,
        )
        .await;
        let backend = PostgresBackend::new(cfg.clone()).await.unwrap();
        backend.init_schema().await.unwrap();

        // 1. Cross-process build safety: while Process 1 holds the exclusive
        //    patient export index lock with an in-progress (`indisvalid = false`)
        //    index entry, Process 2 must NOT drop or rebuild it.
        let holder = deadpool_postgres::Object::take(backend.get_client().await.unwrap());
        assert!(
            super::super::bulk_index_rebuild::try_exclusive_patient_export_lock(&holder)
                .await
                .unwrap()
        );
        holder
            .batch_execute(
                "CREATE INDEX idx_resources_patient_refs_v1
                 ON resources USING gin (hfs_patient_references_v1(data))
                 WHERE is_deleted = FALSE;
                 UPDATE pg_index SET indisvalid = FALSE
                 WHERE indexrelid = 'idx_resources_patient_refs_v1'::regclass",
            )
            .await
            .unwrap();

        let peer = PostgresBackend::new(cfg.clone()).await.unwrap();
        peer.init_schema().await.unwrap();
        assert!(
            !peer.ensure_patient_export_index_for_export().await,
            "peer must return false (busy) while another process holds the exclusive build lock"
        );
        assert_eq!(
            patient_export_index_state(&holder).await.unwrap(),
            Some(false),
            "peer must NOT drop the in-progress index owned by another process"
        );
        assert_eq!(
            peer.on_demand_backoff_state().await.0,
            0,
            "busy lock must not increment consecutive build failure count"
        );
        // Clean up the simulated invalid index and release the lock.
        holder
            .batch_execute("DROP INDEX idx_resources_patient_refs_v1")
            .await
            .unwrap();
        drop(holder);

        // 2. Repeated failure backoff: a conflicting table forces CREATE INDEX
        //    to fail; the first call increments failure count and sets a retry
        //    backoff window, so an immediate second call skips Postgres and does
        //    not increment consecutive_failures again. Use a generous base
        //    backoff so slow runners cannot cross the window between calls.
        let failing = PostgresBackend::new(cfg)
            .await
            .unwrap()
            .with_on_demand_failure_backoff(Duration::from_secs(60));
        failing.init_schema().await.unwrap();
        let setup = failing.get_client().await.unwrap();
        setup
            .batch_execute("CREATE TABLE idx_resources_patient_refs_v1 (id text)")
            .await
            .unwrap();
        drop(setup);

        assert!(!failing.ensure_patient_export_index_for_export().await);
        assert_eq!(failing.on_demand_backoff_state().await, (1, true));

        assert!(!failing.ensure_patient_export_index_for_export().await);
        assert_eq!(
            failing.on_demand_backoff_state().await,
            (1, true),
            "immediate retry during backoff must be suppressed without re-attempting the build"
        );
    }

    /// #4342: startup creates the checkpoint table on a database that lacks it
    /// without raising the version, and every statement that invalidates a
    /// checkpoint reaches it. The shared contract covers the rest.
    #[tokio::test]
    async fn postgres_integration_reindex_checkpoints_are_created_and_invalidated() {
        use crate::core::bulk_export_worker::WorkerId;
        use crate::core::bulk_submit::SubmissionId;
        use crate::core::bulk_submit_worker::{ManifestLease, SubmitWorkerStorage};
        use crate::core::{PurgableStorage, ResourceStorage};
        use crate::search::ReindexTarget;
        use crate::search::reindex_checkpoint::{
            CheckpointProgress, CheckpointScope, CheckpointWalk, ReindexCheckpoint,
            StreamCheckpoint,
        };
        use crate::tenant::{TenantContext, TenantId, TenantPermissions};

        let _guard = POSTGRES_TEST_LOCK.lock().await;
        let backend = create_database(shared_pg().await, "reindex_checkpoints").await;
        backend.init_schema().await.unwrap();
        {
            let client = backend.get_client().await.unwrap();
            client
                .batch_execute("DROP TABLE search_reindex_checkpoints")
                .await
                .unwrap();
        }
        backend.init_schema().await.unwrap();
        backend.init_schema().await.unwrap();

        let context =
            |id: &str| TenantContext::new(TenantId::new(id), TenantPermissions::full_access());
        let (tenant, other) = (context("cp-a"), context("cp-b"));
        let checkpoint = |run_id: &str| ReindexCheckpoint {
            run_id: run_id.to_string(),
            scope: CheckpointScope::new(
                ["Patient".to_string()],
                Some(Utc::now()),
                ["m-1".to_string()].into(),
                "fp".to_string(),
                vec![vec![1, i64::MAX], vec![]],
            ),
            progress: CheckpointProgress::default(),
        };
        let mut progress = CheckpointProgress::default();
        progress.streams.push(StreamCheckpoint {
            cursor: Some("2026-12-30T00:00:00.123456+00:00|p-1".to_string()),
            processed: 7,
            ..StreamCheckpoint::new("Patient", 0, CheckpointWalk::Whole)
        });

        // Only `begin` creates the row, and only its owner updates or clears it.
        let first = checkpoint("run-1");
        assert!(
            !backend
                .save_reindex_checkpoint(&tenant, "run-1", &progress)
                .await
                .unwrap()
        );
        assert_eq!(
            backend.load_reindex_checkpoint(&tenant).await.unwrap(),
            None
        );
        assert!(
            backend
                .begin_reindex_checkpoint(&tenant, &first, None)
                .await
                .unwrap()
        );
        assert!(
            backend
                .save_reindex_checkpoint(&tenant, "run-1", &progress)
                .await
                .unwrap()
        );
        let stored = ReindexCheckpoint {
            progress: progress.clone(),
            ..first
        };
        assert_eq!(
            backend.load_reindex_checkpoint(&tenant).await.unwrap(),
            Some(stored)
        );
        assert_eq!(backend.load_reindex_checkpoint(&other).await.unwrap(), None);
        backend
            .begin_reindex_checkpoint(&tenant, &checkpoint("run-2"), None)
            .await
            .unwrap();
        assert!(
            !backend
                .save_reindex_checkpoint(&tenant, "run-1", &progress)
                .await
                .unwrap()
        );
        backend
            .clear_reindex_checkpoint(&tenant, "run-1")
            .await
            .unwrap();
        assert!(
            backend
                .load_reindex_checkpoint(&tenant)
                .await
                .unwrap()
                .is_some()
        );

        // Marking a manifest drops the checkpoint only if its scope names it.
        {
            let client = backend.get_client().await.unwrap();
            client
                .batch_execute(
                    "INSERT INTO bulk_submissions (tenant_id, submitter, submission_id, created_at, updated_at)
                     VALUES ('cp-a', 'sub', 'sid', NOW(), NOW());
                     INSERT INTO bulk_manifests (tenant_id, submitter, submission_id, manifest_id, added_at)
                     VALUES ('cp-a', 'sub', 'sid', 'm-1', NOW()), ('cp-a', 'sub', 'sid', 'm-2', NOW());",
                )
                .await
                .unwrap();
        }
        let lease = |manifest_id: &str| ManifestLease {
            tenant: tenant.clone(),
            submission_id: SubmissionId::new("sub", "sid"),
            manifest_id: manifest_id.to_string(),
            worker_id: WorkerId::new("w"),
            lease_expiry: Utc::now(),
            lease_duration: Duration::from_secs(60),
            fencing_token: 1,
            attempt: 1,
        };
        let types = ["Patient".to_string()];
        backend
            .mark_manifest_index_pending(&lease("m-2"), &types)
            .await
            .unwrap();
        assert!(
            backend
                .load_reindex_checkpoint(&tenant)
                .await
                .unwrap()
                .is_some()
        );
        backend
            .mark_manifest_index_pending(&lease("m-1"), &types)
            .await
            .unwrap();
        assert_eq!(
            backend.load_reindex_checkpoint(&tenant).await.unwrap(),
            None
        );
        assert_eq!(
            backend
                .list_manifests_awaiting_reindex(10)
                .await
                .unwrap()
                .len(),
            2
        );

        // `cp-a` still owes a rebuild; `cp-b` owes none.
        for t in [&tenant, &other] {
            backend
                .begin_reindex_checkpoint(t, &checkpoint("run-3"), None)
                .await
                .unwrap();
        }
        assert_eq!(
            backend.clear_orphaned_reindex_checkpoints().await.unwrap(),
            1
        );
        assert_eq!(backend.load_reindex_checkpoint(&other).await.unwrap(), None);
        assert!(
            backend
                .load_reindex_checkpoint(&tenant)
                .await
                .unwrap()
                .is_some()
        );

        // Removing index rows, of any type, drops the tenant's checkpoint only.
        backend
            .begin_reindex_checkpoint(&other, &checkpoint("run-3"), None)
            .await
            .unwrap();
        for step in ["clear", "purge_all", "purge_tenant"] {
            backend
                .begin_reindex_checkpoint(&tenant, &checkpoint("run-4"), None)
                .await
                .unwrap();
            match step {
                "clear" => backend
                    .clear_search_index_for_types(&tenant, Some(&["Observation".to_string()]))
                    .await
                    .unwrap(),
                "purge_all" => backend.purge_all(&tenant, "Observation").await.unwrap(),
                _ => backend.purge_tenant_data("cp-a").await.unwrap(),
            };
            assert_eq!(
                backend.load_reindex_checkpoint(&tenant).await.unwrap(),
                None,
                "{step} kept the checkpoint"
            );
        }
        assert!(
            backend
                .load_reindex_checkpoint(&other)
                .await
                .unwrap()
                .is_some()
        );
    }
}
