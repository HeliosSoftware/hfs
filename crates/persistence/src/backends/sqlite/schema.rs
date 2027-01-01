//! SQLite schema definitions and migrations.

use rusqlite::{Connection, Transaction, TransactionBehavior};
use serde_json::Value;

use crate::core::bulk_submit_legacy::{
    LegacyArtifactMetadata, LegacyFile, LegacyManifest, LegacyPublicationAction,
    classify_legacy_publications,
};
use crate::error::StorageResult;

/// Current schema version.
pub const SCHEMA_VERSION: i32 = 51;

/// The `search_index` value indexes. `idx_search_token`, `idx_search_quantity`
/// and `idx_search_composite_cov` end in (or carry) `resource_key`, so the
/// `rowid IN (SELECT resource_key FROM search_index ...)` membership
/// subqueries are answered from the index alone (v42). `idx_search_token` is
/// keyed code-first (v46: `value_token_code, resource_key, value_token_system,
/// composite_group, is_contained`), so a token search with no system
/// (`code=8302-2`) seeks it, one with a system and a code seeks it by the code
/// and tests the system in the index, and the token half of a token+quantity
/// composite (`code-value-quantity`) is paired from it too. Excludes `idx_search_composite`, which the
/// delete-by-resource path needs at all times, and `idx_search_token_display`,
/// dropped in v29 for write volume (#945): `value_token_display` is populated on
/// most Coding rows but its only reader is the uncommon token `:text` /
/// `:code-text` modifier, which is a `COLLATE NOCASE` scan rather than an index
/// seek — `:text-advanced` uses the FTS table instead. This is the canonical set
/// — a test asserts a fresh schema carries exactly these — and the list the bulk
/// index rebuild drops (a subset, [`BULK_REBUILD_DROPPED_INDEXES`]) and
/// recreates (see [`drop_bulk_rebuild_indexes`] / [`ensure_search_value_indexes`]).
///
/// Keep each entry's SQL byte-for-byte what the migration ladder creates,
/// normalised to one line, so the self-heal on startup and the ladder agree.
pub(crate) const SEARCH_VALUE_INDEXES: [(&str, &str); 22] = [
    (
        "idx_search_string",
        "CREATE INDEX IF NOT EXISTS idx_search_string ON search_index(tenant_id, resource_type, param_name, value_string) WHERE value_string IS NOT NULL",
    ),
    (
        "idx_search_token",
        "CREATE INDEX IF NOT EXISTS idx_search_token ON search_index(tenant_id, resource_type, param_name, value_token_code, resource_key, value_token_system, composite_group, is_contained) WHERE value_token_system IS NOT NULL OR value_token_code IS NOT NULL",
    ),
    (
        "idx_search_date",
        "CREATE INDEX IF NOT EXISTS idx_search_date ON search_index(tenant_id, resource_type, param_name, value_date) WHERE value_date IS NOT NULL",
    ),
    (
        "idx_search_date_end",
        "CREATE INDEX IF NOT EXISTS idx_search_date_end ON search_index(tenant_id, resource_type, param_name, value_date_end, value_date_start, resource_key) WHERE value_date_end IS NOT NULL",
    ),
    (
        "idx_search_date_start",
        "CREATE INDEX IF NOT EXISTS idx_search_date_start ON search_index(tenant_id, resource_type, param_name, value_date_start, value_date_end, resource_key) WHERE value_date_start IS NOT NULL",
    ),
    (
        "idx_search_number",
        "CREATE INDEX IF NOT EXISTS idx_search_number ON search_index(tenant_id, resource_type, param_name, value_number) WHERE value_number IS NOT NULL",
    ),
    (
        "idx_search_quantity",
        "CREATE INDEX IF NOT EXISTS idx_search_quantity ON search_index(tenant_id, resource_type, param_name, value_quantity_value, value_quantity_unit, resource_key) WHERE value_quantity_value IS NOT NULL",
    ),
    (
        "idx_search_reference",
        "CREATE INDEX IF NOT EXISTS idx_search_reference ON search_index(tenant_id, resource_type, param_name, value_reference) WHERE value_reference IS NOT NULL",
    ),
    (
        "idx_search_reference_target",
        "CREATE INDEX IF NOT EXISTS idx_search_reference_target ON search_index(tenant_id, resource_type, param_name, value_reference_target) WHERE value_reference_target IS NOT NULL",
    ),
    (
        "idx_search_uri",
        "CREATE INDEX IF NOT EXISTS idx_search_uri ON search_index(tenant_id, resource_type, param_name, value_uri) WHERE value_uri IS NOT NULL",
    ),
    (
        "idx_search_identifier_type",
        "CREATE INDEX IF NOT EXISTS idx_search_identifier_type ON search_index(tenant_id, resource_type, param_name, value_identifier_type_system, value_identifier_type_code) WHERE value_identifier_type_system IS NOT NULL OR value_identifier_type_code IS NOT NULL",
    ),
    (
        "idx_search_reference_display",
        "CREATE INDEX IF NOT EXISTS idx_search_reference_display ON search_index(tenant_id, resource_type, param_name, value_reference_display) WHERE value_reference_display IS NOT NULL",
    ),
    (
        "idx_search_quantity_canonical",
        "CREATE INDEX IF NOT EXISTS idx_search_quantity_canonical ON search_index(tenant_id, resource_type, param_name, value_quantity_canonical_unit, value_quantity_canonical_value) WHERE value_quantity_canonical_value IS NOT NULL",
    ),
    (
        "idx_search_quantity_high",
        "CREATE INDEX IF NOT EXISTS idx_search_quantity_high ON search_index(tenant_id, resource_type, param_name, value_quantity_high, value_quantity_value, resource_key) WHERE value_quantity_high IS NOT NULL",
    ),
    (
        "idx_search_quantity_canonical_high",
        "CREATE INDEX IF NOT EXISTS idx_search_quantity_canonical_high ON search_index(tenant_id, resource_type, param_name, value_quantity_canonical_unit, value_quantity_canonical_high, value_quantity_canonical_value) WHERE value_quantity_canonical_high IS NOT NULL",
    ),
    (
        "idx_search_quantity_range",
        "CREATE INDEX IF NOT EXISTS idx_search_quantity_range ON search_index(tenant_id, resource_type, param_name, value_quantity_high, value_quantity_value, value_quantity_unit, resource_key) WHERE value_quantity_high > value_quantity_value",
    ),
    (
        "idx_search_quantity_canonical_range",
        "CREATE INDEX IF NOT EXISTS idx_search_quantity_canonical_range ON search_index(tenant_id, resource_type, param_name, value_quantity_canonical_unit, value_quantity_canonical_high, value_quantity_canonical_value, resource_key) WHERE value_quantity_canonical_high > value_quantity_canonical_value",
    ),
    (
        "idx_search_string_folded",
        "CREATE INDEX IF NOT EXISTS idx_search_string_folded ON search_index(tenant_id, resource_type, param_name, value_string_folded) WHERE value_string_folded IS NOT NULL",
    ),
    (
        "idx_search_contained",
        "CREATE INDEX IF NOT EXISTS idx_search_contained ON search_index(tenant_id, contained_type, is_contained, param_name) WHERE is_contained = 1",
    ),
    (
        "idx_search_composite_legacy",
        "CREATE INDEX IF NOT EXISTS idx_search_composite_legacy ON search_index(tenant_id, resource_type, param_name) WHERE is_contained = 0 AND composite_group IS NOT NULL AND composite_slot IS NULL",
    ),
    (
        "idx_search_contained_composite_legacy",
        "CREATE INDEX IF NOT EXISTS idx_search_contained_composite_legacy ON search_index(tenant_id, contained_type, param_name) WHERE is_contained = 1 AND composite_group IS NOT NULL AND composite_slot IS NULL",
    ),
    (
        "idx_search_composite_cov",
        "CREATE INDEX IF NOT EXISTS idx_search_composite_cov ON search_index(tenant_id, resource_type, param_name, resource_key, composite_group, composite_slot, value_token_system, value_token_code, value_quantity_value, value_quantity_unit, value_quantity_system) WHERE composite_group IS NOT NULL AND is_contained = 0",
    ),
];

/// Creates every missing [`SEARCH_VALUE_INDEXES`] entry and returns how many
/// were missing. Runs on every startup: a bulk index rebuild drops these
/// indexes for the duration of the load, and a process that died inside that
/// window would otherwise come back with a `search_index` no search can use.
/// A no-op on a healthy database.
pub(crate) fn ensure_search_value_indexes(conn: &Connection) -> StorageResult<usize> {
    let mut created = 0;
    for (name, sql) in SEARCH_VALUE_INDEXES {
        let existing: Option<String> = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = ?1",
                [name],
                |row| row.get(0),
            )
            .ok();
        match existing {
            None => {
                let started = std::time::Instant::now();
                conn.execute(sql, [])
                    .map_err(|e| migration_err(format!("recreate {name}: {e}")))?;
                tracing::info!(
                    index = name,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "search_index value index built"
                );
                created += 1;
            }
            // The covering indexes (v42) keep their name across shapes, so an
            // older binary after a rollback, or an out-of-band step, can leave
            // the pre-v42 non-covering form behind at v42 forever. Results stay
            // correct but the covering speedup silently vanishes, so compare
            // the shape and rebuild on a mismatch. One query per index when
            // everything matches.
            Some(current)
                if COVERING_SEARCH_INDEXES.contains(&name)
                    && normalise_index_sql(&current) != normalise_index_sql(sql) =>
            {
                let started = std::time::Instant::now();
                conn.execute(&format!("DROP INDEX IF EXISTS {name}"), [])
                    .map_err(|e| migration_err(format!("drop stale {name}: {e}")))?;
                conn.execute(sql, [])
                    .map_err(|e| migration_err(format!("rebuild {name}: {e}")))?;
                tracing::warn!(
                    index = name,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "search_index value index had a stale (non-covering) shape and has been rebuilt"
                );
                created += 1;
            }
            Some(_) => {}
        }
    }
    Ok(created)
}

fn index_exists(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = ?1",
        [name],
        |_| Ok(()),
    )
    .is_ok()
}

/// The [`SEARCH_VALUE_INDEXES`] entries a bulk index rebuild drops for the
/// run (`HFS_BULK_SUBMIT_BULK_INDEX_REBUILD`); the others stay and are
/// maintained row by row while it runs.
///
/// Every `CREATE INDEX` at the end of a bulk run is one full scan of
/// `search_index` plus a sort of the rows its predicate keeps, and the scan
/// costs the same whether the index ends up holding 47 % of the rows or
/// none: measured 8.3 s per index on a 12 M-row table under a 3 GB memory
/// cap, so 15 of them cost more than the page loop they were meant to speed
/// up. The split is by entry share on a Synthea corpus: the seven measured
/// ones hold ~97 % of all value-index entries (`idx_search_token` alone
/// 47 %); `idx_search_date_start` (added after that measurement, v39) holds
/// the same rows as `idx_search_date_end`, so it goes with them. The nine
/// kept ones — `idx_search_number`, `_quantity`, `_quantity_canonical`,
/// `_uri`, `_identifier_type`, `_contained`, the two `_legacy` composite
/// indexes and `_composite_cov` — are a small share between them, so
/// maintaining them inline costs seconds and skipping their rebuild saves
/// nine scans. The two Range-only quantity indexes (`_quantity_range`,
/// `_quantity_canonical_range`, #2602) are kept too: a partial index over
/// the few rows with `high > value` costs one cheap scan to build and nothing
/// to maintain. Startup self-heal ([`ensure_search_value_indexes`]) checks the
/// full list, so a process that dies inside the window is healed whatever
/// subset is missing.
pub(crate) const BULK_REBUILD_DROPPED_INDEXES: [&str; 8] = [
    "idx_search_string",
    "idx_search_token",
    "idx_search_date",
    "idx_search_date_end",
    "idx_search_date_start",
    "idx_search_reference",
    "idx_search_reference_display",
    "idx_search_string_folded",
];

/// The v42 covering indexes whose shape [`ensure_search_value_indexes`] checks.
const COVERING_SEARCH_INDEXES: [&str; 3] = [
    "idx_search_quantity",
    "idx_search_token",
    "idx_search_composite_cov",
];

/// Lower-cases, drops `IF NOT EXISTS` (SQLite stores the statement without it)
/// and collapses whitespace, so a stored definition compares with the canonical
/// one regardless of formatting.
fn normalise_index_sql(sql: &str) -> String {
    sql.to_lowercase()
        .replace("if not exists ", "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Drops every [`SEARCH_VALUE_INDEXES`] entry — the kept ones of a bulk
/// rebuild too. Only the self-heal test wants a bare table; the bulk index
/// rebuild itself uses [`drop_bulk_rebuild_indexes`].
#[cfg(test)]
pub(crate) fn drop_search_value_indexes(conn: &Connection) -> StorageResult<()> {
    for (name, _) in SEARCH_VALUE_INDEXES {
        conn.execute(&format!("DROP INDEX IF EXISTS {name}"), [])
            .map_err(|e| migration_err(format!("drop {name}: {e}")))?;
    }
    Ok(())
}

/// Drops the [`BULK_REBUILD_DROPPED_INDEXES`] and returns how many were
/// there to drop. The bulk index rebuild's first half: with the large value
/// indexes gone, a rebuild's rows land in the table (an append),
/// `idx_search_composite` and the small indexes, and the large ones are
/// then built once, sorted, by [`ensure_search_value_indexes`] — instead of
/// one random b-tree insertion per row per index.
pub(crate) fn drop_bulk_rebuild_indexes(conn: &Connection) -> StorageResult<usize> {
    let mut dropped = 0;
    for name in BULK_REBUILD_DROPPED_INDEXES {
        if index_exists(conn, name) {
            conn.execute(&format!("DROP INDEX IF EXISTS {name}"), [])
                .map_err(|e| migration_err(format!("drop {name}: {e}")))?;
            dropped += 1;
        }
    }
    Ok(dropped)
}

/// Initialize the database schema.
///
/// A database that records a newer `schema_version` than [`SCHEMA_VERSION`] is
/// refused before anything is written: no migration, no
/// `ensure_tenants_table`, and no `ensure_search_value_indexes`, which can drop
/// and rebuild covering indexes a newer build defined differently. The refusal
/// is [`require_supported_schema_version`] (#2365). The recorded version is
/// never lowered either, see [`set_schema_version`].
pub fn initialize_schema(conn: &Connection) -> StorageResult<()> {
    // Read the recorded version; refuse one newer than this build before any
    // step below runs (#2365).
    let current_version = require_supported_schema_version(conn)?;

    if current_version == 0 {
        // 0 means an empty `schema_version` table, i.e. a fresh database
        // (`get_schema_version` errors on every other read failure and on a
        // stored value below 1): create
        // the base schema then run all migrations
        create_schema_v1(conn)?;
        set_schema_version(conn, 1)?;
        // Run migrations from v1 to latest
        migrate_schema(conn, 1, false)?;
    } else if current_version < SCHEMA_VERSION {
        // An existing database: on a large one a step that builds an index
        // over `search_index` runs for minutes before the server listens,
        // so say so (#1961).
        tracing::info!(
            from = current_version,
            to = SCHEMA_VERSION,
            "Migrating the SQLite schema; on a large database this can take minutes"
        );
        let started = std::time::Instant::now();
        migrate_schema(conn, current_version, true)?;
        tracing::info!(
            from = current_version,
            to = SCHEMA_VERSION,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "SQLite schema migrated"
        );
    }

    // Safety net for the tenant registry (schema v14). A pre-release build could
    // stamp a database at the registry's version without creating the `tenants`
    // table (the migration was completed after the version bump), leaving the
    // version-gated migration above unable to re-run. The table's DDL is
    // `IF NOT EXISTS` and idempotent, so ensuring it here every startup
    // self-heals such databases and is a no-op for correctly-migrated ones.
    ensure_tenants_table(conn)?;
    ensure_search_index_dirty_table(conn)?;
    ensure_search_reindex_checkpoints_table(conn)?;
    scrub_finished_manifest_fetch_secrets(conn)?;

    // Self-heal after a bulk index rebuild that never finished (see
    // `ensure_search_value_indexes`). A healthy database creates nothing.
    let recreated = ensure_search_value_indexes(conn)?;
    if recreated > 0 {
        tracing::warn!(
            recreated,
            "search_index value indexes were missing or stale at startup and have been rebuilt"
        );
    }

    Ok(())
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
fn scrub_finished_manifest_fetch_secrets(conn: &Connection) -> StorageResult<()> {
    let scrubbed = conn
        .execute(
            "UPDATE bulk_manifests
             SET file_request_headers = NULL, file_encryption_key = NULL
             WHERE status NOT IN ('pending', 'processing')
               AND (file_request_headers IS NOT NULL OR file_encryption_key IS NOT NULL)",
            [],
        )
        .map_err(|e| migration_err(format!("scrub finished manifest fetch credentials: {e}")))?;
    if scrubbed > 0 {
        tracing::info!(
            manifests = scrubbed,
            "Removed the stored file request headers and file encryption keys of finished $bulk-submit manifests"
        );
    }
    Ok(())
}

/// Idempotently ensures the tenant-registry table exists. Called on every
/// startup as a self-heal (see [`initialize_schema`]); also the body of the
/// v12 -> v13 migration.
fn ensure_tenants_table(conn: &Connection) -> StorageResult<()> {
    conn.execute(
        "CREATE TABLE IF NOT EXISTS tenants (
            id TEXT PRIMARY KEY,
            display_name TEXT,
            created_at TEXT NOT NULL DEFAULT (datetime('now'))
        )",
        [],
    )
    .map_err(|e| migration_err(format!("ensure tenants table: {e}")))?;
    Ok(())
}

/// Idempotently ensures the table that holds how far each tenant's automatic
/// search-index rebuild got (#4342): one row per tenant, `scope` and `progress`
/// as JSON (see [`crate::search::reindex_checkpoint`]).
///
/// Ensured on every startup instead of by a migration: the rows only save work,
/// so they do not justify a `SCHEMA_VERSION` bump, which would stop an earlier
/// build from opening the database.
fn ensure_search_reindex_checkpoints_table(conn: &Connection) -> StorageResult<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS search_reindex_checkpoints (
             tenant_id TEXT PRIMARY KEY,
             run_id TEXT NOT NULL,
             scope TEXT NOT NULL,
             progress TEXT NOT NULL
         );",
    )
    .map_err(|e| migration_err(format!("ensure search_reindex_checkpoints table: {e}")))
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
/// nothing recorded it. So the statement that creates the table also writes
/// one `'*'` marker for every tenant that already has resources, in the same
/// savepoint: those tenants read as incomplete until a clean tenant-wide
/// `$reindex` clears the marker. A new database has no resources and gets no
/// marker.
fn ensure_search_index_dirty_table(conn: &Connection) -> StorageResult<()> {
    if !search_index_dirty_table_exists(conn)? {
        match create_and_seed_search_index_dirty_table(conn)? {
            None | Some(0) => {}
            Some(seeded) => tracing::warn!(
                tenants = seeded,
                "search_index_dirty was created on a database that already holds resources; \
                 every existing tenant is marked as possibly incompletely indexed, so \
                 SQL-on-FHIR runs scan instead of using the search index until a full \
                 $reindex of the tenant completes without errors"
            ),
        }
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_search_index_dirty_lookup
            ON search_index_dirty (tenant_id, resource_type);",
    )
    .map_err(|e| migration_err(format!("ensure search_index_dirty index: {e}")))?;
    Ok(())
}

fn search_index_dirty_table_exists(conn: &Connection) -> StorageResult<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master
                        WHERE type = 'table' AND name = 'search_index_dirty')",
        [],
        |row| row.get(0),
    )
    .map_err(|e| migration_err(format!("look up search_index_dirty table: {e}")))
}

/// Creates `search_index_dirty` and writes the markers of the existing
/// tenants, and returns how many it wrote.
///
/// `None` when the table is there after all: another process opening the same
/// file created it between the caller's look-up and this statement. The table
/// and its markers are written in one transaction, so whoever creates the
/// table is the only one to write them, and the loser has nothing to add.
fn create_and_seed_search_index_dirty_table(conn: &Connection) -> StorageResult<Option<usize>> {
    // A savepoint, not BEGIN: it also works inside a caller's transaction.
    conn.execute_batch("SAVEPOINT ensure_search_index_dirty")
        .map_err(|e| migration_err(format!("begin search_index_dirty table: {e}")))?;
    // Not `IF NOT EXISTS`: the markers must be written by the statement
    // sequence that creates the table, and by no other.
    let created = conn
        .execute_batch(
            "CREATE TABLE search_index_dirty (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                tenant_id TEXT NOT NULL,
                resource_type TEXT NOT NULL,
                min_affected_at TEXT
            );",
        )
        .and_then(|()| conn.execute(SEED_SEARCH_INDEX_DIRTY_SQL, []))
        .and_then(|seeded| {
            conn.execute_batch("RELEASE ensure_search_index_dirty")
                .map(|()| seeded)
        });
    match created {
        Ok(seeded) => Ok(Some(seeded)),
        Err(e) => {
            let _ = conn.execute_batch(
                "ROLLBACK TO ensure_search_index_dirty; RELEASE ensure_search_index_dirty;",
            );
            if search_index_dirty_table_exists(conn)? {
                return Ok(None);
            }
            Err(migration_err(format!(
                "create and seed search_index_dirty table: {e}"
            )))
        }
    }
}

/// Writes one `'*'` (whole tenant, no lower time bound) marker into
/// `search_index_dirty` for every tenant that has a row in `resources`.
///
/// The tenants are read with one primary-key probe each (the key starts with
/// `tenant_id`), not with a scan of the table, so the cost follows the number
/// of tenants and not the number of resources.
const SEED_SEARCH_INDEX_DIRTY_SQL: &str = "WITH RECURSIVE existing(tenant_id) AS (
        SELECT min(tenant_id) FROM resources
        UNION ALL
        SELECT (SELECT min(r.tenant_id) FROM resources r WHERE r.tenant_id > existing.tenant_id)
        FROM existing
        WHERE existing.tenant_id IS NOT NULL
    )
    INSERT INTO search_index_dirty (tenant_id, resource_type, min_affected_at)
    SELECT tenant_id, '*', NULL FROM existing WHERE tenant_id IS NOT NULL";

/// Get the current schema version.
///
/// Returns 0 only when `schema_version` holds no row, which is a fresh
/// database. Every other failure is an error: `SQLITE_BUSY`/`SQLITE_LOCKED`,
/// an I/O error, a stored value that does not read as an `i32` (TEXT, NULL,
/// REAL, or out of range), or a stored value below 1. Nothing writes a value
/// below 1 (the first stamp is 1, see [`initialize_schema`]), and 0 would send
/// an existing database down the fresh-schema path just as a failed read
/// would. A transient or corrupt read must never do that (#2366).
///
/// Any stored integer from 1 up, including one above [`SCHEMA_VERSION`], is
/// returned as is; [`require_supported_schema_version`] refuses one above
/// [`SCHEMA_VERSION`] (#2365).
///
/// The table normally holds one row, but the old DELETE + INSERT write could
/// leave several after interleaved starts. The read is then the highest row
/// (`ORDER BY version DESC`), so a newer value is never hidden behind a lower
/// row in rowid order. SQLite sorts TEXT above INTEGER, so a TEXT row is the one
/// picked and still errors; NULL sorts lowest.
fn get_schema_version(conn: &Connection) -> StorageResult<i32> {
    // Create version table if it doesn't exist
    conn.execute(
        "CREATE TABLE IF NOT EXISTS schema_version (
            version INTEGER NOT NULL
        )",
        [],
    )
    .map_err(|e| {
        crate::error::StorageError::Backend(crate::error::BackendError::Internal {
            backend_name: "sqlite".to_string(),
            message: format!("Failed to create schema_version table: {e}"),
            source: Some(Box::new(e)),
        })
    })?;

    // The highest row, not an arbitrary one: the newer-schema refusal relies on
    // it when a legacy table holds more than one row (#2365).
    match conn.query_row(
        "SELECT version FROM schema_version ORDER BY version DESC LIMIT 1",
        [],
        |row| row.get::<_, i32>(0),
    ) {
        // A stored 0 or negative value is not a fresh database either.
        Ok(version) if version < 1 => Err(crate::error::StorageError::Backend(
            crate::error::BackendError::Internal {
                backend_name: "sqlite".to_string(),
                message: format!(
                    "schema_version holds {version}, which is below 1; refusing to initialize: \
                     an existing database must not be treated as new. Check the database file \
                     and its schema_version table."
                ),
                source: None,
            },
        )),
        Ok(version) => Ok(version),
        // An empty table is a fresh database; nothing else may read as 0.
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(0),
        Err(e) => Err(crate::error::StorageError::Backend(
            crate::error::BackendError::Internal {
                backend_name: "sqlite".to_string(),
                message: format!(
                    "Failed to read schema_version ({e}); refusing to initialize: an existing \
                     database must not be treated as new. Check the database file and its \
                     schema_version table."
                ),
                source: Some(Box::new(e)),
            },
        )),
    }
}

/// Read the recorded schema version, failing before anything is written when it
/// is newer than [`SCHEMA_VERSION`] (#2365).
///
/// An older build must neither re-stamp nor reshape a database that a newer
/// HFS has upgraded. Otherwise returns the recorded version (0 for a fresh
/// database, see [`get_schema_version`]).
fn require_supported_schema_version(conn: &Connection) -> StorageResult<i32> {
    let recorded = get_schema_version(conn)?;
    if recorded > SCHEMA_VERSION {
        return Err(newer_schema_error(
            &database_name(conn),
            recorded,
            SCHEMA_VERSION,
        ));
    }
    Ok(recorded)
}

/// The startup error for a database whose recorded schema version is above
/// `build`, the version this build supports.
///
/// `Internal`, like every other schema-init failure, and worded as on MongoDB
/// (#2352) and PostgreSQL (#2367).
fn newer_schema_error(
    database_name: &str,
    recorded: i32,
    build: i32,
) -> crate::error::StorageError {
    crate::error::StorageError::Backend(crate::error::BackendError::Internal {
        backend_name: "sqlite".to_string(),
        message: format!(
            "SQLite database '{database_name}' has schema_version {recorded}, newer than the \
             {build} this HFS build supports: the database was written by a newer HFS. The \
             schema was not changed; run an HFS release that supports schema version \
             {recorded} or later."
        ),
        source: None,
    })
}

/// The main database's file path for messages, or `:memory:` for an in-memory
/// or temporary database (rusqlite returns `Some("")` for those).
fn database_name(conn: &Connection) -> String {
    match conn.path() {
        Some(path) if !path.is_empty() => path.to_string(),
        _ => ":memory:".to_string(),
    }
}

/// Record `version` without ever lowering the stored value or leaving the table
/// empty (#2365).
///
/// Two statements, each of which leaves a row in place, so a crash between them
/// cannot make the next start read the database as new (the old DELETE +
/// INSERT pair could):
///
/// 1. raise every stored row below `version`; an equal or higher stored value
///    is left alone, so a lower write (an older build, or the slower of two
///    concurrent starts) is a no-op;
/// 2. insert `version` only into an empty table, the first stamp of a fresh
///    database.
///
/// Neither adds a row to a non-empty table. A fresh table ends with one row; a
/// legacy table that holds several (see [`get_schema_version`]) keeps all of
/// them, each raised to at least `version`.
/// Plain statements (no BEGIN or SAVEPOINT), so they also work inside a
/// caller's transaction.
fn set_schema_version(conn: &Connection, version: i32) -> StorageResult<()> {
    conn.execute(
        "UPDATE schema_version SET version = ?1 WHERE version < ?1",
        [version],
    )
    .map_err(|e| {
        crate::error::StorageError::Backend(crate::error::BackendError::Internal {
            backend_name: "sqlite".to_string(),
            message: format!("Failed to raise schema_version: {e}"),
            source: Some(Box::new(e)),
        })
    })?;

    conn.execute(
        "INSERT INTO schema_version (version) \
         SELECT ?1 WHERE NOT EXISTS (SELECT 1 FROM schema_version)",
        [version],
    )
    .map_err(|e| {
        crate::error::StorageError::Backend(crate::error::BackendError::Internal {
            backend_name: "sqlite".to_string(),
            message: format!("Failed to set schema_version: {e}"),
            source: Some(Box::new(e)),
        })
    })?;

    Ok(())
}

/// Create the initial schema (version 1).
fn create_schema_v1(conn: &Connection) -> StorageResult<()> {
    // Main resources table
    conn.execute(
        "CREATE TABLE IF NOT EXISTS resources (
            tenant_id TEXT NOT NULL,
            resource_type TEXT NOT NULL,
            id TEXT NOT NULL,
            version_id TEXT NOT NULL,
            data BLOB NOT NULL,
            last_updated TEXT NOT NULL,
            is_deleted INTEGER NOT NULL DEFAULT 0,
            deleted_at TEXT,
            PRIMARY KEY (tenant_id, resource_type, id)
        )",
        [],
    )
    .map_err(|e| {
        crate::error::StorageError::Backend(crate::error::BackendError::Internal {
            backend_name: "sqlite".to_string(),
            message: format!("Failed to create resources table: {}", e),
            source: None,
        })
    })?;

    // Resource history table
    conn.execute(
        "CREATE TABLE IF NOT EXISTS resource_history (
            tenant_id TEXT NOT NULL,
            resource_type TEXT NOT NULL,
            id TEXT NOT NULL,
            version_id TEXT NOT NULL,
            data BLOB NOT NULL,
            last_updated TEXT NOT NULL,
            is_deleted INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (tenant_id, resource_type, id, version_id)
        )",
        [],
    )
    .map_err(|e| {
        crate::error::StorageError::Backend(crate::error::BackendError::Internal {
            backend_name: "sqlite".to_string(),
            message: format!("Failed to create resource_history table: {}", e),
            source: None,
        })
    })?;

    // Search index table for extracted values
    conn.execute(
        "CREATE TABLE IF NOT EXISTS search_index (
            tenant_id TEXT NOT NULL,
            resource_type TEXT NOT NULL,
            resource_id TEXT NOT NULL,
            param_name TEXT NOT NULL,
            param_url TEXT,
            value_string TEXT,
            value_token_system TEXT,
            value_token_code TEXT,
            value_token_display TEXT,
            value_date TEXT,
            value_date_precision TEXT,
            value_number REAL,
            value_quantity_value REAL,
            value_quantity_unit TEXT,
            value_quantity_system TEXT,
            value_reference TEXT,
            value_uri TEXT,
            composite_group INTEGER,
            value_identifier_type_system TEXT,
            value_identifier_type_code TEXT,
            value_reference_display TEXT,
            FOREIGN KEY (tenant_id, resource_type, resource_id)
                REFERENCES resources(tenant_id, resource_type, id) ON DELETE CASCADE
        )",
        [],
    )
    .map_err(|e| {
        crate::error::StorageError::Backend(crate::error::BackendError::Internal {
            backend_name: "sqlite".to_string(),
            message: format!("Failed to create search_index table: {}", e),
            source: None,
        })
    })?;

    // Create indexes for efficient queries
    create_indexes(conn)?;

    // Create FTS5 table for full-text search (if available)
    create_fts_table(conn)?;

    Ok(())
}

/// Create indexes for efficient queries.
fn create_indexes(conn: &Connection) -> StorageResult<()> {
    let indexes = [
        // Resources table indexes
        "CREATE INDEX IF NOT EXISTS idx_resources_updated ON resources(tenant_id, last_updated)",
        "CREATE INDEX IF NOT EXISTS idx_resources_reindex ON resources(tenant_id, resource_type, last_updated, id)",
        // Covering index for the live-resource counts the dashboard runs
        // (schema v24, #959). The column order is load-bearing: `tenant_id`
        // and `is_deleted` are both equality-matched, so they form the probed
        // prefix, and `resource_type` then arrives already sorted *within*
        // that prefix — the `GROUP BY` needs no sort step and every column the
        // query mentions lives in the index, so the table is never touched.
        // A `(tenant_id, resource_type)` index (the former `idx_resources_type`,
        // dropped in v45) cannot serve these: it lacks `is_deleted`, so
        // SQLite can walk it for the tenant but must then fetch each matching
        // row from the table just to test `is_deleted = 0` — millions of row
        // visits on a large corpus.
        "CREATE INDEX IF NOT EXISTS idx_resources_live_type ON resources(tenant_id, is_deleted, resource_type)",
        // History table indexes
        "CREATE INDEX IF NOT EXISTS idx_history_updated ON resource_history(tenant_id, last_updated)",
        // Search index indexes
        "CREATE INDEX IF NOT EXISTS idx_search_string ON search_index(tenant_id, resource_type, param_name, value_string) WHERE value_string IS NOT NULL",
        "CREATE INDEX IF NOT EXISTS idx_search_token ON search_index(tenant_id, resource_type, param_name, value_token_system, value_token_code) WHERE value_token_system IS NOT NULL OR value_token_code IS NOT NULL",
        "CREATE INDEX IF NOT EXISTS idx_search_date ON search_index(tenant_id, resource_type, param_name, value_date) WHERE value_date IS NOT NULL",
        "CREATE INDEX IF NOT EXISTS idx_search_number ON search_index(tenant_id, resource_type, param_name, value_number) WHERE value_number IS NOT NULL",
        "CREATE INDEX IF NOT EXISTS idx_search_quantity ON search_index(tenant_id, resource_type, param_name, value_quantity_value, value_quantity_unit) WHERE value_quantity_value IS NOT NULL",
        "CREATE INDEX IF NOT EXISTS idx_search_reference ON search_index(tenant_id, resource_type, param_name, value_reference) WHERE value_reference IS NOT NULL",
        "CREATE INDEX IF NOT EXISTS idx_search_uri ON search_index(tenant_id, resource_type, param_name, value_uri) WHERE value_uri IS NOT NULL",
        // Index for composite parameter matching, and for every lookup keyed
        // by the owning resource. `idx_search_resource` used to sit alongside
        // it on `(tenant_id, resource_type, resource_id)` — a strict leftmost
        // prefix of this one, so it served no query this index cannot, while
        // every single index row paid a second full b-tree insertion for it
        // (schema v21).
        "CREATE INDEX IF NOT EXISTS idx_search_composite ON search_index(tenant_id, resource_type, resource_id, param_name, composite_group)",
        // Index for :text modifier searches (token display text)
        "CREATE INDEX IF NOT EXISTS idx_search_token_display ON search_index(tenant_id, resource_type, param_name, value_token_display) WHERE value_token_display IS NOT NULL",
        // Index for :of-type modifier searches (identifier type)
        "CREATE INDEX IF NOT EXISTS idx_search_identifier_type ON search_index(tenant_id, resource_type, param_name, value_identifier_type_system, value_identifier_type_code) WHERE value_identifier_type_system IS NOT NULL OR value_identifier_type_code IS NOT NULL",
    ];

    for index_sql in &indexes {
        conn.execute(index_sql, []).map_err(|e| {
            crate::error::StorageError::Backend(crate::error::BackendError::Internal {
                backend_name: "sqlite".to_string(),
                message: format!("Failed to create index: {}", e),
                source: None,
            })
        })?;
    }

    Ok(())
}

/// Create FTS5 virtual table for full-text search.
///
/// This is optional - if FTS5 is not available, the function succeeds silently.
fn create_fts_table(conn: &Connection) -> StorageResult<()> {
    // Check if FTS5 is available
    let fts5_available: i32 = conn
        .query_row(
            "SELECT sqlite_compileoption_used('ENABLE_FTS5')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);

    if fts5_available == 0 {
        // FTS5 not available - skip silently
        return Ok(());
    }

    // Create the FTS5 virtual table for full-text search
    conn.execute(
        "CREATE VIRTUAL TABLE IF NOT EXISTS resource_fts USING fts5(
            resource_id UNINDEXED,
            resource_type UNINDEXED,
            tenant_id UNINDEXED,
            narrative_text,
            full_content,
            tokenize='porter unicode61 remove_diacritics 1'
        )",
        [],
    )
    .map_err(|e| {
        crate::error::StorageError::Backend(crate::error::BackendError::Internal {
            backend_name: "sqlite".to_string(),
            message: format!("Failed to create resource_fts table: {}", e),
            source: None,
        })
    })?;

    Ok(())
}

/// Run schema migrations from current version to latest.
fn migrate_schema(conn: &Connection, from_version: i32, log_steps: bool) -> StorageResult<()> {
    let mut version = from_version;

    while version < SCHEMA_VERSION {
        let step_started = std::time::Instant::now();
        match version {
            1 => migrate_v1_to_v2(conn)?,
            2 => migrate_v2_to_v3(conn)?,
            3 => migrate_v3_to_v4(conn)?,
            4 => migrate_v4_to_v5(conn)?,
            5 => migrate_v5_to_v6(conn)?,
            6 => migrate_v6_to_v7(conn)?,
            7 => migrate_v7_to_v8(conn)?,
            8 => migrate_v8_to_v9(conn)?,
            9 => migrate_v9_to_v10(conn)?,
            10 => migrate_v10_to_v11(conn)?,
            11 => migrate_v11_to_v12(conn)?,
            12 => migrate_v12_to_v13(conn)?,
            13 => migrate_v13_to_v14(conn)?,
            14 => migrate_v14_to_v15(conn)?,
            15 => migrate_v15_to_v16(conn)?,
            16 => migrate_v16_to_v17(conn)?,
            17 => migrate_v17_to_v18(conn)?,
            18 => migrate_v18_to_v19(conn)?,
            19 => migrate_v19_to_v20(conn)?,
            20 => migrate_v20_to_v21(conn)?,
            21 => migrate_v21_to_v22(conn)?,
            22 => migrate_v22_to_v23(conn)?,
            23 => migrate_v23_to_v24(conn)?,
            24 => migrate_v24_to_v25(conn)?,
            25 => migrate_v25_to_v26(conn)?,
            26 => migrate_v26_to_v27(conn)?,
            27 => migrate_v27_to_v28(conn)?,
            28 => migrate_v28_to_v29(conn)?,
            29 => migrate_v29_to_v30(conn)?,
            30 => migrate_v30_to_v31(conn)?,
            31 => migrate_v31_to_v32(conn)?,
            32 => migrate_v32_to_v33(conn)?,
            33 => migrate_v33_to_v34(conn)?,
            34 => migrate_v34_to_v35(conn)?,
            35 => migrate_v35_to_v36(conn)?,
            36 => migrate_v36_to_v37(conn)?,
            37 => migrate_v37_to_v38(conn)?,
            38 => migrate_v38_to_v39(conn)?,
            39 => migrate_v39_to_v40(conn)?,
            40 => migrate_v40_to_v41(conn)?,
            41 => migrate_v41_to_v42(conn)?,
            42 => migrate_v42_to_v43(conn)?,
            43 => migrate_v43_to_v44(conn)?,
            44 => migrate_v44_to_v45(conn)?,
            45 => migrate_v45_to_v46(conn)?,
            46 => migrate_v46_to_v47(conn)?,
            47 => migrate_v47_to_v48(conn)?,
            48 => migrate_v48_to_v49(conn)?,
            49 => migrate_v49_to_v50(conn)?,
            50 => migrate_v50_to_v51(conn)?,
            _ => {
                return Err(crate::error::StorageError::Backend(
                    crate::error::BackendError::Internal {
                        backend_name: "sqlite".to_string(),
                        message: format!("Unknown schema version: {}", version),
                        source: None,
                    },
                ));
            }
        }
        version += 1;
        set_schema_version(conn, version)?;
        if log_steps {
            tracing::info!(
                to = version,
                elapsed_ms = step_started.elapsed().as_millis() as u64,
                "SQLite schema migration step applied"
            );
        }
    }

    Ok(())
}

/// Migrate from schema version 1 to version 2.
///
/// This migration adds new columns to the search_index table:
/// - param_url: Canonical URL for the search parameter
/// - value_date_precision: Precision tracking for date values
/// - value_quantity_system: System URI for quantity units
/// - composite_group: Group ID for composite parameter components
fn migrate_v1_to_v2(conn: &Connection) -> StorageResult<()> {
    let migrations = [
        // Add new columns to search_index table
        "ALTER TABLE search_index ADD COLUMN param_url TEXT",
        "ALTER TABLE search_index ADD COLUMN value_date_precision TEXT",
        "ALTER TABLE search_index ADD COLUMN value_quantity_system TEXT",
        "ALTER TABLE search_index ADD COLUMN composite_group INTEGER",
    ];

    for sql in &migrations {
        // Ignore errors for column already exists (idempotent migration)
        let _ = conn.execute(sql, []);
    }

    // Create new indexes
    let indexes = [
        "CREATE INDEX IF NOT EXISTS idx_search_quantity ON search_index(tenant_id, resource_type, param_name, value_quantity_value, value_quantity_unit)",
        "CREATE INDEX IF NOT EXISTS idx_search_composite ON search_index(tenant_id, resource_type, resource_id, param_name, composite_group)",
        "CREATE INDEX IF NOT EXISTS idx_search_resource ON search_index(tenant_id, resource_type, resource_id)",
    ];

    for index_sql in &indexes {
        conn.execute(index_sql, []).map_err(|e| {
            crate::error::StorageError::Backend(crate::error::BackendError::Internal {
                backend_name: "sqlite".to_string(),
                message: format!("Failed to create index in migration: {}", e),
                source: None,
            })
        })?;
    }

    Ok(())
}

/// Migrate from schema version 2 to version 3.
///
/// This migration adds FTS5 full-text search support for _text and _content searches:
/// - resource_fts: FTS5 virtual table for full-text search
/// - Stores narrative text (for _text) and full content (for _content)
fn migrate_v2_to_v3(conn: &Connection) -> StorageResult<()> {
    // Check if FTS5 is available
    let fts5_available: i32 = conn
        .query_row(
            "SELECT sqlite_compileoption_used('ENABLE_FTS5')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);

    if fts5_available == 0 {
        // FTS5 not available - log warning but don't fail
        // _text and _content searches will be unsupported
        tracing::warn!("FTS5 not available - full-text search features will be disabled");
        return Ok(());
    }

    // Create the FTS5 virtual table for full-text search.
    //
    // NOTE: this is a plain fts5 table, NOT external-content mode — there is no
    // `content=` clause. It therefore keeps a full second copy of every
    // resource's narrative and serialized body in its `resource_fts_content`
    // shadow table. That matters when reasoning about where purged PHI lives:
    // deleting the `resources` row does not reach this copy (see issue #386).
    conn.execute(
        "CREATE VIRTUAL TABLE IF NOT EXISTS resource_fts USING fts5(
            resource_id UNINDEXED,
            resource_type UNINDEXED,
            tenant_id UNINDEXED,
            narrative_text,
            full_content,
            tokenize='porter unicode61 remove_diacritics 1'
        )",
        [],
    )
    .map_err(|e| {
        crate::error::StorageError::Backend(crate::error::BackendError::Internal {
            backend_name: "sqlite".to_string(),
            message: format!("Failed to create resource_fts table: {}", e),
            source: None,
        })
    })?;

    Ok(())
}

/// Migrate from schema version 3 to version 4.
///
/// This migration adds columns for enhanced token search:
/// - value_token_display: Display text for Coding.display and CodeableConcept.text (:text modifier)
/// - value_identifier_type_system: System URI for Identifier.type.coding (:of-type modifier)
/// - value_identifier_type_code: Code for Identifier.type.coding (:of-type modifier)
fn migrate_v3_to_v4(conn: &Connection) -> StorageResult<()> {
    let migrations = [
        // Add columns for :text modifier support (token display text)
        "ALTER TABLE search_index ADD COLUMN value_token_display TEXT",
        // Add columns for :of-type modifier support (identifier type)
        "ALTER TABLE search_index ADD COLUMN value_identifier_type_system TEXT",
        "ALTER TABLE search_index ADD COLUMN value_identifier_type_code TEXT",
    ];

    for sql in &migrations {
        // Ignore errors for column already exists (idempotent migration)
        let _ = conn.execute(sql, []);
    }

    // Create indexes for efficient searching
    let indexes = [
        // Index for :text modifier searches
        "CREATE INDEX IF NOT EXISTS idx_search_token_display ON search_index(tenant_id, resource_type, param_name, value_token_display)",
        // Index for :of-type modifier searches
        "CREATE INDEX IF NOT EXISTS idx_search_identifier_type ON search_index(tenant_id, resource_type, param_name, value_identifier_type_system, value_identifier_type_code)",
    ];

    for index_sql in &indexes {
        conn.execute(index_sql, []).map_err(|e| {
            crate::error::StorageError::Backend(crate::error::BackendError::Internal {
                backend_name: "sqlite".to_string(),
                message: format!("Failed to create index in migration: {}", e),
                source: None,
            })
        })?;
    }

    Ok(())
}

/// Migrate from schema version 4 to version 5.
///
/// This migration updates FTS5 triggers to also index token display text
/// (value_token_display), enabling the :text-advanced modifier to search
/// on Coding.display and CodeableConcept.text fields.
fn migrate_v4_to_v5(conn: &Connection) -> StorageResult<()> {
    // Check if FTS5 is available
    let fts5_available: i32 = conn
        .query_row(
            "SELECT sqlite_compileoption_used('ENABLE_FTS5')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);

    if fts5_available == 0 {
        // FTS5 not available - skip
        tracing::warn!("FTS5 not available - :text-advanced modifier will not work");
        return Ok(());
    }

    // Check if search_index_fts table exists
    let fts_exists: i32 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='search_index_fts'",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);

    if fts_exists == 0 {
        // FTS table doesn't exist - create it with updated schema
        conn.execute(
            r#"
            CREATE VIRTUAL TABLE IF NOT EXISTS search_index_fts USING fts5(
                text_content,
                content='search_index',
                content_rowid='rowid',
                tokenize='porter unicode61'
            )
            "#,
            [],
        )
        .map_err(|e| {
            crate::error::StorageError::Backend(crate::error::BackendError::Internal {
                backend_name: "sqlite".to_string(),
                message: format!("Failed to create search_index_fts table: {}", e),
                source: None,
            })
        })?;
    }

    // Drop existing triggers
    let _ = conn.execute("DROP TRIGGER IF EXISTS search_index_fts_insert", []);
    let _ = conn.execute("DROP TRIGGER IF EXISTS search_index_fts_delete", []);
    let _ = conn.execute("DROP TRIGGER IF EXISTS search_index_fts_update", []);

    // Create updated triggers that index both value_string and value_token_display
    conn.execute(
        r#"
        CREATE TRIGGER search_index_fts_insert AFTER INSERT ON search_index
        WHEN new.value_string IS NOT NULL OR new.value_token_display IS NOT NULL
        BEGIN
            INSERT INTO search_index_fts(rowid, text_content)
            VALUES (new.rowid, COALESCE(new.value_string, '') || ' ' || COALESCE(new.value_token_display, ''));
        END
        "#,
        [],
    )
    .map_err(|e| {
        crate::error::StorageError::Backend(crate::error::BackendError::Internal {
            backend_name: "sqlite".to_string(),
            message: format!("Failed to create FTS insert trigger: {}", e),
            source: None,
        })
    })?;

    conn.execute(
        r#"
        CREATE TRIGGER search_index_fts_delete AFTER DELETE ON search_index
        WHEN old.value_string IS NOT NULL OR old.value_token_display IS NOT NULL
        BEGIN
            INSERT INTO search_index_fts(search_index_fts, rowid, text_content)
            VALUES ('delete', old.rowid, COALESCE(old.value_string, '') || ' ' || COALESCE(old.value_token_display, ''));
        END
        "#,
        [],
    )
    .map_err(|e| {
        crate::error::StorageError::Backend(crate::error::BackendError::Internal {
            backend_name: "sqlite".to_string(),
            message: format!("Failed to create FTS delete trigger: {}", e),
            source: None,
        })
    })?;

    conn.execute(
        r#"
        CREATE TRIGGER search_index_fts_update AFTER UPDATE ON search_index
        WHEN old.value_string IS NOT NULL OR new.value_string IS NOT NULL
             OR old.value_token_display IS NOT NULL OR new.value_token_display IS NOT NULL
        BEGIN
            INSERT INTO search_index_fts(search_index_fts, rowid, text_content)
            VALUES ('delete', old.rowid, COALESCE(old.value_string, '') || ' ' || COALESCE(old.value_token_display, ''));
            INSERT INTO search_index_fts(rowid, text_content)
            VALUES (new.rowid, COALESCE(new.value_string, '') || ' ' || COALESCE(new.value_token_display, ''));
        END
        "#,
        [],
    )
    .map_err(|e| {
        crate::error::StorageError::Backend(crate::error::BackendError::Internal {
            backend_name: "sqlite".to_string(),
            message: format!("Failed to create FTS update trigger: {}", e),
            source: None,
        })
    })?;

    // Rebuild the FTS index to include existing token display values
    // This is a one-time operation during migration
    let _ = conn.execute(
        "INSERT INTO search_index_fts(search_index_fts) VALUES ('rebuild')",
        [],
    );

    Ok(())
}

/// Migrate from schema version 5 to version 6.
///
/// This migration adds tables for bulk data export and bulk submit operations:
///
/// Bulk Export tables:
/// - bulk_export_jobs: Export job metadata and status
/// - bulk_export_progress: Per-type progress tracking
/// - bulk_export_files: Output file information
///
/// Bulk Submit tables:
/// - bulk_submissions: Submission metadata and status
/// - bulk_manifests: Manifest metadata within submissions
/// - bulk_entry_results: Per-entry processing results
/// - bulk_submission_changes: Change tracking for rollback
fn migrate_v5_to_v6(conn: &Connection) -> StorageResult<()> {
    // Bulk Export tables
    conn.execute(
        "CREATE TABLE IF NOT EXISTS bulk_export_jobs (
            id TEXT PRIMARY KEY,
            tenant_id TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'accepted',
            level TEXT NOT NULL,
            group_id TEXT,
            request_json TEXT NOT NULL,
            transaction_time TEXT NOT NULL,
            started_at TEXT,
            completed_at TEXT,
            error_message TEXT,
            current_type TEXT,
            created_at TEXT NOT NULL DEFAULT (datetime('now'))
        )",
        [],
    )
    .map_err(|e| {
        crate::error::StorageError::Backend(crate::error::BackendError::Internal {
            backend_name: "sqlite".to_string(),
            message: format!("Failed to create bulk_export_jobs table: {}", e),
            source: None,
        })
    })?;

    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_export_jobs_tenant
         ON bulk_export_jobs(tenant_id, status)",
        [],
    )
    .map_err(|e| {
        crate::error::StorageError::Backend(crate::error::BackendError::Internal {
            backend_name: "sqlite".to_string(),
            message: format!("Failed to create idx_export_jobs_tenant: {}", e),
            source: None,
        })
    })?;

    conn.execute(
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
        [],
    )
    .map_err(|e| {
        crate::error::StorageError::Backend(crate::error::BackendError::Internal {
            backend_name: "sqlite".to_string(),
            message: format!("Failed to create bulk_export_progress table: {}", e),
            source: None,
        })
    })?;

    conn.execute(
        "CREATE TABLE IF NOT EXISTS bulk_export_files (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            job_id TEXT NOT NULL,
            resource_type TEXT NOT NULL,
            file_type TEXT NOT NULL DEFAULT 'output',
            file_path TEXT NOT NULL,
            resource_count INTEGER DEFAULT 0,
            byte_count INTEGER DEFAULT 0,
            created_at TEXT NOT NULL DEFAULT (datetime('now')),
            FOREIGN KEY (job_id) REFERENCES bulk_export_jobs(id) ON DELETE CASCADE
        )",
        [],
    )
    .map_err(|e| {
        crate::error::StorageError::Backend(crate::error::BackendError::Internal {
            backend_name: "sqlite".to_string(),
            message: format!("Failed to create bulk_export_files table: {}", e),
            source: None,
        })
    })?;

    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_export_files_job
         ON bulk_export_files(job_id)",
        [],
    )
    .map_err(|e| {
        crate::error::StorageError::Backend(crate::error::BackendError::Internal {
            backend_name: "sqlite".to_string(),
            message: format!("Failed to create idx_export_files_job: {}", e),
            source: None,
        })
    })?;

    // Bulk Submit tables
    conn.execute(
        "CREATE TABLE IF NOT EXISTS bulk_submissions (
            tenant_id TEXT NOT NULL,
            submitter TEXT NOT NULL,
            submission_id TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'in-progress',
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            completed_at TEXT,
            metadata BLOB,
            PRIMARY KEY (tenant_id, submitter, submission_id)
        )",
        [],
    )
    .map_err(|e| {
        crate::error::StorageError::Backend(crate::error::BackendError::Internal {
            backend_name: "sqlite".to_string(),
            message: format!("Failed to create bulk_submissions table: {}", e),
            source: None,
        })
    })?;

    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_bulk_submissions_status
         ON bulk_submissions(tenant_id, status)",
        [],
    )
    .map_err(|e| {
        crate::error::StorageError::Backend(crate::error::BackendError::Internal {
            backend_name: "sqlite".to_string(),
            message: format!("Failed to create idx_bulk_submissions_status: {}", e),
            source: None,
        })
    })?;

    conn.execute(
        "CREATE TABLE IF NOT EXISTS bulk_manifests (
            tenant_id TEXT NOT NULL,
            submitter TEXT NOT NULL,
            submission_id TEXT NOT NULL,
            manifest_id TEXT NOT NULL,
            manifest_url TEXT,
            replaces_manifest_url TEXT,
            status TEXT NOT NULL DEFAULT 'pending',
            added_at TEXT NOT NULL,
            total_entries INTEGER DEFAULT 0,
            processed_entries INTEGER DEFAULT 0,
            failed_entries INTEGER DEFAULT 0,
            index_pending INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (tenant_id, submitter, submission_id, manifest_id),
            FOREIGN KEY (tenant_id, submitter, submission_id)
                REFERENCES bulk_submissions(tenant_id, submitter, submission_id) ON DELETE CASCADE
        )",
        [],
    )
    .map_err(|e| {
        crate::error::StorageError::Backend(crate::error::BackendError::Internal {
            backend_name: "sqlite".to_string(),
            message: format!("Failed to create bulk_manifests table: {}", e),
            source: None,
        })
    })?;

    conn.execute(
        "CREATE TABLE IF NOT EXISTS bulk_entry_results (
            tenant_id TEXT NOT NULL,
            submitter TEXT NOT NULL,
            submission_id TEXT NOT NULL,
            manifest_id TEXT NOT NULL,
            file_url TEXT NOT NULL DEFAULT '',
            line_number INTEGER NOT NULL,
            resource_type TEXT NOT NULL,
            resource_id TEXT,
            created INTEGER,
            outcome TEXT NOT NULL,
            operation_outcome BLOB,
            PRIMARY KEY (tenant_id, submitter, submission_id, manifest_id, file_url, line_number),
            FOREIGN KEY (tenant_id, submitter, submission_id, manifest_id)
                REFERENCES bulk_manifests(tenant_id, submitter, submission_id, manifest_id) ON DELETE CASCADE
        )",
        [],
    )
    .map_err(|e| {
        crate::error::StorageError::Backend(crate::error::BackendError::Internal {
            backend_name: "sqlite".to_string(),
            message: format!("Failed to create bulk_entry_results table: {}", e),
            source: None,
        })
    })?;

    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_bulk_entry_results_outcome
         ON bulk_entry_results(tenant_id, submitter, submission_id, manifest_id, outcome)",
        [],
    )
    .map_err(|e| {
        crate::error::StorageError::Backend(crate::error::BackendError::Internal {
            backend_name: "sqlite".to_string(),
            message: format!("Failed to create idx_bulk_entry_results_outcome: {}", e),
            source: None,
        })
    })?;

    conn.execute(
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
            previous_content BLOB,
            changed_at TEXT NOT NULL,
            PRIMARY KEY (tenant_id, submitter, submission_id, change_id),
            FOREIGN KEY (tenant_id, submitter, submission_id)
                REFERENCES bulk_submissions(tenant_id, submitter, submission_id) ON DELETE CASCADE
        )",
        [],
    )
    .map_err(|e| {
        crate::error::StorageError::Backend(crate::error::BackendError::Internal {
            backend_name: "sqlite".to_string(),
            message: format!("Failed to create bulk_submission_changes table: {}", e),
            source: None,
        })
    })?;

    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_bulk_changes_resource
         ON bulk_submission_changes(tenant_id, resource_type, resource_id)",
        [],
    )
    .map_err(|e| {
        crate::error::StorageError::Backend(crate::error::BackendError::Internal {
            backend_name: "sqlite".to_string(),
            message: format!("Failed to create idx_bulk_changes_resource: {}", e),
            source: None,
        })
    })?;

    Ok(())
}

/// Migrate from schema version 6 to version 7.
///
/// This migration adds FHIR version tracking to resources:
/// - fhir_version column to resources table (defaults to '4.0' for R4)
/// - fhir_version column to resource_history table (defaults to '4.0' for R4)
/// - Index on fhir_version for efficient version-based queries
fn migrate_v6_to_v7(conn: &Connection) -> StorageResult<()> {
    let migrations = [
        // Add fhir_version column to resources table (default to R4 for existing resources)
        "ALTER TABLE resources ADD COLUMN fhir_version TEXT NOT NULL DEFAULT '4.0'",
        // Add fhir_version column to resource_history table
        "ALTER TABLE resource_history ADD COLUMN fhir_version TEXT NOT NULL DEFAULT '4.0'",
    ];

    for sql in &migrations {
        // Ignore errors for column already exists (idempotent migration)
        let _ = conn.execute(sql, []);
    }

    // Create index for efficient version-based queries
    let indexes = [
        "CREATE INDEX IF NOT EXISTS idx_resources_fhir_version ON resources(tenant_id, fhir_version)",
    ];

    for index_sql in &indexes {
        conn.execute(index_sql, []).map_err(|e| {
            crate::error::StorageError::Backend(crate::error::BackendError::Internal {
                backend_name: "sqlite".to_string(),
                message: format!("Failed to create index in migration: {}", e),
                source: None,
            })
        })?;
    }

    Ok(())
}

/// Migrate from schema version 7 to version 8.
///
/// Adds bulk-export worker/lease support:
/// - lease columns + `owner_subject`/`request_url`/`fhir_version` on `bulk_export_jobs`
/// - `part_index`/`fencing_token` on `bulk_export_files`, with a backfill of
///   `part_index` and a unique index for idempotent upserts
fn migrate_v7_to_v8(conn: &Connection) -> StorageResult<()> {
    // Columns that may already exist if the table was created fresh — guard
    // with PRAGMA table_info since SQLite has no `ADD COLUMN IF NOT EXISTS`.
    let job_columns: Vec<String> = {
        let mut stmt = conn
            .prepare("PRAGMA table_info(bulk_export_jobs)")
            .map_err(|e| migration_err(format!("pragma bulk_export_jobs: {e}")))?;
        let cols: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(|e| migration_err(format!("pragma rows: {e}")))?
            .filter_map(|r| r.ok())
            .collect();
        cols
    };
    let job_adds = [
        (
            "worker_id",
            "ALTER TABLE bulk_export_jobs ADD COLUMN worker_id TEXT",
        ),
        (
            "lease_expiry",
            "ALTER TABLE bulk_export_jobs ADD COLUMN lease_expiry TEXT",
        ),
        (
            "fencing_token",
            "ALTER TABLE bulk_export_jobs ADD COLUMN fencing_token INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "heartbeat_at",
            "ALTER TABLE bulk_export_jobs ADD COLUMN heartbeat_at TEXT",
        ),
        (
            "owner_subject",
            "ALTER TABLE bulk_export_jobs ADD COLUMN owner_subject TEXT",
        ),
        (
            "request_url",
            "ALTER TABLE bulk_export_jobs ADD COLUMN request_url TEXT NOT NULL DEFAULT ''",
        ),
        (
            "fhir_version",
            "ALTER TABLE bulk_export_jobs ADD COLUMN fhir_version TEXT NOT NULL DEFAULT '4.0'",
        ),
    ];
    for (col, sql) in &job_adds {
        if !job_columns.iter().any(|c| c == col) {
            conn.execute(sql, [])
                .map_err(|e| migration_err(format!("add {col}: {e}")))?;
        }
    }

    let file_columns: Vec<String> = {
        let mut stmt = conn
            .prepare("PRAGMA table_info(bulk_export_files)")
            .map_err(|e| migration_err(format!("pragma bulk_export_files: {e}")))?;
        let cols: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(|e| migration_err(format!("pragma rows: {e}")))?
            .filter_map(|r| r.ok())
            .collect();
        cols
    };
    let file_adds = [
        (
            "part_index",
            "ALTER TABLE bulk_export_files ADD COLUMN part_index INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "fencing_token",
            "ALTER TABLE bulk_export_files ADD COLUMN fencing_token INTEGER NOT NULL DEFAULT 0",
        ),
    ];
    for (col, sql) in &file_adds {
        if !file_columns.iter().any(|c| c == col) {
            conn.execute(sql, [])
                .map_err(|e| migration_err(format!("add {col}: {e}")))?;
        }
    }

    // Backfill part_index: 0-based sequential per (job_id, file_type, resource_type)
    // ordered by id, so the unique index below builds without collisions on
    // pre-existing rows.
    conn.execute(
        "UPDATE bulk_export_files SET part_index = (
            SELECT COUNT(*) FROM bulk_export_files f2
            WHERE f2.job_id = bulk_export_files.job_id
              AND f2.file_type = bulk_export_files.file_type
              AND f2.resource_type = bulk_export_files.resource_type
              AND f2.id < bulk_export_files.id
        )",
        [],
    )
    .map_err(|e| migration_err(format!("backfill part_index: {e}")))?;

    let indexes = [
        "CREATE INDEX IF NOT EXISTS idx_export_jobs_claim
         ON bulk_export_jobs(tenant_id, status, lease_expiry)",
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_export_files_part
         ON bulk_export_files(job_id, file_type, resource_type, part_index)",
    ];
    for index_sql in &indexes {
        conn.execute(index_sql, [])
            .map_err(|e| migration_err(format!("create index: {e}")))?;
    }

    Ok(())
}

/// Migrate from schema version 8 to version 9.
///
/// Adds the async Bulk Data Submit worker layer on top of the existing
/// synchronous bulk-submit ingestion tables:
/// - `bulk_submissions`: poll-token / owner / transaction-time / access-token /
///   request-url columns (REST status + auth need these).
/// - `bulk_manifests`: worker lease + fencing columns, the kickoff parameters
///   needed to fetch the remote manifest (fhir base url, output format, request
///   headers, oauth metadata urls, encryption key), and a resume cursor.
/// - `bulk_submit_files`: status-manifest output/error/deleted artifact rows.
fn migrate_v8_to_v9(conn: &Connection) -> StorageResult<()> {
    add_bulk_submit_worker_schema(conn)
}

fn add_bulk_submit_worker_schema(conn: &Connection) -> StorageResult<()> {
    // bulk_submissions: REST status + auth columns.
    let submission_columns: Vec<String> = {
        let mut stmt = conn
            .prepare("PRAGMA table_info(bulk_submissions)")
            .map_err(|e| migration_err(format!("pragma bulk_submissions: {e}")))?;
        let cols: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(|e| migration_err(format!("pragma rows: {e}")))?
            .filter_map(|r| r.ok())
            .collect();
        cols
    };
    let submission_adds = [
        (
            "owner_subject",
            "ALTER TABLE bulk_submissions ADD COLUMN owner_subject TEXT",
        ),
        (
            "poll_token",
            "ALTER TABLE bulk_submissions ADD COLUMN poll_token TEXT",
        ),
        (
            "transaction_time",
            "ALTER TABLE bulk_submissions ADD COLUMN transaction_time TEXT",
        ),
        (
            "requires_access_token",
            "ALTER TABLE bulk_submissions ADD COLUMN requires_access_token INTEGER",
        ),
        (
            "request_url",
            "ALTER TABLE bulk_submissions ADD COLUMN request_url TEXT",
        ),
    ];
    for (col, sql) in &submission_adds {
        if !submission_columns.iter().any(|c| c == col) {
            conn.execute(sql, [])
                .map_err(|e| migration_err(format!("add {col}: {e}")))?;
        }
    }

    // bulk_manifests: worker lease/fencing + kickoff parameters + resume cursor.
    let manifest_columns: Vec<String> = {
        let mut stmt = conn
            .prepare("PRAGMA table_info(bulk_manifests)")
            .map_err(|e| migration_err(format!("pragma bulk_manifests: {e}")))?;
        let cols: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(|e| migration_err(format!("pragma rows: {e}")))?
            .filter_map(|r| r.ok())
            .collect();
        cols
    };
    let manifest_adds = [
        (
            "worker_id",
            "ALTER TABLE bulk_manifests ADD COLUMN worker_id TEXT",
        ),
        (
            "lease_expiry",
            "ALTER TABLE bulk_manifests ADD COLUMN lease_expiry TEXT",
        ),
        (
            "fencing_token",
            "ALTER TABLE bulk_manifests ADD COLUMN fencing_token INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "fhir_base_url",
            "ALTER TABLE bulk_manifests ADD COLUMN fhir_base_url TEXT",
        ),
        (
            "output_format",
            "ALTER TABLE bulk_manifests ADD COLUMN output_format TEXT",
        ),
        (
            "file_request_headers",
            "ALTER TABLE bulk_manifests ADD COLUMN file_request_headers TEXT",
        ),
        (
            "oauth_metadata_urls",
            "ALTER TABLE bulk_manifests ADD COLUMN oauth_metadata_urls TEXT",
        ),
        (
            "file_encryption_key",
            "ALTER TABLE bulk_manifests ADD COLUMN file_encryption_key TEXT",
        ),
        (
            "last_processed_line",
            "ALTER TABLE bulk_manifests ADD COLUMN last_processed_line INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "import_directives",
            "ALTER TABLE bulk_manifests ADD COLUMN import_directives TEXT",
        ),
        (
            "submission_metadata",
            "ALTER TABLE bulk_manifests ADD COLUMN submission_metadata TEXT",
        ),
    ];
    for (col, sql) in &manifest_adds {
        if !manifest_columns.iter().any(|c| c == col) {
            conn.execute(sql, [])
                .map_err(|e| migration_err(format!("add {col}: {e}")))?;
        }
    }

    // Status-manifest artifact rows (output/error/deleted NDJSON parts).
    conn.execute(
        "CREATE TABLE IF NOT EXISTS bulk_submit_files (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            tenant_id TEXT NOT NULL,
            submitter TEXT NOT NULL,
            submission_id TEXT NOT NULL,
            manifest_url TEXT,
            file_type TEXT NOT NULL,
            resource_type TEXT,
            part_index INTEGER NOT NULL DEFAULT 0,
            fencing_token INTEGER NOT NULL DEFAULT 0,
            file_path TEXT NOT NULL,
            line_count INTEGER NOT NULL DEFAULT 0,
            byte_count INTEGER NOT NULL DEFAULT 0,
            count_severity TEXT,
            created_at TEXT NOT NULL,
            FOREIGN KEY (tenant_id, submitter, submission_id)
                REFERENCES bulk_submissions(tenant_id, submitter, submission_id) ON DELETE CASCADE
        )",
        [],
    )
    .map_err(|e| migration_err(format!("create bulk_submit_files: {e}")))?;

    let indexes = [
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_bulk_submissions_poll_token
         ON bulk_submissions(poll_token)",
        "CREATE INDEX IF NOT EXISTS idx_bulk_manifests_claim
         ON bulk_manifests(tenant_id, status, lease_expiry)",
        "CREATE INDEX IF NOT EXISTS idx_bulk_submit_files_submission
         ON bulk_submit_files(tenant_id, submitter, submission_id)",
    ];
    for index_sql in &indexes {
        conn.execute(index_sql, [])
            .map_err(|e| migration_err(format!("create index: {e}")))?;
    }

    Ok(())
}

/// Migrate from schema version 9 to version 10.
///
/// Adds:
/// - reference display text for reference modifiers;
/// - UCUM-canonicalized quantity columns so quantity search matches across
///   equivalent units (e.g. `1 g` ⇄ `1000 mg`); and
/// - a case/accent-folded string column so string search is accent-insensitive.
///
/// Existing rows have NULL values in the new columns until a reindex backfills
/// them; the handlers fall back to raw matching for those rows.
fn migrate_v9_to_v10(conn: &Connection) -> StorageResult<()> {
    // SQLite has no `ADD COLUMN IF NOT EXISTS`; ignore duplicate-column errors
    // (the columns may already exist if the table was created fresh at v10).
    let _ = conn.execute(
        "ALTER TABLE search_index ADD COLUMN value_reference_display TEXT",
        [],
    );
    let _ = conn.execute(
        "ALTER TABLE search_index ADD COLUMN value_quantity_canonical_value REAL",
        [],
    );
    let _ = conn.execute(
        "ALTER TABLE search_index ADD COLUMN value_quantity_canonical_unit TEXT",
        [],
    );
    let _ = conn.execute(
        "ALTER TABLE search_index ADD COLUMN value_string_folded TEXT",
        [],
    );
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_search_reference_display
         ON search_index(tenant_id, resource_type, param_name, value_reference_display)",
        [],
    )
    .map_err(|e| migration_err(format!("create reference_display index: {e}")))?;
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_search_quantity_canonical
         ON search_index(tenant_id, resource_type, param_name, value_quantity_canonical_unit, value_quantity_canonical_value)",
        [],
    )
    .map_err(|e| migration_err(format!("create canonical quantity index: {e}")))?;
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_search_string_folded
         ON search_index(tenant_id, resource_type, param_name, value_string_folded)",
        [],
    )
    .map_err(|e| migration_err(format!("create folded string index: {e}")))?;
    Ok(())
}

/// Migrate from schema version 27 to version 28.
///
/// Makes `idx_search_string_folded` partial (`WHERE value_string_folded IS NOT
/// NULL`), the last full index over a value column. Only string rows carry a
/// folded value — 13% of the rows of a Synthea load — so every other row paid
/// a b-tree insertion into an index it could never be found by. Measured on
/// the deferred-index rebuild of a 72k-resource mixed load: 21.1s -> 18.9s
/// (-10%), database 3% smaller.
///
/// v22 kept this index full on purpose: it was the only index leading with
/// `(tenant_id, resource_type, param_name)` that covered every row, and the
/// planner fell back to it for `LIKE`-shaped searches (`:contains`, `:text`,
/// `:code-text`, `:below`, `:above`, a bare reference id) whose predicate
/// SQLite cannot prove implies `IS NOT NULL`. Those predicates now say so
/// themselves — every `LIKE` fragment leads with `<column> IS NOT NULL` —
/// which qualifies the family's own partial index (`idx_search_string`,
/// `idx_search_token_display`, `idx_search_reference`, …) and narrows the
/// scan to the parameter's rows. That is a better plan than the old one,
/// which for the reference, token-display and uri shapes was already a
/// type-wide walk of `idx_search_composite`, folded index or not.
fn migrate_v27_to_v28(conn: &Connection) -> StorageResult<()> {
    let statements = [
        "DROP INDEX IF EXISTS idx_search_string_folded",
        "CREATE INDEX idx_search_string_folded
         ON search_index(tenant_id, resource_type, param_name, value_string_folded)
         WHERE value_string_folded IS NOT NULL",
    ];
    for sql in &statements {
        conn.execute(sql, [])
            .map_err(|e| migration_err(format!("v28 partial folded index: {e}")))?;
    }
    Ok(())
}

/// Migrate from schema version 28 to version 29.
///
/// Drops `idx_search_token_display` (#945). The column stays and keeps feeding
/// the FTS trigger; only the b-tree index goes. Token `:text` / `:code-text`
/// (the index's only readers, and already `COLLATE NOCASE` scans rather than
/// seeks) fall back to a partition scan over the parameter's rows, while every
/// bulk-ingested Coding-with-display row stops paying an index insertion.
fn migrate_v28_to_v29(conn: &Connection) -> StorageResult<()> {
    conn.execute("DROP INDEX IF EXISTS idx_search_token_display", [])
        .map_err(|e| migration_err(format!("v29 drop token_display index: {e}")))?;
    Ok(())
}

/// Migrate from schema version 29 to version 30.
///
/// Adds `bulk_manifests.index_pending` — a manifest whose resources were
/// ingested with indexing deferred owes a search-index rebuild. Set in the same
/// transaction that publishes the manifest, cleared when the rebuild finishes,
/// so a restart mid-rebuild can find the outstanding work instead of losing it
/// with the in-process job map (#1125).
fn migrate_v29_to_v30(conn: &Connection) -> StorageResult<()> {
    let has_column = conn
        .prepare("SELECT 1 FROM pragma_table_info('bulk_manifests') WHERE name = 'index_pending'")
        .and_then(|mut stmt| stmt.exists([]))
        .unwrap_or(false);
    if !has_column {
        conn.execute(
            "ALTER TABLE bulk_manifests ADD COLUMN index_pending INTEGER NOT NULL DEFAULT 0",
            [],
        )
        .map_err(|e| migration_err(format!("v30 index_pending column: {e}")))?;
    }
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_bulk_manifests_index_pending
         ON bulk_manifests(tenant_id, submitter, submission_id, manifest_id)
         WHERE index_pending = 1",
        [],
    )
    .map_err(|e| migration_err(format!("v30 index_pending index: {e}")))?;
    Ok(())
}

/// Migrate from schema version 30 to version 31.
///
/// Introduces an integer surrogate for the owning resource on `search_index`
/// (#945). `resource_key` mirrors `resources.rowid`; `idx_search_composite` is
/// rekeyed to carry that 3–4 byte varint in place of the 36-byte `resource_id`
/// UUID it repeated on every row, which was ~44% of the table's index bytes and
/// the dominant per-batch write during bulk ingest.
///
/// `resource_id` stays on the table: the chained-search / `_has` / `:identifier`
/// paths concatenate `Type/resource_id` to match `value_reference` and cannot
/// use the key, so only the composite index and the equality read paths move to
/// `resource_key` in this step.
///
/// Backfill is a single-pass `UPDATE ... FROM resources` (a JOIN, not a
/// correlated subquery per row) with the FTS triggers dropped for the duration.
/// A full table rebuild is deliberately avoided: the FTS triggers key on
/// `search_index.rowid`, so renumbering rowids would orphan every FTS row. The
/// backfill only sets a new column — no rowid and no FTS-indexed column changes
/// — so the existing FTS content stays valid and the triggers are restored
/// verbatim afterwards.
fn migrate_v30_to_v31(conn: &Connection) -> StorageResult<()> {
    // SQLite has no `ADD COLUMN IF NOT EXISTS`; ignore a duplicate-column error
    // so the ladder is replay-safe (see `migrate_v10_to_v11`).
    let _ = conn.execute(
        "ALTER TABLE search_index ADD COLUMN resource_key INTEGER",
        [],
    );

    // The FTS triggers fire on every UPDATE of a row carrying `value_string` /
    // `value_token_display` (their `WHEN` matches the column's presence, not
    // which column changed), so the backfill would re-run the full-text
    // delete+reinsert on most rows. Capture their exact DDL from the catalog,
    // drop them across the backfill, and restore verbatim — drift-proof, and a
    // no-op on an FTS5-less build that has none.
    let saved_triggers: Vec<String> = {
        let mut stmt = conn
            .prepare(
                "SELECT sql FROM sqlite_master
                  WHERE type = 'trigger'
                    AND name IN ('search_index_fts_insert', 'search_index_fts_delete', 'search_index_fts_update')
                    AND sql IS NOT NULL",
            )
            .map_err(|e| migration_err(format!("v31 read FTS triggers: {e}")))?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| migration_err(format!("v31 read FTS triggers: {e}")))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| migration_err(format!("v31 read FTS triggers: {e}")))?
    };

    conn.execute_batch(
        "DROP TRIGGER IF EXISTS search_index_fts_insert;
         DROP TRIGGER IF EXISTS search_index_fts_delete;
         DROP TRIGGER IF EXISTS search_index_fts_update;
         UPDATE search_index
            SET resource_key = r.rowid
            FROM resources r
            WHERE r.tenant_id = search_index.tenant_id
              AND r.resource_type = search_index.resource_type
              AND r.id = search_index.resource_id;
         DROP INDEX IF EXISTS idx_search_composite;
         CREATE INDEX idx_search_composite
            ON search_index(tenant_id, resource_type, resource_key, param_name, composite_group);",
    )
    .map_err(|e| migration_err(format!("v31 resource_key surrogate: {e}")))?;

    for sql in &saved_triggers {
        conn.execute(sql, [])
            .map_err(|e| migration_err(format!("v31 restore FTS trigger: {e}")))?;
    }
    Ok(())
}

/// Migrate from schema version 31 to version 32 (#1127).
///
/// Makes the bulk-submit manifest counters describe the manifest rather than
/// the sum over every pass that walked it:
///
/// - `bulk_manifest_file_progress`: one row per input file of a manifest, with
///   the highest line already charged to the manifest counters (`max_line`)
///   and what that file contributed. A batch charges only the lines beyond
///   `max_line`, so a reclaimed manifest re-walking a file neither
///   double-counts it nor reports less progress than it had (#969).
/// - `bulk_manifests.skipped_entries`: deliberate skips, so the submission
///   summary can be served from the manifest counters instead of aggregating
///   one receipt row per ingested resource on every status poll.
///
/// Replay-safe: the column is added only when missing and the table is
/// `IF NOT EXISTS`. Manifests counted before this version have no file rows,
/// so a later re-walk of one of their files counts it once more.
fn migrate_v31_to_v32(conn: &Connection) -> StorageResult<()> {
    if !table_columns(conn, "bulk_manifests")?
        .iter()
        .any(|column| column == "skipped_entries")
    {
        conn.execute(
            "ALTER TABLE bulk_manifests ADD COLUMN skipped_entries INTEGER NOT NULL DEFAULT 0",
            [],
        )
        .map_err(|e| migration_err(format!("v32 add skipped_entries: {e}")))?;
    }
    conn.execute(
        "CREATE TABLE IF NOT EXISTS bulk_manifest_file_progress (
            tenant_id TEXT NOT NULL,
            submitter TEXT NOT NULL,
            submission_id TEXT NOT NULL,
            manifest_id TEXT NOT NULL,
            file_url TEXT NOT NULL,
            max_line INTEGER NOT NULL DEFAULT 0,
            total_entries INTEGER NOT NULL DEFAULT 0,
            processed_entries INTEGER NOT NULL DEFAULT 0,
            failed_entries INTEGER NOT NULL DEFAULT 0,
            skipped_entries INTEGER NOT NULL DEFAULT 0,
            updated_at TEXT NOT NULL,
            PRIMARY KEY (tenant_id, submitter, submission_id, manifest_id, file_url),
            FOREIGN KEY (tenant_id, submitter, submission_id, manifest_id)
                REFERENCES bulk_manifests(tenant_id, submitter, submission_id, manifest_id)
                ON DELETE CASCADE
        )",
        [],
    )
    .map_err(|e| migration_err(format!("v32 create bulk_manifest_file_progress: {e}")))?;
    Ok(())
}

/// Migrate from schema version 32 to version 33.
///
/// Adds `bulk_export_jobs.attempts` — how many times the job has been claimed
/// by a worker (#1041). A job whose lease expires mid-run is reclaimable, so
/// without a count of past claims a job that keeps dying the same way is handed
/// to worker after worker forever, never reaching a terminal state and never
/// giving its tenant's concurrency slot back. `claim_next` bumps the column on
/// every claim and retires the job once the count would exceed the configured
/// cap.
fn migrate_v32_to_v33(conn: &Connection) -> StorageResult<()> {
    let has_column = conn
        .prepare("SELECT 1 FROM pragma_table_info('bulk_export_jobs') WHERE name = 'attempts'")
        .and_then(|mut stmt| stmt.exists([]))
        .unwrap_or(false);
    if !has_column {
        conn.execute(
            "ALTER TABLE bulk_export_jobs ADD COLUMN attempts INTEGER NOT NULL DEFAULT 0",
            [],
        )
        .map_err(|e| migration_err(format!("v33 attempts column: {e}")))?;
    }
    Ok(())
}

/// Migrate from schema version 33 to version 34.
///
/// Adds `secondary_sync_failures`: the durable "needs reindex" ledger for a
/// composite whose secondary refused a change the primary had already
/// committed (#1334). One row per (tenant, resource, secondary), so a repeat
/// failure folds into the existing row instead of growing the table.
/// `last_failed_at` orders the repair queue; both timestamps are fixed-width
/// RFC 3339 text, which sorts chronologically.
fn migrate_v33_to_v34(conn: &Connection) -> StorageResult<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS secondary_sync_failures (
            tenant_id TEXT NOT NULL,
            resource_type TEXT NOT NULL,
            resource_id TEXT NOT NULL,
            backend_id TEXT NOT NULL,
            operation TEXT NOT NULL,
            first_failed_at TEXT NOT NULL,
            last_failed_at TEXT NOT NULL,
            last_error TEXT NOT NULL,
            attempts INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (tenant_id, resource_type, resource_id, backend_id)
        );
        CREATE INDEX IF NOT EXISTS idx_secondary_sync_failures_queue
            ON secondary_sync_failures (last_failed_at);",
    )
    .map_err(|e| migration_err(format!("v34 create secondary_sync_failures: {e}")))?;
    Ok(())
}

/// Migrate from schema version 34 to version 35 (#1391).
///
/// Adds `search_index.value_date_end`: every date row is a range
/// `[value_date, value_date_end)`, so a `Period` is one row instead of its two
/// ends as unrelated points, and the search prefixes compare ranges the way
/// FHIR defines them. The end is fixed-width UTC text
/// ([`super::search::writer::SQLITE_INSTANT_FORMAT`]); an open `Period` ends
/// at the last instant of the supported years rather than NULL, so NULL only
/// ever means "no end could be read".
///
/// Existing date rows were all indexed as points, so each is backfilled with
/// the end of its own precision — the end the writer gives a point today. A
/// `Period` indexed before this version stays two point rows until the
/// resource is reindexed (`$reindex`).
///
/// **Known limitation: rows of unknown precision.** Rows written before
/// `value_date_precision` existed, and those the hard-coded fallback indexer
/// (`_lastUpdated`, `date`, `birthdate`) has always written without one, have
/// a NULL precision. A date-only value in such a row was stored padded to
/// `YYYY-MM-DDT00:00:00` (`2020`, `2020-06` and `2020-06-15` pad to a
/// different midnight but nothing records which of the three it was), and a
/// real `dateTime` at midnight without an offset looks the same. The history
/// therefore does not say whether the range is a year, a month, a day or a
/// second, and the backfill does not guess: it reads the precision from the
/// text's shape, so such a padded row gets a one-second range. `ne` and `ap`
/// on it can differ from a row indexed today until the resource is reindexed
/// (`$reindex`), which records the true precision. The number of such padded,
/// precision-less rows is logged at warn level when the migration fills them.
///
/// The backfill runs in Rust, in rowid batches, through the writer's own
/// [`super::search::writer::stored_date_end`], so an old row gets exactly the
/// end a new one would. The FTS triggers stay in place: their `WHEN` needs a
/// `value_string` or `value_token_display`, which a date row never has.
/// Replay-safe: the column is added only when missing, and only rows still
/// without an end are visited.
fn migrate_v34_to_v35(conn: &Connection) -> StorageResult<()> {
    if !table_columns(conn, "search_index")?
        .iter()
        .any(|column| column == "value_date_end")
    {
        conn.execute(
            "ALTER TABLE search_index ADD COLUMN value_date_end TEXT",
            [],
        )
        .map_err(|e| migration_err(format!("v35 add value_date_end: {e}")))?;
    }

    let unknown_precision = backfill_value_date_end(conn)?;

    // The range comparisons that bound the end (`eq`, `gt`, `sa`, `eb`, `ap`,
    // `ge`) seek on this index instead of reading every date row of the type,
    // and it carries `value_date` as its last column so that they never have to
    // fetch the table row for the start either (measured on 2M date rows: `eq`
    // 1.9 s -> 0.01 s, `ap` 2.2 s -> 0.4 s). It is built after the backfill,
    // once, over final data.
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_search_date_end ON search_index(tenant_id, resource_type, param_name, value_date_end, value_date) WHERE value_date_end IS NOT NULL",
        [],
    )
    .map_err(|e| migration_err(format!("v35 create idx_search_date_end: {e}")))?;

    if unknown_precision > 0 {
        tracing::warn!(
            rows = unknown_precision,
            "schema v35: {unknown_precision} date index row(s) have no recorded precision and a \
             padded midnight value (a date-only value, or a dateTime at midnight); their range \
             end was filled as one second, so `ne`/`ap` searches on them may differ from a \
             freshly indexed row until the resources are reindexed ($reindex)"
        );
    }
    Ok(())
}

/// Fill `value_date_end` on every date row still without one, returning how
/// many of them were rows of unknown precision: no `value_date_precision` and
/// a `T00:00:00` value with no offset, the shape a padded date-only value has
/// (see [`migrate_v34_to_v35`]).
fn backfill_value_date_end(conn: &Connection) -> StorageResult<usize> {
    use crate::search::converters::{DateEnd, IndexValue};
    use crate::types::DatePrecision;

    let mut unknown_precision = 0_usize;
    const BATCH: i64 = 10_000;
    let mut after = 0_i64;
    loop {
        let rows: Vec<(i64, String, Option<String>)> = {
            let mut select = conn
                .prepare_cached(
                    "SELECT rowid, value_date, value_date_precision FROM search_index
                      WHERE rowid > ?1 AND value_date IS NOT NULL AND value_date_end IS NULL
                      ORDER BY rowid LIMIT ?2",
                )
                .map_err(|e| migration_err(format!("v35 read date rows: {e}")))?;
            let rows = select
                .query_map(rusqlite::params![after, BATCH], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .map_err(|e| migration_err(format!("v35 read date rows: {e}")))?;
            rows.collect::<Result<_, _>>()
                .map_err(|e| migration_err(format!("v35 read date rows: {e}")))?
        };
        let Some(&(last, _, _)) = rows.last() else {
            break;
        };
        after = last;

        let mut update = conn
            .prepare_cached("UPDATE search_index SET value_date_end = ?2 WHERE rowid = ?1")
            .map_err(|e| migration_err(format!("v35 backfill value_date_end: {e}")))?;
        for (rowid, value, precision) in rows {
            // Rows written without a precision (the `_lastUpdated` fallback)
            // hold the instant as written, whose shape says it.
            let precision = match precision.as_deref() {
                Some("year") => DatePrecision::Year,
                Some("month") => DatePrecision::Month,
                Some("day") => DatePrecision::Day,
                Some("hour") => DatePrecision::Hour,
                Some("minute") => DatePrecision::Minute,
                Some("second") => DatePrecision::Second,
                Some("millisecond") => DatePrecision::Millisecond,
                _ => {
                    if precision.is_none() && value.len() == 19 && value.ends_with("T00:00:00") {
                        unknown_precision += 1;
                    }
                    DatePrecision::from_date_string(&value)
                }
            };
            let point = IndexValue::Date {
                value,
                precision,
                end: DateEnd::Precision,
            };
            if let Some(end) = super::search::writer::stored_date_end(&point) {
                update
                    .execute(rusqlite::params![rowid, end])
                    .map_err(|e| migration_err(format!("v35 backfill value_date_end: {e}")))?;
            }
        }
    }
    Ok(unknown_precision)
}

/// Migrate from schema version 35 to version 36.
///
/// Adds `login_sessions`: the web UI's interactive login sessions and the
/// logins still pending at the identity provider (#1481), one JSON document
/// per opaque id with a monotonic `version` for conditional writes, so a
/// session established on one node resolves on every other and outlives a
/// restart. `kind` keeps sessions and pending logins apart; `expires_at` is
/// fixed-width RFC 3339 text and drives the sweep. Independent of the FHIR
/// `resources` table, like `user_settings`.
fn migrate_v35_to_v36(conn: &Connection) -> StorageResult<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS login_sessions (
            id         TEXT NOT NULL PRIMARY KEY,
            kind       TEXT NOT NULL,
            data       TEXT NOT NULL,
            version    INTEGER NOT NULL DEFAULT 1,
            expires_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_login_sessions_expires
            ON login_sessions (expires_at);",
    )
    .map_err(|e| migration_err(format!("v36 create login_sessions: {e}")))?;
    Ok(())
}

/// Adds `completed` to `bulk_manifest_file_progress` (#1610): set once the
/// worker walked the file's stream to its end, so a reclaimed manifest skips
/// the file instead of re-walking it from the top. A file that failed
/// part-way keeps `0` and is walked again.
fn migrate_v36_to_v37(conn: &Connection) -> StorageResult<()> {
    let columns = table_columns(conn, "bulk_manifest_file_progress")?;
    if !columns.iter().any(|column| column == "completed") {
        conn.execute(
            "ALTER TABLE bulk_manifest_file_progress
             ADD COLUMN completed INTEGER NOT NULL DEFAULT 0",
            [],
        )
        .map_err(|e| migration_err(format!("v37 add completed: {e}")))?;
    }
    Ok(())
}

/// Migrate from schema version 10 to version 11.
///
/// Adds columns supporting `_contained` search: index rows extracted from a
/// container's `contained[]` entries are flagged `is_contained = 1` and carry
/// the contained resource's type and local id. The row's `resource_type` /
/// `resource_id` continue to identify the *container* (preserving the FK to
/// `resources`), while `contained_type` records the nested resource's type.
fn migrate_v10_to_v11(conn: &Connection) -> StorageResult<()> {
    // SQLite has no `ADD COLUMN IF NOT EXISTS`; ignore duplicate-column errors.
    let _ = conn.execute(
        "ALTER TABLE search_index ADD COLUMN is_contained INTEGER NOT NULL DEFAULT 0",
        [],
    );
    let _ = conn.execute(
        "ALTER TABLE search_index ADD COLUMN contained_type TEXT",
        [],
    );
    let _ = conn.execute(
        "ALTER TABLE search_index ADD COLUMN contained_local_id TEXT",
        [],
    );
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_search_contained
         ON search_index(tenant_id, contained_type, is_contained, param_name)",
        [],
    )
    .map_err(|e| migration_err(format!("create contained index: {e}")))?;
    Ok(())
}

/// Migrate from schema version 11 to version 12.
///
/// Adds the async Bulk Data Submit worker schema for databases that reached v11
/// through main before this feature branch was merged.
fn migrate_v11_to_v12(conn: &Connection) -> StorageResult<()> {
    add_bulk_submit_worker_schema(conn)
}

/// Migrate from schema version 12 to version 13.
///
/// Adds the `user_settings` table that backs the per-user UI settings store
/// (theme, default tenant, active FHIR version, recent queries, …). One opaque
/// JSON document is stored per user, keyed by `user_key`, with a monotonic
/// `version` for optimistic locking. This table is intentionally independent of
/// the FHIR `resources` table so UI preferences never leak into FHIR machinery.
fn migrate_v12_to_v13(conn: &Connection) -> StorageResult<()> {
    conn.execute(
        "CREATE TABLE IF NOT EXISTS user_settings (
            user_key   TEXT NOT NULL PRIMARY KEY,
            data       BLOB NOT NULL,
            version    INTEGER NOT NULL DEFAULT 1,
            updated_at TEXT NOT NULL
        )",
        [],
    )
    .map_err(|e| migration_err(format!("create user_settings table: {e}")))?;
    Ok(())
}

/// Migrate from schema version 13 to version 14.
///
/// Adds the tenant registry: a canonical list of first-class tenants backing
/// the admin tenant-maintenance API (list / add / delete). Until now a tenant
/// was only ever an implicit identifier string; this table records the tenants
/// that have been explicitly provisioned, with an optional human-friendly
/// display name and a creation timestamp. Tenants that merely have data but
/// were never registered are still discoverable via a `GROUP BY tenant_id` on
/// `resources`; the registry adds the metadata that data alone cannot provide.
fn migrate_v13_to_v14(conn: &Connection) -> StorageResult<()> {
    ensure_tenants_table(conn)
}

/// Migrate from schema version 14 to version 15.
///
/// Sweeps `resource_fts` rows orphaned by the pre-v15 purge paths (issue #386).
///
/// `resource_fts` is an FTS5 *virtual* table, so it can carry no foreign key and
/// the `ON DELETE CASCADE` from `resources` never reached it — and no purge path
/// deleted from it explicitly. Every database that has ever served `$purge`,
/// type-level `$purge`, or a tenant purge is therefore still holding the
/// narrative text and the complete serialized body of resources an operator was
/// told had been removed. The code fix stops new orphans; this removes the ones
/// already on disk, which is the half that matters to anyone running today.
///
/// Soft-deleted resources keep their `resources` row, so `NOT EXISTS` correctly
/// preserves their entries — matching current behaviour, where a soft delete
/// does not drop the FTS row.
///
/// The single statement runs in its own implicit transaction. It scans
/// `resource_fts` once (unavoidable: its key columns are `UNINDEXED`, and an
/// FTS5 virtual table admits no auxiliary index) and probes `resources` by
/// primary key.
fn migrate_v14_to_v15(conn: &Connection) -> StorageResult<()> {
    // FTS5 is optional at compile time; a database built without it has no
    // table to sweep.
    let fts_exists: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='resource_fts'",
            [],
            |_| Ok(true),
        )
        .unwrap_or(false);
    if !fts_exists {
        return Ok(());
    }

    let swept = conn
        .execute(
            "DELETE FROM resource_fts
              WHERE NOT EXISTS (
                  SELECT 1 FROM resources r
                   WHERE r.tenant_id     = resource_fts.tenant_id
                     AND r.resource_type = resource_fts.resource_type
                     AND r.id            = resource_fts.resource_id)",
            [],
        )
        .map_err(|e| migration_err(format!("v15 resource_fts orphan sweep: {e}")))?;

    if swept > 0 {
        tracing::info!(
            orphaned_fts_rows = swept,
            "Swept full-text rows left behind by pre-v15 purges (issue #386)"
        );
    }
    Ok(())
}

/// v15 -> v16 migration: `bulk_entry_results` gains `file_url` in its primary
/// key (#457). Line numbers restart in every manifest output file, so without
/// the file in the key every file after the first collided on its first entry.
/// SQLite cannot alter a primary key, so the table is rebuilt; pre-migration
/// rows keep an empty file_url.
fn migrate_v15_to_v16(conn: &Connection) -> StorageResult<()> {
    conn.execute_batch(
        "CREATE TABLE bulk_entry_results_v16 (
            tenant_id TEXT NOT NULL,
            submitter TEXT NOT NULL,
            submission_id TEXT NOT NULL,
            manifest_id TEXT NOT NULL,
            file_url TEXT NOT NULL DEFAULT '',
            line_number INTEGER NOT NULL,
            resource_type TEXT NOT NULL,
            resource_id TEXT,
            created INTEGER,
            outcome TEXT NOT NULL,
            operation_outcome BLOB,
            PRIMARY KEY (tenant_id, submitter, submission_id, manifest_id, file_url, line_number),
            FOREIGN KEY (tenant_id, submitter, submission_id, manifest_id)
                REFERENCES bulk_manifests(tenant_id, submitter, submission_id, manifest_id) ON DELETE CASCADE
        );
        INSERT INTO bulk_entry_results_v16
            (tenant_id, submitter, submission_id, manifest_id, line_number, resource_type, resource_id, created, outcome, operation_outcome)
        SELECT tenant_id, submitter, submission_id, manifest_id, line_number, resource_type, resource_id, created, outcome, operation_outcome
        FROM bulk_entry_results;
        DROP TABLE bulk_entry_results;
        ALTER TABLE bulk_entry_results_v16 RENAME TO bulk_entry_results;
        CREATE INDEX IF NOT EXISTS idx_bulk_entry_results_outcome
            ON bulk_entry_results(tenant_id, submitter, submission_id, manifest_id, outcome);",
    )
    .map_err(|e| migration_err(format!("migrate bulk_entry_results to v16: {e}")))
}

/// v37 -> v38: persist unfolded composite component ordinals. Existing rows
/// remain NULL because their positions cannot be inferred from physical order.
fn migrate_v37_to_v38(conn: &Connection) -> StorageResult<()> {
    if !table_columns(conn, "search_index")?
        .iter()
        .any(|column| column == "composite_slot")
    {
        conn.execute(
            "ALTER TABLE search_index ADD COLUMN composite_slot INTEGER",
            [],
        )
        .map_err(|e| migration_err(format!("v38 add composite_slot: {e}")))?;
    }
    for (name, sql) in SEARCH_VALUE_INDEXES {
        if name == "idx_search_composite_legacy" || name == "idx_search_contained_composite_legacy"
        {
            conn.execute(sql, [])
                .map_err(|e| migration_err(format!("v38 create {name}: {e}")))?;
        }
    }
    Ok(())
}

/// v38 -> v39 (#1506): adds `search_index.value_date_start`, the start of every
/// date row's range in the same fixed-width UTC text as `value_date_end`
/// ([`super::search::writer::SQLITE_INSTANT_FORMAT`]). The range path compared
/// the start through a `strftime` expression over the raw `value_date` on
/// every row of the parameter, which made the prefixes that only bound the
/// start (`lt`, `ge`, `le`, `ne`, `eb`, `ap`) slower than before #1391; it now
/// compares this column as plain text.
///
/// The backfill runs in Rust, in rowid batches of one transaction each,
/// through the writer's own start helper, so an old row gets exactly the start
/// a new one would. Only rows still without a start are visited, and the
/// indexes are built after it, once, over final data: a replay, or a restart
/// after a crash, resumes where the last committed batch stopped.
///
/// `idx_search_date_end` carried `value_date` as its last column; it now
/// carries `value_date_start` and `resource_key`, and the new
/// `idx_search_date_start` carries `value_date_end` and `resource_key`, so both
/// are covering for the date subquery. v35 still creates the old shape on a
/// fresh database, so an index of another shape is dropped and rebuilt here.
fn migrate_v38_to_v39(conn: &Connection) -> StorageResult<()> {
    if !table_columns(conn, "search_index")?
        .iter()
        .any(|column| column == "value_date_start")
    {
        conn.execute(
            "ALTER TABLE search_index ADD COLUMN value_date_start TEXT",
            [],
        )
        .map_err(|e| migration_err(format!("v39 add value_date_start: {e}")))?;
    }

    backfill_value_date_start(conn)?;

    // Both indexes end in `resource_key`, so a date seek is answered from the
    // index alone: without it every matching entry costs a random read of its
    // `search_index` row just to fetch the key (#1506). An index of an earlier
    // shape is replaced.
    for name in ["idx_search_date_end", "idx_search_date_start"] {
        let is_current: bool = conn
            .query_row(
                "SELECT sql LIKE '%resource_key)%' FROM sqlite_master
                  WHERE type = 'index' AND name = ?1",
                [name],
                |row| row.get(0),
            )
            .unwrap_or(false);
        if !is_current {
            conn.execute(&format!("DROP INDEX IF EXISTS {name}"), [])
                .map_err(|e| migration_err(format!("v39 drop {name}: {e}")))?;
        }
    }
    for (name, sql) in SEARCH_VALUE_INDEXES {
        if name == "idx_search_date_end" || name == "idx_search_date_start" {
            conn.execute(sql, [])
                .map_err(|e| migration_err(format!("v39 create {name}: {e}")))?;
        }
    }
    Ok(())
}

/// Fill `value_date_start` on every date row still without one. A row whose
/// date cannot be read keeps NULL, as its end does, and matches no start
/// comparison.
fn backfill_value_date_start(conn: &Connection) -> StorageResult<()> {
    const BATCH: i64 = 10_000;
    let mut after = 0_i64;
    loop {
        // One transaction per batch: a crash loses at most the batch in
        // flight, and the next start continues from the rows still NULL.
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| migration_err(format!("v39 begin backfill batch: {e}")))?;
        let rows: Vec<(i64, String)> = {
            let mut select = tx
                .prepare_cached(
                    "SELECT rowid, value_date FROM search_index
                      WHERE rowid > ?1 AND value_date IS NOT NULL AND value_date_start IS NULL
                      ORDER BY rowid LIMIT ?2",
                )
                .map_err(|e| migration_err(format!("v39 read date rows: {e}")))?;
            let rows = select
                .query_map(rusqlite::params![after, BATCH], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .map_err(|e| migration_err(format!("v39 read date rows: {e}")))?;
            rows.collect::<Result<_, _>>()
                .map_err(|e| migration_err(format!("v39 read date rows: {e}")))?
        };
        let Some(&(last, _)) = rows.last() else {
            break;
        };
        after = last;
        {
            let mut update = tx
                .prepare_cached("UPDATE search_index SET value_date_start = ?2 WHERE rowid = ?1")
                .map_err(|e| migration_err(format!("v39 backfill value_date_start: {e}")))?;
            for (rowid, value) in rows {
                if let Some(start) = super::search::writer::stored_date_start(&value)
                    .map(super::search::writer::sqlite_instant)
                {
                    update
                        .execute(rusqlite::params![rowid, start])
                        .map_err(|e| {
                            migration_err(format!("v39 backfill value_date_start: {e}"))
                        })?;
                }
            }
        }
        tx.commit()
            .map_err(|e| migration_err(format!("v39 commit backfill batch: {e}")))?;
    }
    Ok(())
}

/// The shape v40 gives `idx_history_updated`: the `(tenant_id, last_updated)`
/// range every history-window read uses, plus each column the dashboard's
/// bucketed history counts read (#2107).
const HISTORY_UPDATED_INDEX: &str = "CREATE INDEX IF NOT EXISTS idx_history_updated ON resource_history(tenant_id, last_updated, resource_type, is_deleted, version_id)";

/// v39 -> v40 (#2107): `idx_history_updated` carries `resource_type`,
/// `is_deleted` and `version_id` after its `(tenant_id, last_updated)` key, so
/// the dashboard's bucketed history counts (`count_deltas_by_bucket`,
/// `count_deltas_by_type_and_bucket`) are answered from the index alone.
/// Before, every history row in the charted window cost a read of its table
/// row (the resource blob's page) just to test the type and the delta rule;
/// after a bulk import that is nearly the whole history table, and on a 19M
/// resource database the 30-day window took over ten seconds and churned the
/// connection's page cache.
///
/// The index is widened rather than joined by a second one, so the write path
/// still maintains one entry per history row, and every existing reader of the
/// `(tenant_id, last_updated)` prefix (the write marker, the activity
/// histogram, system history) keeps it. The v1 schema still creates the old
/// shape on a fresh database, so an index of another shape is dropped and
/// rebuilt here.
fn migrate_v39_to_v40(conn: &Connection) -> StorageResult<()> {
    let is_current: bool = conn
        .query_row(
            "SELECT sql LIKE '%is_deleted, version_id)%' FROM sqlite_master
              WHERE type = 'index' AND name = 'idx_history_updated'",
            [],
            |row| row.get(0),
        )
        .unwrap_or(false);
    if !is_current {
        conn.execute("DROP INDEX IF EXISTS idx_history_updated", [])
            .map_err(|e| migration_err(format!("v40 drop idx_history_updated: {e}")))?;
    }
    conn.execute(HISTORY_UPDATED_INDEX, [])
        .map_err(|e| migration_err(format!("v40 create idx_history_updated: {e}")))?;
    Ok(())
}

/// Migrate from schema version 40 to version 41.
///
/// Adds the bookkeeping for SQL-on-FHIR terminology relations (#1824): the
/// registry of per-(tenant, canonical) relation tables and the Library
/// references that keep them alive. The relation tables themselves are created
/// and dropped at runtime by the terminology store.
fn migrate_v40_to_v41(conn: &Connection) -> StorageResult<()> {
    super::sof_terminology::create_bookkeeping_tables(conn)
        .map_err(|e| migration_err(format!("v41 terminology tables: {e}")))
}

/// Migrate from schema version 41 to version 42.
///
/// Makes the value indexes behind the hottest search shapes covering by
/// appending `resource_key`: `idx_search_quantity` and `idx_search_token` are
/// extended in place (same names, same partial predicates), and
/// `idx_search_composite_cov` is added beside `idx_search_composite`, which the
/// delete-by-resource path still needs. Without `resource_key` every index hit
/// costs a random read of its `search_index` row just to fetch the key for the
/// membership subquery. Measured on a 30% corpus copy: value-quantity `lt`
/// 3.3 s -> 0.04 s, category 0.54 s -> 0.025 s, composite 0.9 s -> 0.055 s, for
/// about +490 MB of file. Each build scans `search_index` and can take minutes
/// on a large database, so progress is logged per index. An index already of
/// the new shape is left alone, so a replay costs nothing.
///
/// Operational cost: `CREATE INDEX` needs temporary space about the size of the
/// index being built and holds the write lock while it runs, so writes block
/// for the duration (about 16 s at 6 GB). Plan the upgrade window accordingly.
/// The startup self-repair ([`ensure_search_value_indexes`]) re-applies the
/// same rebuild if these indexes are ever found in the old shape again.
fn migrate_v41_to_v42(conn: &Connection) -> StorageResult<()> {
    for (name, current_marker) in [
        (
            "idx_search_quantity",
            "%value_quantity_unit, resource_key)%",
        ),
        ("idx_search_token", "%value_token_code, resource_key%"),
        ("idx_search_composite_cov", "%"),
    ] {
        let started = std::time::Instant::now();
        let is_current: bool = conn
            .query_row(
                "SELECT sql LIKE ?2 FROM sqlite_master WHERE type = 'index' AND name = ?1",
                rusqlite::params![name, current_marker],
                |row| row.get(0),
            )
            .unwrap_or(false);
        if !is_current {
            conn.execute(&format!("DROP INDEX IF EXISTS {name}"), [])
                .map_err(|e| migration_err(format!("v42 drop {name}: {e}")))?;
            let sql = SEARCH_VALUE_INDEXES
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, sql)| *sql)
                .expect("v42 index is in SEARCH_VALUE_INDEXES");
            conn.execute(sql, [])
                .map_err(|e| migration_err(format!("v42 create {name}: {e}")))?;
            tracing::info!(
                index = name,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "Built covering search index"
            );
        }
    }
    Ok(())
}

/// Migrate from schema version 42 to version 43.
///
/// A no-op that keeps the version number. An earlier build of this change built
/// `idx_search_composite_code` here; v46 supersedes it (the token half of a composite is read from the
/// reshaped `idx_search_token`), so a database coming from v42 skips the build
/// instead of paying for an index that v46 would drop. A database that already
/// carries the index (it ran the original v43) has it dropped by v46.
fn migrate_v42_to_v43(_conn: &Connection) -> StorageResult<()> {
    Ok(())
}

/// Migrate from schema version 43 to version 44.
///
/// A no-op, for the same reason as v43: an earlier build built
/// `idx_search_token_code`, a second code-first copy of every token row. It
/// cost about a third more WAL per create (one more b-tree page per token row)
/// and v46 gets the same code seek by reshaping `idx_search_token` itself, so
/// a database coming from v43 skips the build, and one that has the index has
/// it dropped by v46.
fn migrate_v43_to_v44(_conn: &Connection) -> StorageResult<()> {
    Ok(())
}

/// Migrate from schema version 44 to version 45.
///
/// Drops the two indexes that are exact prefixes of the key that already
/// exists, so they only cost a b-tree insertion per write and a few MB each:
/// `idx_resources_type (tenant_id, resource_type)` is a prefix of the primary
/// key `(tenant_id, resource_type, id)` (and of `idx_resources_reindex`), and
/// `idx_history_resource (tenant_id, resource_type, id)` is a prefix of
/// `resource_history`'s primary key `(tenant_id, resource_type, id,
/// version_id)`. Every lookup they served seeks the longer key on the same
/// equality prefix. Dropped only when the stored definition is exactly the
/// historical one: an index of that name with another shape is left alone.
fn migrate_v44_to_v45(conn: &Connection) -> StorageResult<()> {
    for (name, definition) in [
        (
            "idx_resources_type",
            "CREATE INDEX idx_resources_type ON resources(tenant_id, resource_type)",
        ),
        (
            "idx_history_resource",
            "CREATE INDEX idx_history_resource ON resource_history(tenant_id, resource_type, id)",
        ),
    ] {
        let stored: Option<String> = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = ?1",
                [name],
                |row| row.get(0),
            )
            .ok();
        if stored.is_some_and(|sql| normalise_index_sql(&sql) == normalise_index_sql(definition)) {
            conn.execute(&format!("DROP INDEX IF EXISTS {name}"), [])
                .map_err(|e| migration_err(format!("v45 drop {name}: {e}")))?;
        }
    }
    Ok(())
}

/// Migrate from schema version 45 to version 46.
///
/// Reshapes `idx_search_token` code-first, `(tenant_id, resource_type,
/// param_name, value_token_code, resource_key, value_token_system,
/// composite_group, is_contained)` with the same partial predicate, and drops
/// the two extra indexes the earlier v43 and v44 added
/// (`idx_search_composite_code`, `idx_search_token_code`). The old shape began
/// its values with the system, so a token search without one (`code=8302-2`,
/// `category=laboratory`, `status=finished`) could not seek it and read every
/// row of the parameter. The new shape seeks by code (a search with a system
/// and a code seeks the code and tests the system in the index), is covering
/// for the membership subquery, carries `composite_group` and `is_contained`
/// so the token half of a token+quantity composite is paired from the index
/// alone, and has `resource_key` right after the code so the `EXISTS` forms
/// seek `(code, resource_key)`. It replaces the index instead of adding a
/// twin: a second token index cost about a third more WAL per create (a
/// b-tree page per token row), the same single index costs what the old one
/// did. The one search that loses its seek is a bare `system|` token (no
/// code), which now reads the parameter's index range instead.
///
/// The rebuild scans `search_index` and holds the write lock while it runs
/// (about 10 s per GB of index at 6 GB); the startup self-repair
/// ([`ensure_search_value_indexes`]) compares the shape of
/// `idx_search_token` and would rebuild it anyway if it were ever found in the
/// old one.
fn migrate_v45_to_v46(conn: &Connection) -> StorageResult<()> {
    for legacy in ["idx_search_composite_code", "idx_search_token_code"] {
        conn.execute(&format!("DROP INDEX IF EXISTS {legacy}"), [])
            .map_err(|e| migration_err(format!("v46 drop {legacy}: {e}")))?;
    }
    let (name, sql) = SEARCH_VALUE_INDEXES
        .iter()
        .find(|(n, _)| *n == "idx_search_token")
        .copied()
        .expect("idx_search_token is in SEARCH_VALUE_INDEXES");
    let stored: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = ?1",
            [name],
            |row| row.get(0),
        )
        .ok();
    if stored.is_some_and(|stored| normalise_index_sql(&stored) == normalise_index_sql(sql)) {
        return Ok(());
    }
    let started = std::time::Instant::now();
    conn.execute(&format!("DROP INDEX IF EXISTS {name}"), [])
        .map_err(|e| migration_err(format!("v46 drop {name}: {e}")))?;
    conn.execute(sql, [])
        .map_err(|e| migration_err(format!("v46 create {name}: {e}")))?;
    tracing::info!(
        index = name,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "Rebuilt the token search index code-first"
    );
    Ok(())
}

/// Migrate from schema version 46 to 47: index `bulk_submissions(updated_at)`
/// so the expired-submission sweep (#2280) seeks instead of sorting the table.
fn migrate_v46_to_v47(conn: &Connection) -> StorageResult<()> {
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_bulk_submissions_updated_at
         ON bulk_submissions(updated_at)",
        [],
    )
    .map_err(|e| migration_err(format!("v47 create idx_bulk_submissions_updated_at: {e}")))?;
    Ok(())
}

/// Migrate from schema version 47 to 48: adds `search_index.value_reference_target`,
/// the `Type/id` of a reference stored as an absolute http(s) URL (NULL for a
/// relative one), so `subject=Patient/p1` and `_revinclude` also match
/// `http://host/fhir/Patient/p1` (and `.../_history/2`). The value comes from
/// [`crate::types::absolute_reference_target`], the same function the writer
/// uses. The backfill runs in rowid batches of one transaction each and only
/// visits absolute rows still without a target; the partial index is built
/// afterwards over final data.
fn migrate_v47_to_v48(conn: &Connection) -> StorageResult<()> {
    if !table_columns(conn, "search_index")?
        .iter()
        .any(|column| column == "value_reference_target")
    {
        conn.execute(
            "ALTER TABLE search_index ADD COLUMN value_reference_target TEXT",
            [],
        )
        .map_err(|e| migration_err(format!("v48 add value_reference_target: {e}")))?;
    }

    const BATCH: i64 = 10_000;
    let mut after = 0_i64;
    loop {
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| migration_err(format!("v48 begin backfill batch: {e}")))?;
        let rows: Vec<(i64, String)> = {
            let mut select = tx
                .prepare_cached(
                    "SELECT rowid, value_reference FROM search_index
                      WHERE rowid > ?1 AND value_reference_target IS NULL
                        AND (value_reference LIKE 'http://%' OR value_reference LIKE 'https://%')
                      ORDER BY rowid LIMIT ?2",
                )
                .map_err(|e| migration_err(format!("v48 read reference rows: {e}")))?;
            let rows = select
                .query_map(rusqlite::params![after, BATCH], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .map_err(|e| migration_err(format!("v48 read reference rows: {e}")))?;
            rows.collect::<Result<_, _>>()
                .map_err(|e| migration_err(format!("v48 read reference rows: {e}")))?
        };
        let Some(&(last, _)) = rows.last() else {
            break;
        };
        after = last;
        {
            let mut update = tx
                .prepare_cached(
                    "UPDATE search_index SET value_reference_target = ?2 WHERE rowid = ?1",
                )
                .map_err(|e| migration_err(format!("v48 backfill value_reference_target: {e}")))?;
            for (rowid, value) in rows {
                if let Some(target) = crate::types::absolute_reference_target(&value) {
                    update
                        .execute(rusqlite::params![rowid, target])
                        .map_err(|e| {
                            migration_err(format!("v48 backfill value_reference_target: {e}"))
                        })?;
                }
            }
        }
        tx.commit()
            .map_err(|e| migration_err(format!("v48 commit backfill batch: {e}")))?;
    }

    for (name, sql) in SEARCH_VALUE_INDEXES {
        if name == "idx_search_reference_target" {
            conn.execute(sql, [])
                .map_err(|e| migration_err(format!("v48 create {name}: {e}")))?;
        }
    }
    Ok(())
}

/// Migrate from schema version 49 to version 50 (#2664): `bulk_manifests.attempts`,
/// the claims a manifest has used. A claim past `HFS_BULK_SUBMIT_MAX_ATTEMPTS`
/// fails the manifest instead of running it. Existing rows start at 0.
fn migrate_v49_to_v50(conn: &Connection) -> StorageResult<()> {
    let columns = table_columns(conn, "bulk_manifests")?;
    if !columns.iter().any(|c| c == "attempts") {
        conn.execute(
            "ALTER TABLE bulk_manifests ADD COLUMN attempts INTEGER NOT NULL DEFAULT 0",
            [],
        )
        .map_err(|e| migration_err(format!("v50 add attempts: {e}")))?;
    }
    Ok(())
}

/// Migrate from schema version 50 to version 51 (#3021): `subscription_authority`,
/// the authority of each Subscription's last writer, kept outside the resource
/// so no client write can change it.
fn migrate_v50_to_v51(conn: &Connection) -> StorageResult<()> {
    super::subscription_authority::create_table(conn)
        .map_err(|e| migration_err(format!("v51 subscription authority: {e}")))
}

/// Migrate from schema version 48 to version 49 (#2602): the upper bound of
/// a quantity row. A `Range` is indexed as the closed interval `[low, high]`
/// — `value_quantity_value` stays the lower end — and a `Quantity`/`Age` as a
/// point, so every existing quantity row gets `high = value` (raw and
/// canonical). Rows of a stored `Range` were never indexed and need
/// `POST /$reindex`. The backfill runs in rowid batches of one transaction
/// each; the high-leading partial indexes are built afterwards over final data.
/// The two `_range` indexes hold only proper Ranges (`high > value`), which
/// no database held before this version, so they need no backfill: `ap` reads
/// the points from the value index and the Ranges from them.
fn migrate_v48_to_v49(conn: &Connection) -> StorageResult<()> {
    let columns = table_columns(conn, "search_index")?;
    for column in ["value_quantity_high", "value_quantity_canonical_high"] {
        if !columns.iter().any(|c| c == column) {
            conn.execute(
                &format!("ALTER TABLE search_index ADD COLUMN {column} REAL"),
                [],
            )
            .map_err(|e| migration_err(format!("v49 add {column}: {e}")))?;
        }
    }

    const BATCH: i64 = 10_000;
    let mut after = 0_i64;
    loop {
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| migration_err(format!("v49 begin backfill batch: {e}")))?;
        // Last rowid of the next batch of rows still without a high bound.
        let last: Option<i64> = tx
            .query_row(
                "SELECT MAX(rowid) FROM (
                     SELECT rowid FROM search_index
                      WHERE rowid > ?1 AND value_quantity_value IS NOT NULL
                        AND value_quantity_high IS NULL
                      ORDER BY rowid LIMIT ?2)",
                rusqlite::params![after, BATCH],
                |row| row.get(0),
            )
            .map_err(|e| migration_err(format!("v49 read quantity rows: {e}")))?;
        let Some(last) = last else {
            break;
        };
        tx.execute(
            "UPDATE search_index
                SET value_quantity_high = value_quantity_value,
                    value_quantity_canonical_high = value_quantity_canonical_value
              WHERE rowid > ?1 AND rowid <= ?2
                AND value_quantity_value IS NOT NULL AND value_quantity_high IS NULL",
            rusqlite::params![after, last],
        )
        .map_err(|e| migration_err(format!("v49 backfill value_quantity_high: {e}")))?;
        after = last;
        tx.commit()
            .map_err(|e| migration_err(format!("v49 commit backfill batch: {e}")))?;
    }

    for (name, sql) in SEARCH_VALUE_INDEXES {
        if matches!(
            name,
            "idx_search_quantity_high"
                | "idx_search_quantity_canonical_high"
                | "idx_search_quantity_range"
                | "idx_search_quantity_canonical_range"
        ) {
            conn.execute(sql, [])
                .map_err(|e| migration_err(format!("v49 create {name}: {e}")))?;
        }
    }
    Ok(())
}

fn migration_err(message: String) -> crate::error::StorageError {
    crate::error::StorageError::Backend(crate::error::BackendError::Internal {
        backend_name: "sqlite".to_string(),
        message,
        source: None,
    })
}

/// Migrate from schema version 16 to version 17.
///
/// Adds the `bulk_provider_submissions` table backing the provider-side Bulk
/// Submit store (#772): the submissions the Bulk Import workspace sends,
/// previously misfiled in the per-user `user_settings` document. One opaque
/// JSON document per (tenant, submission), whole-document writes under a
/// monotonic `version` for optimistic locking.
fn migrate_v16_to_v17(conn: &Connection) -> StorageResult<()> {
    conn.execute(
        "CREATE TABLE IF NOT EXISTS bulk_provider_submissions (
            tenant_id  TEXT NOT NULL,
            id         TEXT NOT NULL,
            data       BLOB NOT NULL,
            version    INTEGER NOT NULL DEFAULT 1,
            updated_at TEXT NOT NULL,
            PRIMARY KEY (tenant_id, id)
        )",
        [],
    )
    .map_err(|e| migration_err(format!("create bulk_provider_submissions table: {e}")))?;
    Ok(())
}

/// Migrate from schema version 17 to version 18: byte-level ingest
/// progress on manifests, so the status endpoint can report a real
/// percentage while a file streams in.
fn migrate_v17_to_v18(conn: &Connection) -> StorageResult<()> {
    // The columns already exist when the table was created fresh at v18 — guard
    // with PRAGMA table_info since SQLite has no `ADD COLUMN IF NOT EXISTS`.
    let manifest_columns: Vec<String> = {
        let mut stmt = conn
            .prepare("PRAGMA table_info(bulk_manifests)")
            .map_err(|e| migration_err(format!("pragma bulk_manifests: {e}")))?;
        let cols: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(|e| migration_err(format!("pragma rows: {e}")))?
            .filter_map(|r| r.ok())
            .collect();
        cols
    };
    let adds = [
        (
            "bytes_processed",
            "ALTER TABLE bulk_manifests ADD COLUMN bytes_processed INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "bytes_total",
            "ALTER TABLE bulk_manifests ADD COLUMN bytes_total INTEGER NOT NULL DEFAULT 0",
        ),
    ];
    for (col, sql) in &adds {
        if !manifest_columns.iter().any(|c| c == col) {
            conn.execute(sql, [])
                .map_err(|e| migration_err(format!("add manifest byte columns: {e}")))?;
        }
    }
    Ok(())
}

/// v19: keyset-pagination index for reindex page fetches.
///
/// fetch_resources_page orders by (last_updated, id) within a
/// (tenant_id, resource_type) — with no covering index every page pays a
/// sort of the whole type, which turns a 5.7M-row Observation reindex
/// quadratic (#903).
fn migrate_v18_to_v19(conn: &Connection) -> StorageResult<()> {
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_resources_reindex          ON resources(tenant_id, resource_type, last_updated, id)",
        [],
    )
    .map_err(|e| migration_err(format!("create idx_resources_reindex: {e}")))?;
    Ok(())
}

/// Migrate from schema version 19 to version 20.
///
/// Rebuilds the nine per-family `search_index` indexes as partial indexes.
/// Every index row populates exactly one value-column family for its
/// parameter type, but each INSERT maintained all fifteen secondary indexes —
/// NULL columns included, so a token row still paid the date, number,
/// quantity, string, and uri B-trees. Instrumentation on the bulk-import
/// benchmark put those inserts at 53% of total import time; with the partial
/// predicates each row maintains only its own family's structures, measured
/// at 1.67x end-to-end on the same benchmark with identical row counts.
///
/// Search plans are unaffected: every family's query predicates compare its
/// value column (`value_date >= ?`, `value_token_code = ?`), which implies
/// the index's `IS NOT NULL` (or OR-of-columns) predicate. `:missing` never
/// scans value columns for NULL — it resolves from entry presence.
fn migrate_v19_to_v20(conn: &Connection) -> StorageResult<()> {
    let statements = [
        "DROP INDEX IF EXISTS idx_search_string",
        "CREATE INDEX idx_search_string ON search_index(tenant_id, resource_type, param_name, value_string) WHERE value_string IS NOT NULL",
        "DROP INDEX IF EXISTS idx_search_token",
        "CREATE INDEX idx_search_token ON search_index(tenant_id, resource_type, param_name, value_token_system, value_token_code) WHERE value_token_system IS NOT NULL OR value_token_code IS NOT NULL",
        "DROP INDEX IF EXISTS idx_search_date",
        "CREATE INDEX idx_search_date ON search_index(tenant_id, resource_type, param_name, value_date) WHERE value_date IS NOT NULL",
        "DROP INDEX IF EXISTS idx_search_number",
        "CREATE INDEX idx_search_number ON search_index(tenant_id, resource_type, param_name, value_number) WHERE value_number IS NOT NULL",
        "DROP INDEX IF EXISTS idx_search_quantity",
        "CREATE INDEX idx_search_quantity ON search_index(tenant_id, resource_type, param_name, value_quantity_value, value_quantity_unit) WHERE value_quantity_value IS NOT NULL",
        "DROP INDEX IF EXISTS idx_search_reference",
        "CREATE INDEX idx_search_reference ON search_index(tenant_id, resource_type, param_name, value_reference) WHERE value_reference IS NOT NULL",
        "DROP INDEX IF EXISTS idx_search_uri",
        "CREATE INDEX idx_search_uri ON search_index(tenant_id, resource_type, param_name, value_uri) WHERE value_uri IS NOT NULL",
        "DROP INDEX IF EXISTS idx_search_token_display",
        "CREATE INDEX idx_search_token_display ON search_index(tenant_id, resource_type, param_name, value_token_display) WHERE value_token_display IS NOT NULL",
        "DROP INDEX IF EXISTS idx_search_identifier_type",
        "CREATE INDEX idx_search_identifier_type ON search_index(tenant_id, resource_type, param_name, value_identifier_type_system, value_identifier_type_code) WHERE value_identifier_type_system IS NOT NULL OR value_identifier_type_code IS NOT NULL",
    ];
    for sql in &statements {
        conn.execute(sql, [])
            .map_err(|e| migration_err(format!("v20 partial index rebuild: {e}")))?;
    }
    Ok(())
}

/// Migrate from schema version 20 to version 21.
///
/// Drops `idx_search_resource`. It indexed
/// `(tenant_id, resource_type, resource_id)` — a strict leftmost prefix of
/// `idx_search_composite`'s `(tenant_id, resource_type, resource_id,
/// param_name, composite_group)`, which every SQLite query planner will use
/// for the same lookups. It therefore answered no query the composite index
/// could not, while every row written to `search_index` (about 14 per
/// ingested resource) paid a second b-tree insertion to maintain it.
///
/// Measured on a 86,453-resource bulk-submit ingest of the Synthea manifest
/// (1.18M index rows): 1,946 -> 2,106 resources/s (+8%), with the
/// `search_index` INSERT phase falling from 0.249 ms to 0.225 ms per resource
/// and the database 85 MB smaller (#947).
fn migrate_v20_to_v21(conn: &Connection) -> StorageResult<()> {
    conn.execute("DROP INDEX IF EXISTS idx_search_resource", [])
        .map_err(|e| migration_err(format!("v21 drop idx_search_resource: {e}")))?;
    Ok(())
}

/// Migrate from schema version 21 to version 22.
///
/// Rebuilds the last three `search_index` indexes that were still *full*
/// indexes over a column almost every row leaves NULL, as partial indexes
/// (#947). #944 did this for the v20 set and skipped these three because they
/// were added later, by the v10 and v11 migrations.
///
/// A full index takes an entry for **every** row in the table, NULL or not.
/// On a 86,453-resource ingest of the Synthea manifest — 1,182,409 index rows,
/// of which 150,000 carry a reference display and none carry a canonical
/// quantity or a contained flag — those three indexes held 1.18M entries each
/// and cost 134 MB:
///
/// ```text
///                                  before    after
/// idx_search_reference_display     51.6 MB   9.8 MB
/// idx_search_quantity_canonical    47.9 MB   0.0 MB
/// idx_search_contained             34.0 MB   0.0 MB
/// ```
///
/// Every row therefore paid three b-tree insertions it could never be found
/// by. `idx_search_string_folded` was deliberately **not** in this list: it
/// was also the only index leading with `(tenant_id, resource_type,
/// param_name)` that covered every row, and the query planner fell back to
/// it for the `LIKE`-shaped modifier searches (`:text`, `:contains`) whose
/// predicate SQLite cannot prove implies `IS NOT NULL`. Making it partial
/// pushed those onto `idx_search_composite`'s `(tenant_id, resource_type)`
/// prefix, and replacing it with a narrow `(tenant_id, resource_type,
/// param_name)` index made the planner prefer that for token searches too —
/// a selective `code=…` lookup went from 2.9 ms to 22.1 ms because the value
/// could no longer be filtered inside the index. v28 finally made it partial
/// by giving those predicates an explicit `IS NOT NULL` instead (see
/// [`migrate_v27_to_v28`]).
///
/// `EXPLAIN QUERY PLAN` over 15 representative search shapes (token, token
/// `:text`, reference, reference `:text`, string prefix and exact, quantity
/// raw and canonical, date, uri, identifier `:of-type`, `_contained`,
/// composite, delete-by-resource) is byte-identical before and after this
/// migration. Ingest of the same manifest went 2,238 -> 2,543 resources/s
/// (+14%) with the database 124 MB (11%) smaller.
fn migrate_v21_to_v22(conn: &Connection) -> StorageResult<()> {
    let statements = [
        "DROP INDEX IF EXISTS idx_search_reference_display",
        "CREATE INDEX idx_search_reference_display
         ON search_index(tenant_id, resource_type, param_name, value_reference_display)
         WHERE value_reference_display IS NOT NULL",
        "DROP INDEX IF EXISTS idx_search_quantity_canonical",
        "CREATE INDEX idx_search_quantity_canonical
         ON search_index(tenant_id, resource_type, param_name, value_quantity_canonical_unit, value_quantity_canonical_value)
         WHERE value_quantity_canonical_value IS NOT NULL",
        "DROP INDEX IF EXISTS idx_search_contained",
        "CREATE INDEX idx_search_contained
         ON search_index(tenant_id, contained_type, is_contained, param_name)
         WHERE is_contained = 1",
    ];
    for sql in &statements {
        conn.execute(sql, [])
            .map_err(|e| migration_err(format!("v22 partial index rebuild: {e}")))?;
    }
    Ok(())
}

/// Migrate from schema version 22 to version 23.
///
/// Adds `resource_fts_map`, which records the `rowid` FTS5 assigned to each
/// resource's `resource_fts` row, and backfills it from the rows already there
/// (#967).
///
/// `resource_fts` is an FTS5 virtual table whose plain columns are
/// `UNINDEXED`, so
///
/// ```text
/// DELETE FROM resource_fts WHERE tenant_id = ? AND resource_type = ? AND resource_id = ?
/// ```
///
/// cannot seek: it scans the whole table. That delete runs once per resource
/// on every re-index — an update, a re-import, `$reindex` — which makes those
/// operations quadratic in corpus size. Measured on a 104 GB database holding
/// 6,036,052 FTS documents (3.02 GB of `resource_fts_data`): a resumed bulk
/// import advanced 16,700 entries in 20 hours, one core at 100%, 835,000 page
/// reads per second and no writes. #949 guarded the *create* path (a resource
/// with no `search_index` rows was never FTS-indexed); every other path still
/// paid the scan.
///
/// FTS5 does index `rowid`, so with the mapping the delete becomes a b-tree
/// lookup. The backfill is one scan of the FTS table — the cost of a single
/// delete under the old scheme.
fn migrate_v22_to_v23(conn: &Connection) -> StorageResult<()> {
    conn.execute(
        "CREATE TABLE IF NOT EXISTS resource_fts_map (
            tenant_id TEXT NOT NULL,
            resource_type TEXT NOT NULL,
            resource_id TEXT NOT NULL,
            fts_rowid INTEGER NOT NULL,
            PRIMARY KEY (tenant_id, resource_type, resource_id, fts_rowid)
        ) WITHOUT ROWID",
        [],
    )
    .map_err(|e| migration_err(format!("v23 create resource_fts_map: {e}")))?;

    // The FTS table is optional: a build without FTS5 never created it, and
    // there is then nothing to map.
    let fts_exists: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='resource_fts'",
            [],
            |_| Ok(true),
        )
        .unwrap_or(false);
    if fts_exists {
        // `OR IGNORE`: the primary key includes the rowid, so a resource that
        // somehow has two FTS rows keeps both mappings and both get deleted.
        conn.execute(
            "INSERT OR IGNORE INTO resource_fts_map (tenant_id, resource_type, resource_id, fts_rowid)
             SELECT tenant_id, resource_type, resource_id, rowid FROM resource_fts",
            [],
        )
        .map_err(|e| migration_err(format!("v23 backfill resource_fts_map: {e}")))?;
    }
    Ok(())
}

/// Migrate from schema version 23 to version 24.
///
/// Adds `idx_resources_live_type` on
/// `(tenant_id, is_deleted, resource_type)`, the covering index for the
/// live-resource counts the Home/Dashboard page runs on every load (#959).
///
/// Two query shapes, both hit once per dashboard render:
///
/// ```text
/// SELECT resource_type, COUNT(*) FROM resources
///  WHERE tenant_id = ?1 AND is_deleted = 0
///  GROUP BY resource_type
///
/// SELECT COUNT(*) FROM resources
///  WHERE tenant_id = ?1 AND is_deleted = 0
/// ```
///
/// plus `count_by_types`, which is the first with an extra
/// `AND resource_type IN (...)` — the same access path, narrowed.
///
/// Before this index the only candidate was `idx_resources_type` on
/// `(tenant_id, resource_type)`, which does **not** contain `is_deleted`.
/// SQLite can walk it for the tenant, but `is_deleted = 0` is not answerable
/// from the index, so it must fetch every matching row out of the table just
/// to evaluate that one predicate. On a 6,000,000-resource database that is
/// six million random row visits per count — the dashboard took about 30
/// seconds to load.
///
/// The column order is the whole point. `tenant_id` and `is_deleted` are both
/// equality-matched, so they form the probed prefix; `resource_type` then
/// arrives already sorted *within* that prefix, which means the `GROUP BY`
/// needs no sort step and the aggregate is answered from the index alone,
/// without touching the table. Any other order loses one of those two
/// properties: leading with `resource_type` breaks the equality prefix, and
/// putting `is_deleted` last leaves it unusable as a seek key.
///
/// Honest note on the cost of this migration: the index has to be built once,
/// at the startup that performs the upgrade. On a multi-million-row database
/// that means a full scan of `resources` plus a b-tree build, and it takes a
/// noticeable amount of time (and transient disk for the sort) before the
/// server begins serving. It is a one-off cost — subsequent startups find the
/// index already there and skip this migration entirely.
fn migrate_v23_to_v24(conn: &Connection) -> StorageResult<()> {
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_resources_live_type
         ON resources(tenant_id, is_deleted, resource_type)",
        [],
    )
    .map_err(|e| migration_err(format!("v24 create idx_resources_live_type: {e}")))?;
    Ok(())
}

/// Migrate from schema version 24 to version 25: the coarse pre-ingest phase
/// on manifests (#953).
///
/// `ManifestStatus::Processing` covers a worker's whole run, so the window
/// before the first NDJSON byte lands — fetching the remote Bulk Export
/// Manifest, HEAD-ing its output files to pre-size the byte denominator —
/// reported a flat `0%`, indistinguishable at the status endpoint from a
/// wedged job. `phase` is the kebab-case `ManifestPhase` the claiming worker
/// last reported (NULL before any worker claims it, and for databases
/// migrated from earlier versions); `files_done`/`files_total` are that
/// phase's file counters.
fn migrate_v24_to_v25(conn: &Connection) -> StorageResult<()> {
    // SQLite has no `ADD COLUMN IF NOT EXISTS` and a duplicate column is a hard
    // error, so gate each ALTER on PRAGMA table_info the way the earlier
    // bulk-submit migrations do. A fresh database reaches this migration too
    // (v1 is created, then every migration runs), and the guard also keeps the
    // step re-runnable against a database a pre-release build already stamped.
    let manifest_columns: Vec<String> = {
        let mut stmt = conn
            .prepare("PRAGMA table_info(bulk_manifests)")
            .map_err(|e| migration_err(format!("pragma bulk_manifests: {e}")))?;
        let cols: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(|e| migration_err(format!("pragma rows: {e}")))?
            .filter_map(|r| r.ok())
            .collect();
        cols
    };
    let adds = [
        ("phase", "ALTER TABLE bulk_manifests ADD COLUMN phase TEXT"),
        (
            "files_done",
            "ALTER TABLE bulk_manifests ADD COLUMN files_done INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "files_total",
            "ALTER TABLE bulk_manifests ADD COLUMN files_total INTEGER NOT NULL DEFAULT 0",
        ),
    ];
    for (col, sql) in &adds {
        if !manifest_columns.iter().any(|c| c == col) {
            conn.execute(sql, [])
                .map_err(|e| migration_err(format!("add manifest phase columns: {e}")))?;
        }
    }
    Ok(())
}

fn table_columns(conn: &Connection, table: &str) -> StorageResult<Vec<String>> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|e| migration_err(format!("pragma {table}: {e}")))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|e| migration_err(format!("pragma {table} rows: {e}")))?;
    let mut columns = Vec::new();
    for row in rows {
        columns.push(row?);
    }
    Ok(columns)
}

fn add_column_if_missing(
    conn: &Connection,
    table: &str,
    column: &str,
    sql: &str,
) -> StorageResult<()> {
    if !table_columns(conn, table)?
        .iter()
        .any(|existing| existing == column)
    {
        conn.execute(sql, [])
            .map_err(|e| migration_err(format!("add {table}.{column}: {e}")))?;
    }
    Ok(())
}

/// Migrate from schema version 25 to version 26: manifest-scoped publication.
///
/// Existing artifact rows predate manifest identity and idempotent publication.
/// The upgrade classifies every legacy row without deleting it, then adds two
/// partial unique indexes so future SQLite publication can distinguish `None`
/// from `Some("")` resource types.
fn migrate_v25_to_v26(conn: &Connection) -> StorageResult<()> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .map_err(|e| migration_err(format!("begin v26 migration: {e}")))?;
    let result = migrate_v25_to_v26_in_transaction(&tx);

    match result {
        Ok(()) => tx
            .commit()
            .map_err(|e| migration_err(format!("commit v26 migration: {e}"))),
        Err(error) => Err(error),
    }
}

fn migrate_v25_to_v26_in_transaction(tx: &Connection) -> StorageResult<()> {
    let manifest_columns = table_columns(tx, "bulk_manifests")?;
    let file_columns = table_columns(tx, "bulk_submit_files")?;
    if manifest_columns.is_empty() || file_columns.is_empty() {
        return Err(migration_err(
            "bulk_manifests and bulk_submit_files must exist before v26".to_string(),
        ));
    }

    // Capture this before any ALTER. A prior interrupted run may have committed
    // all DDL and classification but failed before stamping v26. In that state
    // legacy classification must not run again or overwrite generation markers.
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

    add_column_if_missing(
        tx,
        "bulk_manifests",
        "published_token",
        "ALTER TABLE bulk_manifests ADD COLUMN published_token INTEGER",
    )?;
    add_column_if_missing(
        tx,
        "bulk_manifests",
        "publication_status",
        "ALTER TABLE bulk_manifests ADD COLUMN publication_status TEXT",
    )?;
    add_column_if_missing(
        tx,
        "bulk_manifests",
        "publication_error_message",
        "ALTER TABLE bulk_manifests ADD COLUMN publication_error_message TEXT",
    )?;
    add_column_if_missing(
        tx,
        "bulk_manifests",
        "publication_worker_id",
        "ALTER TABLE bulk_manifests ADD COLUMN publication_worker_id TEXT",
    )?;
    add_column_if_missing(
        tx,
        "bulk_submit_files",
        "manifest_id",
        "ALTER TABLE bulk_submit_files ADD COLUMN manifest_id TEXT",
    )?;
    add_column_if_missing(
        tx,
        "bulk_submit_files",
        "publication_excluded_reason",
        "ALTER TABLE bulk_submit_files ADD COLUMN publication_excluded_reason TEXT",
    )?;

    if !classification_already_complete {
        let manifests = load_legacy_manifests(tx)?;
        let files = load_legacy_files(tx)?;
        for action in classify_legacy_publications(&manifests, &files) {
            match action {
                LegacyPublicationAction::Exclude { id, reason } => {
                    set_row_reason(tx, id, reason)?;
                }
                LegacyPublicationAction::Assign { id, manifest_id } => {
                    set_manifest_file_identity(tx, id, &manifest_id)?;
                }
                LegacyPublicationAction::Publish { manifest } => {
                    mark_manifest_publication(tx, &manifest)?;
                }
            }
        }
    }
    create_publication_partial_indexes(tx)?;
    Ok(())
}

fn load_legacy_manifests(conn: &Connection) -> StorageResult<Vec<LegacyManifest>> {
    let mut stmt = conn
        .prepare(
            "SELECT tenant_id, submitter, submission_id, manifest_id, manifest_url,
                    status, fencing_token
             FROM bulk_manifests
             ORDER BY tenant_id, submitter, submission_id, added_at, manifest_id",
        )
        .map_err(|e| migration_err(format!("read legacy manifests: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            Ok(LegacyManifest {
                tenant_id: row.get(0)?,
                submitter: row.get(1)?,
                submission_id: row.get(2)?,
                manifest_id: row.get(3)?,
                manifest_url: row.get(4)?,
                status: row.get(5)?,
                fencing_token: row.get(6)?,
            })
        })
        .map_err(|e| migration_err(format!("read legacy manifests: {e}")))?;
    let mut manifests = Vec::new();
    for row in rows {
        manifests.push(row.map_err(|e| migration_err(format!("read legacy manifests: {e}")))?);
    }
    Ok(manifests)
}

fn load_legacy_files(conn: &Connection) -> StorageResult<Vec<LegacyFile>> {
    let mut stmt = conn
        .prepare(
            "SELECT id, tenant_id, submitter, submission_id, manifest_url, file_type,
                    resource_type, part_index, fencing_token, file_path, line_count,
                    byte_count, count_severity
             FROM bulk_submit_files
             WHERE manifest_id IS NULL AND publication_excluded_reason IS NULL
             ORDER BY id",
        )
        .map_err(|e| migration_err(format!("read legacy artifacts: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            let count_severity: Option<String> = row.get(12)?;
            let (count_severity, count_severity_invalid) = match count_severity {
                Some(text) => match serde_json::from_str::<Value>(&text) {
                    Ok(value) => (Some(value), false),
                    Err(_) => (Some(Value::String(text)), true),
                },
                None => (None, false),
            };
            Ok(LegacyFile {
                id: row.get(0)?,
                tenant_id: row.get(1)?,
                submitter: row.get(2)?,
                submission_id: row.get(3)?,
                metadata: LegacyArtifactMetadata {
                    manifest_url: row.get(4)?,
                    file_type: row.get(5)?,
                    resource_type: row.get(6)?,
                    part_index: row.get(7)?,
                    file_path: row.get(9)?,
                    line_count: row.get(10)?,
                    byte_count: row.get(11)?,
                    count_severity,
                    count_severity_invalid,
                },
                fencing_token: row.get(8)?,
            })
        })
        .map_err(|e| migration_err(format!("read legacy artifacts: {e}")))?;
    let mut files = Vec::new();
    for row in rows {
        files.push(row.map_err(|e| migration_err(format!("read legacy artifacts: {e}")))?);
    }
    Ok(files)
}

fn set_row_reason(conn: &Connection, id: i64, reason: &str) -> StorageResult<()> {
    conn.execute(
        "UPDATE bulk_submit_files
         SET manifest_id = NULL, publication_excluded_reason = ?2
         WHERE id = ?1",
        rusqlite::params![id, reason],
    )
    .map_err(|e| migration_err(format!("classify artifact {id}: {e}")))?;
    Ok(())
}

fn set_manifest_file_identity(conn: &Connection, id: i64, manifest_id: &str) -> StorageResult<()> {
    conn.execute(
        "UPDATE bulk_submit_files
         SET manifest_id = ?2, publication_excluded_reason = NULL
         WHERE id = ?1",
        rusqlite::params![id, manifest_id],
    )
    .map_err(|e| migration_err(format!("assign artifact {id}: {e}")))?;
    Ok(())
}

fn mark_manifest_publication(conn: &Connection, manifest: &LegacyManifest) -> StorageResult<()> {
    // Failed legacy messages are unknowable, so publication_status is retained
    // without inventing publication_error_message. The NULL worker leaves the
    // marker unable to authorize a fresh publication replay.
    conn.execute(
        "UPDATE bulk_manifests
         SET published_token = ?5,
             publication_status = ?6,
             publication_error_message = NULL,
             publication_worker_id = NULL
         WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3
           AND manifest_id = ?4
           AND published_token IS NULL
           AND publication_status IS NULL
           AND publication_error_message IS NULL
           AND publication_worker_id IS NULL",
        rusqlite::params![
            manifest.tenant_id,
            manifest.submitter,
            manifest.submission_id,
            manifest.manifest_id,
            manifest.fencing_token,
            manifest.status,
        ],
    )
    .map_err(|e| migration_err(format!("mark legacy publication: {e}")))?;
    Ok(())
}

fn create_publication_partial_indexes(conn: &Connection) -> StorageResult<()> {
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
    for index in indexes {
        conn.execute(index, [])
            .map_err(|e| migration_err(format!("create publication artifact index: {e}")))?;
    }
    Ok(())
}

/// v26 -> v27: types_done/types_total on bulk_export_jobs (#961).
///
/// The `current_type` column existed since v6 but nothing wrote it, so a
/// status poll could never name the resource type an export was currently
/// writing. `types_done`/`types_total` accompany it so the poll can also show
/// how far through the type list the worker is — both are `0` on a job the
/// worker has not yet started.
fn migrate_v26_to_v27(conn: &Connection) -> StorageResult<()> {
    let job_columns: Vec<String> = {
        let mut stmt = conn
            .prepare("PRAGMA table_info(bulk_export_jobs)")
            .map_err(|e| migration_err(format!("pragma bulk_export_jobs: {e}")))?;
        let cols: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(|e| migration_err(format!("pragma rows: {e}")))?
            .filter_map(|r| r.ok())
            .collect();
        cols
    };
    let adds = [
        (
            "types_done",
            "ALTER TABLE bulk_export_jobs ADD COLUMN types_done INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "types_total",
            "ALTER TABLE bulk_export_jobs ADD COLUMN types_total INTEGER NOT NULL DEFAULT 0",
        ),
    ];
    for (col, sql) in &adds {
        if !job_columns.iter().any(|c| c == col) {
            conn.execute(sql, [])
                .map_err(|e| migration_err(format!("add {col}: {e}")))?;
        }
    }
    Ok(())
}

/// Drop all tables (for testing).
#[cfg(test)]
#[allow(dead_code)]
pub fn drop_all_tables(conn: &Connection) -> StorageResult<()> {
    // Drop FTS5 table first (if exists)
    let _ = conn.execute("DROP TABLE IF EXISTS resource_fts", []);
    let _ = conn.execute("DROP TABLE IF EXISTS resource_fts_map", []);
    let _ = conn.execute("DROP TABLE IF EXISTS search_index_fts", []);

    // Drop bulk tables (order matters due to foreign keys)
    let _ = conn.execute("DROP TABLE IF EXISTS bulk_submission_changes", []);
    let _ = conn.execute("DROP TABLE IF EXISTS bulk_entry_results", []);
    let _ = conn.execute("DROP TABLE IF EXISTS bulk_manifest_file_progress", []);
    let _ = conn.execute("DROP TABLE IF EXISTS bulk_manifests", []);
    let _ = conn.execute("DROP TABLE IF EXISTS bulk_submissions", []);
    let _ = conn.execute("DROP TABLE IF EXISTS bulk_export_files", []);
    let _ = conn.execute("DROP TABLE IF EXISTS bulk_export_progress", []);
    let _ = conn.execute("DROP TABLE IF EXISTS bulk_export_jobs", []);

    conn.execute("DROP TABLE IF EXISTS search_index", [])
        .map_err(|e| {
            crate::error::StorageError::Backend(crate::error::BackendError::Internal {
                backend_name: "sqlite".to_string(),
                message: format!("Failed to drop search_index: {}", e),
                source: None,
            })
        })?;
    conn.execute("DROP TABLE IF EXISTS resource_history", [])
        .map_err(|e| {
            crate::error::StorageError::Backend(crate::error::BackendError::Internal {
                backend_name: "sqlite".to_string(),
                message: format!("Failed to drop resource_history: {}", e),
                source: None,
            })
        })?;
    conn.execute("DROP TABLE IF EXISTS resources", [])
        .map_err(|e| {
            crate::error::StorageError::Backend(crate::error::BackendError::Internal {
                backend_name: "sqlite".to_string(),
                message: format!("Failed to drop resources: {}", e),
                source: None,
            })
        })?;
    conn.execute("DROP TABLE IF EXISTS schema_version", [])
        .map_err(|e| {
            crate::error::StorageError::Backend(crate::error::BackendError::Internal {
                backend_name: "sqlite".to_string(),
                message: format!("Failed to drop schema_version: {}", e),
                source: None,
            })
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::bulk_submit_legacy::{
        LEGACY_REASON_AMBIGUOUS_URL, LEGACY_REASON_CONFLICTING_DUPLICATE,
        LEGACY_REASON_EXACT_DUPLICATE, LEGACY_REASON_INCOMPLETE_GENERATION,
        LEGACY_REASON_INVALID_DOMAIN, LEGACY_REASON_NONTERMINAL, LEGACY_REASON_NULL_URL,
        LEGACY_REASON_TOKEN_MISMATCH,
    };
    use rusqlite::OptionalExtension;

    /// Builds a genuine v25 database by walking every real migration once. This
    /// avoids initializing to v26 and pretending to remove columns afterward.
    fn migrate_through_v25(conn: &Connection) {
        create_schema_v1(conn).unwrap();
        let _ = get_schema_version(conn).unwrap();
        migrate_v1_to_v2(conn).unwrap();
        migrate_v2_to_v3(conn).unwrap();
        migrate_v3_to_v4(conn).unwrap();
        migrate_v4_to_v5(conn).unwrap();
        migrate_v5_to_v6(conn).unwrap();
        migrate_v6_to_v7(conn).unwrap();
        migrate_v7_to_v8(conn).unwrap();
        migrate_v8_to_v9(conn).unwrap();
        migrate_v9_to_v10(conn).unwrap();
        migrate_v10_to_v11(conn).unwrap();
        migrate_v11_to_v12(conn).unwrap();
        migrate_v12_to_v13(conn).unwrap();
        migrate_v13_to_v14(conn).unwrap();
        migrate_v14_to_v15(conn).unwrap();
        migrate_v15_to_v16(conn).unwrap();
        migrate_v16_to_v17(conn).unwrap();
        migrate_v17_to_v18(conn).unwrap();
        migrate_v18_to_v19(conn).unwrap();
        migrate_v19_to_v20(conn).unwrap();
        migrate_v20_to_v21(conn).unwrap();
        migrate_v21_to_v22(conn).unwrap();
        migrate_v22_to_v23(conn).unwrap();
        migrate_v23_to_v24(conn).unwrap();
        migrate_v24_to_v25(conn).unwrap();
        set_schema_version(conn, 25).unwrap();
    }

    fn seed_v25_submission(conn: &Connection, tenant: &str, submitter: &str, submission: &str) {
        conn.execute(
            "INSERT INTO bulk_submissions
             (tenant_id, submitter, submission_id, status, created_at, updated_at)
             VALUES (?1, ?2, ?3, 'in-progress', '2026-01-01T00:00:00Z',
                     '2026-01-01T00:00:00Z')",
            rusqlite::params![tenant, submitter, submission],
        )
        .unwrap();
    }

    #[allow(clippy::too_many_arguments)] // Explicit legacy-schema fixture columns.
    fn seed_v25_manifest(
        conn: &Connection,
        tenant: &str,
        submitter: &str,
        submission: &str,
        manifest: &str,
        url: Option<&str>,
        status: &str,
        fencing_token: i64,
    ) {
        conn.execute(
            "INSERT INTO bulk_manifests
             (tenant_id, submitter, submission_id, manifest_id, manifest_url, status,
              added_at, fencing_token)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, '2026-01-01T00:00:00Z', ?7)",
            rusqlite::params![
                tenant,
                submitter,
                submission,
                manifest,
                url,
                status,
                fencing_token
            ],
        )
        .unwrap();
    }

    #[allow(clippy::too_many_arguments)]
    fn seed_v25_artifact(
        conn: &Connection,
        tenant: &str,
        submitter: &str,
        submission: &str,
        url: Option<&str>,
        file_type: &str,
        resource_type: Option<&str>,
        part_index: i64,
        fencing_token: i64,
        file_path: &str,
        line_count: i64,
        byte_count: i64,
        count_severity: Option<&str>,
    ) -> i64 {
        conn.execute(
            "INSERT INTO bulk_submit_files
             (tenant_id, submitter, submission_id, manifest_url, file_type, resource_type,
              part_index, fencing_token, file_path, line_count, byte_count, count_severity,
              created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12,
                     '2026-01-01T00:00:00Z')",
            rusqlite::params![
                tenant,
                submitter,
                submission,
                url,
                file_type,
                resource_type,
                part_index,
                fencing_token,
                file_path,
                line_count,
                byte_count,
                count_severity,
            ],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    fn artifact_classification(conn: &Connection, id: i64) -> (Option<String>, Option<String>) {
        conn.query_row(
            "SELECT manifest_id, publication_excluded_reason
             FROM bulk_submit_files WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    }

    #[allow(clippy::type_complexity)] // Exact persisted columns for migration assertions.
    fn publication_marker(
        conn: &Connection,
        tenant: &str,
        submitter: &str,
        submission: &str,
        manifest: &str,
    ) -> Option<(Option<i64>, Option<String>, Option<String>, Option<String>)> {
        conn.query_row(
            "SELECT published_token, publication_status, publication_error_message,
                    publication_worker_id
             FROM bulk_manifests
             WHERE tenant_id = ?1 AND submitter = ?2 AND submission_id = ?3
               AND manifest_id = ?4",
            rusqlite::params![tenant, submitter, submission, manifest],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .unwrap()
    }

    fn v26_column_names(conn: &Connection, table: &str) -> Vec<String> {
        let wanted: &[&str] = if table == "bulk_manifests" {
            &[
                "published_token",
                "publication_status",
                "publication_error_message",
                "publication_worker_id",
            ]
        } else {
            &["manifest_id", "publication_excluded_reason"]
        };
        let existing = table_columns(conn, table).unwrap();
        wanted
            .iter()
            .filter(|column| existing.iter().any(|name| name == *column))
            .map(|column| (*column).to_string())
            .collect()
    }

    fn publication_index_names(conn: &Connection) -> Vec<String> {
        let mut stmt = conn
            .prepare(
                "SELECT name FROM sqlite_master
                 WHERE type='index' AND tbl_name='bulk_submit_files'
                   AND name LIKE 'idx_bulk_submit_files_artifact_%'
                 ORDER BY name",
            )
            .unwrap();
        stmt.query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct ArtifactSnapshotRow {
        id: i64,
        tenant_id: String,
        submitter: String,
        submission_id: String,
        manifest_url: Option<String>,
        file_type: String,
        resource_type: Option<String>,
        part_index: i64,
        fencing_token: i64,
        file_path: String,
        line_count: i64,
        byte_count: i64,
        count_severity: Option<String>,
    }

    type ArtifactSnapshot = Vec<ArtifactSnapshotRow>;

    fn artifact_snapshot(conn: &Connection) -> ArtifactSnapshot {
        let mut stmt = conn
            .prepare(
                "SELECT id, tenant_id, submitter, submission_id, manifest_url, file_type,
                        resource_type, part_index, fencing_token, file_path, line_count,
                        byte_count, count_severity
                 FROM bulk_submit_files ORDER BY id",
            )
            .unwrap();
        stmt.query_map([], |row| {
            Ok(ArtifactSnapshotRow {
                id: row.get(0)?,
                tenant_id: row.get(1)?,
                submitter: row.get(2)?,
                submission_id: row.get(3)?,
                manifest_url: row.get(4)?,
                file_type: row.get(5)?,
                resource_type: row.get(6)?,
                part_index: row.get(7)?,
                fencing_token: row.get(8)?,
                file_path: row.get(9)?,
                line_count: row.get(10)?,
                byte_count: row.get(11)?,
                count_severity: row.get(12)?,
            })
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
    }

    #[test]
    fn test_schema_initialization() {
        let conn = Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();

        // Verify tables exist
        let tables: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();

        assert!(tables.contains(&"resources".to_string()));
        assert!(tables.contains(&"resource_history".to_string()));
        assert!(tables.contains(&"search_index".to_string()));
        assert!(tables.contains(&"schema_version".to_string()));
        // The tenant registry (schema v14) is created on a fresh init.
        assert!(tables.contains(&"tenants".to_string()));
    }

    #[test]
    fn test_migration_creates_tenants_table_on_upgrade() {
        // Build a pre-registry schema (no `tenants` table) then upgrade it exactly
        // as `initialize_schema` would for an existing database.
        let conn = Connection::open_in_memory().unwrap();
        create_schema_v1(&conn).unwrap();
        let _ = get_schema_version(&conn).unwrap();
        migrate_v1_to_v2(&conn).unwrap();
        migrate_v2_to_v3(&conn).unwrap();
        migrate_v3_to_v4(&conn).unwrap();
        migrate_v4_to_v5(&conn).unwrap();
        migrate_v5_to_v6(&conn).unwrap();
        migrate_v6_to_v7(&conn).unwrap();
        migrate_v7_to_v8(&conn).unwrap();
        migrate_v8_to_v9(&conn).unwrap();
        migrate_v9_to_v10(&conn).unwrap();
        migrate_v10_to_v11(&conn).unwrap();
        migrate_v11_to_v12(&conn).unwrap();
        migrate_v12_to_v13(&conn).unwrap();
        set_schema_version(&conn, 13).unwrap();

        // No tenants table before the upgrade.
        let before: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='tenants'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(before, 0);

        // The same entry point the server uses on an existing database.
        initialize_schema(&conn).unwrap();

        assert_eq!(get_schema_version(&conn).unwrap(), SCHEMA_VERSION);
        let after: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='tenants'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(after, 1, "the upgrade must create the tenants table");
    }

    #[test]
    fn test_initialize_schema_self_heals_missing_tenants_table() {
        // Simulate a database left at the registry's version by a pre-release
        // build that stamped the version but never created the table (the
        // version-gated migration then can't re-run). initialize_schema restores it.
        let conn = Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();
        conn.execute("DROP TABLE tenants", []).unwrap();
        assert_eq!(get_schema_version(&conn).unwrap(), SCHEMA_VERSION);

        // Re-init (as a server restart would) heals it without a version change.
        initialize_schema(&conn).unwrap();

        let count: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='tenants'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            count, 1,
            "initialize_schema must self-heal the tenants table"
        );
    }

    #[test]
    fn test_schema_version() {
        let conn = Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();

        let version = get_schema_version(&conn).unwrap();
        assert_eq!(version, SCHEMA_VERSION);
    }

    /// Every schema object (`type`, `name`, `tbl_name`, `sql`), sorted, so two
    /// snapshots compare equal only when the schema is byte-for-byte the same.
    /// `sql` is NULL for autoindexes, hence the `Option`.
    fn schema_objects(conn: &Connection) -> Vec<(String, String, String, Option<String>)> {
        let mut stmt = conn
            .prepare("SELECT type, name, tbl_name, sql FROM sqlite_master ORDER BY type, name")
            .unwrap();
        stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
    }

    /// Names of the tables in the database, sorted.
    fn table_names(conn: &Connection) -> Vec<String> {
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
            .unwrap();
        stmt.query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    }

    /// The number of rows in `schema_version` and the SQL literal of the first
    /// stored value (`quote()`), so a TEXT, NULL, REAL or INTEGER value
    /// compares as one string.
    fn stored_version(conn: &Connection) -> (i64, String) {
        conn.query_row(
            "SELECT COUNT(*), (SELECT quote(version) FROM schema_version LIMIT 1) \
             FROM schema_version",
            [],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<String>>(1)?
                        .unwrap_or_else(|| "<no row>".to_string()),
                ))
            },
        )
        .unwrap()
    }

    /// The old unconditional version write (`DELETE` + `INSERT`), for fixtures
    /// that rewind a database to re-run migrations. `set_schema_version` never
    /// lowers the stored value (#2365), so a rewind through it would silently do
    /// nothing and the migration under test would never run.
    fn force_schema_version(conn: &Connection, version: i32) -> StorageResult<()> {
        conn.execute("DELETE FROM schema_version", [])
            .map_err(|e| {
                crate::error::StorageError::Backend(crate::error::BackendError::Internal {
                    backend_name: "sqlite".to_string(),
                    message: format!("Failed to clear schema_version: {}", e),
                    source: None,
                })
            })?;

        conn.execute(
            "INSERT INTO schema_version (version) VALUES (?1)",
            [version],
        )
        .map_err(|e| {
            crate::error::StorageError::Backend(crate::error::BackendError::Internal {
                backend_name: "sqlite".to_string(),
                message: format!("Failed to set schema_version: {}", e),
                source: None,
            })
        })?;

        Ok(())
    }

    /// Asserts `err` is the `BackendError::Internal` that `get_schema_version`
    /// raises for a failed read, carrying a `rusqlite::Error` that is not
    /// `QueryReturnedNoRows` (the one error that means a fresh database), and
    /// that `expect` accepts that `rusqlite::Error`. Returns the message.
    fn assert_schema_version_read_error(
        err: crate::error::StorageError,
        expect: impl FnOnce(&rusqlite::Error) -> bool,
    ) -> String {
        match err {
            crate::error::StorageError::Backend(crate::error::BackendError::Internal {
                backend_name,
                message,
                source,
            }) => {
                assert_eq!(backend_name, "sqlite");
                assert!(
                    message.contains("schema_version"),
                    "message should name the table: {message}"
                );
                let source = source
                    .as_deref()
                    .and_then(|s| s.downcast_ref::<rusqlite::Error>())
                    .expect("the rusqlite error should be kept as the source");
                assert!(
                    !matches!(source, rusqlite::Error::QueryReturnedNoRows),
                    "QueryReturnedNoRows means a fresh database, not a read error"
                );
                assert!(expect(source), "unexpected rusqlite error: {source:?}");
                message
            }
            other => panic!("expected BackendError::Internal, got {other:?}"),
        }
    }

    /// The one case that may still read as version 0: the table exists and has
    /// no row (`QueryReturnedNoRows`), which is what a fresh database is.
    #[test]
    fn get_schema_version_reads_an_empty_table_as_zero() {
        let conn = Connection::open_in_memory().unwrap();

        assert_eq!(get_schema_version(&conn).unwrap(), 0);

        assert_eq!(table_names(&conn), vec!["schema_version".to_string()]);
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM schema_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 0);
    }

    /// Two processes that open the same older file both find no ledger
    /// table. The one that creates it second must take the first one's table
    /// and markers as they are: no error, and no second set of markers.
    #[test]
    fn creating_the_search_index_ledger_second_adds_no_markers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("two-openers.db");
        let first = Connection::open(&path).unwrap();
        initialize_schema(&first).unwrap();
        first
            .execute_batch(
                "INSERT INTO resources (tenant_id, resource_type, id, version_id, data, last_updated)
                 VALUES ('a', 'Patient', '1', '1', x'7b7d', '2026-01-01T00:00:00Z'),
                        ('b', 'Patient', '1', '1', x'7b7d', '2026-01-01T00:00:00Z');
                 DROP TABLE search_index_dirty;",
            )
            .unwrap();
        let second = Connection::open(&path).unwrap();
        // Both looked before either created.
        assert!(!search_index_dirty_table_exists(&first).unwrap());
        assert!(!search_index_dirty_table_exists(&second).unwrap());

        assert_eq!(
            create_and_seed_search_index_dirty_table(&first).unwrap(),
            Some(2)
        );
        assert_eq!(
            create_and_seed_search_index_dirty_table(&second).unwrap(),
            None
        );
        assert!(second.is_autocommit(), "the savepoint is closed");
        ensure_search_index_dirty_table(&second).unwrap();
        initialize_schema(&second).unwrap();

        let markers: Vec<(String, String)> = second
            .prepare("SELECT tenant_id, resource_type FROM search_index_dirty ORDER BY 1")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            markers,
            [
                ("a".to_string(), "*".to_string()),
                ("b".to_string(), "*".to_string())
            ]
        );
    }

    /// #2366: a `schema_version` row that cannot be read as an `i32` must fail
    /// `initialize_schema`, not read as version 0 and run the fresh-schema path
    /// (`create_schema_v1`, `set_schema_version(1)`, the whole migration ladder)
    /// over whatever is in the database.
    #[test]
    fn initialize_schema_refuses_an_unreadable_schema_version() {
        type Expect = fn(&rusqlite::Error) -> bool;
        let invalid_type: Expect = |e| matches!(e, rusqlite::Error::InvalidColumnType(..));
        let out_of_range: Expect = |e| matches!(e, rusqlite::Error::IntegralValueOutOfRange(..));

        // (label, setup, expected `quote(version)`, expected rusqlite error)
        let cases: [(&str, &str, &str, Expect); 4] = [
            (
                "TEXT",
                "CREATE TABLE schema_version (version INTEGER NOT NULL);
                 INSERT INTO schema_version VALUES ('abc')",
                "'abc'",
                invalid_type,
            ),
            (
                // Nullable, so it is created before init: the
                // `CREATE TABLE IF NOT EXISTS` in `get_schema_version` is then
                // a no-op and does not impose `NOT NULL`.
                "NULL",
                "CREATE TABLE schema_version (version INTEGER);
                 INSERT INTO schema_version VALUES (NULL)",
                "NULL",
                invalid_type,
            ),
            (
                // Not 47.0: INTEGER affinity would store that as the integer 47.
                "REAL",
                "CREATE TABLE schema_version (version INTEGER NOT NULL);
                 INSERT INTO schema_version VALUES (47.5)",
                "47.5",
                invalid_type,
            ),
            (
                "out of i32 range",
                "CREATE TABLE schema_version (version INTEGER NOT NULL);
                 INSERT INTO schema_version VALUES (4294967296)",
                "4294967296",
                out_of_range,
            ),
        ];

        for (label, setup, quoted, expect) in cases {
            let conn = Connection::open_in_memory().unwrap();
            conn.execute_batch(setup).unwrap();

            let err = initialize_schema(&conn).expect_err(&format!(
                "{label}: initialize_schema must refuse the database"
            ));
            assert_schema_version_read_error(err, expect);

            // The fresh-schema path did not run: no resources, history, search
            // index, tenants or FTS tables were created ...
            assert_eq!(
                table_names(&conn),
                vec!["schema_version".to_string()],
                "{label}: no table may be created"
            );
            // ... and `set_schema_version(conn, 1)` did not rewrite the row.
            assert_eq!(
                stored_version(&conn),
                (1, quoted.to_string()),
                "{label}: the stored version must be left alone"
            );
            // Reading it directly fails the same way.
            assert!(
                get_schema_version(&conn).is_err(),
                "{label}: get_schema_version must be an error"
            );
        }
    }

    /// The real #2366 scenario: a fully migrated database whose version row
    /// then reads badly must not be re-initialized, re-migrated or re-stamped.
    #[test]
    fn initialize_schema_refuses_an_unreadable_version_on_an_existing_database() {
        let conn = Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();
        let before = schema_objects(&conn);

        // INTEGER affinity cannot convert 'abc', so it is stored as TEXT.
        conn.execute("UPDATE schema_version SET version = 'abc'", [])
            .unwrap();

        let err = initialize_schema(&conn).expect_err("an unreadable version must fail startup");
        assert_schema_version_read_error(err, |e| {
            matches!(e, rusqlite::Error::InvalidColumnType(..))
        });

        assert_eq!(
            schema_objects(&conn),
            before,
            "the schema must not be touched (no ladder replay)"
        );
        assert_eq!(
            stored_version(&conn),
            (1, "'abc'".to_string()),
            "the version must not be rewritten to 1 or {SCHEMA_VERSION}"
        );
    }

    /// A stored 0 or negative version is not a fresh database: no code ever
    /// writes one (the first stamp is 1), and reading it as 0 would run the
    /// fresh-schema path over whatever the database holds. It is the same
    /// refusal as an unreadable value, with no rusqlite error behind it.
    #[test]
    fn initialize_schema_refuses_a_stored_schema_version_below_one() {
        for stored in [0_i32, -1] {
            // A fully migrated database, then its version row is overwritten.
            let conn = Connection::open_in_memory().unwrap();
            initialize_schema(&conn).unwrap();
            let before = schema_objects(&conn);
            conn.execute("UPDATE schema_version SET version = ?1", [stored])
                .unwrap();

            let err = initialize_schema(&conn)
                .expect_err(&format!("{stored}: initialize_schema must refuse it"));
            match err {
                crate::error::StorageError::Backend(crate::error::BackendError::Internal {
                    backend_name,
                    message,
                    source,
                }) => {
                    assert_eq!(backend_name, "sqlite");
                    assert!(
                        message.contains("schema_version") && message.contains("below 1"),
                        "{stored}: message should name the table and the rule: {message}"
                    );
                    assert!(
                        message.contains(&format!("holds {stored},")),
                        "{stored}: message should give the stored value: {message}"
                    );
                    assert!(
                        message.contains("refusing to initialize"),
                        "{stored}: message should say startup refused: {message}"
                    );
                    assert!(source.is_none(), "{stored}: there is no source error");
                }
                other => panic!("{stored}: expected BackendError::Internal, got {other:?}"),
            }

            // Not a fresh-database run, not a ladder replay, no re-stamp.
            assert_eq!(
                schema_objects(&conn),
                before,
                "{stored}: the schema must not be touched"
            );
            assert_eq!(
                stored_version(&conn),
                (1, stored.to_string()),
                "{stored}: the stored version must be left alone"
            );
            assert!(
                get_schema_version(&conn).is_err(),
                "{stored}: get_schema_version must be an error"
            );
        }

        // The same on a database that only has the `schema_version` row and
        // nothing else: the fresh path (`create_schema_v1`) must not run.
        for stored in [0_i32, -1] {
            let conn = Connection::open_in_memory().unwrap();
            conn.execute_batch(&format!(
                "CREATE TABLE schema_version (version INTEGER NOT NULL);
                 INSERT INTO schema_version VALUES ({stored})"
            ))
            .unwrap();

            initialize_schema(&conn).expect_err("a stored version below 1 must fail startup");

            assert_eq!(
                table_names(&conn),
                vec!["schema_version".to_string()],
                "{stored}: no table may be created"
            );
            assert_eq!(stored_version(&conn), (1, stored.to_string()));
        }
    }

    /// A read error that is not a type error: the `schema_version` table has
    /// no `version` column, so `SELECT version` fails to prepare. A busy, locked
    /// or I/O error cannot be forced deterministically here (the preceding
    /// `CREATE TABLE IF NOT EXISTS` would hit the same lock first, and WAL
    /// readers do not get `SQLITE_BUSY`), but it takes the same match arm.
    #[test]
    fn initialize_schema_refuses_a_schema_version_table_without_a_version_column() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_version (v INTEGER NOT NULL);
             INSERT INTO schema_version VALUES (47)",
        )
        .unwrap();

        let err = initialize_schema(&conn).expect_err("a failed read must fail startup");
        let message = assert_schema_version_read_error(err, |e| {
            matches!(
                e,
                rusqlite::Error::SqliteFailure(..) | rusqlite::Error::SqlInputError { .. }
            )
        });
        assert!(
            message.contains("no such column"),
            "the rusqlite error should be in the message: {message}"
        );

        assert_eq!(table_names(&conn), vec!["schema_version".to_string()]);
        let row: (i64, i64) = conn
            .query_row("SELECT COUNT(*), v FROM schema_version", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(row, (1, 47), "the row must be left alone");
    }

    /// A database already at `SCHEMA_VERSION` is initialized again without any
    /// change to its schema or its stored version.
    #[test]
    fn initialize_schema_leaves_a_current_database_unchanged() {
        let conn = Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();
        let before = schema_objects(&conn);

        initialize_schema(&conn).unwrap();

        assert_eq!(schema_objects(&conn), before);
        assert_eq!(get_schema_version(&conn).unwrap(), SCHEMA_VERSION);
        assert_eq!(stored_version(&conn), (1, SCHEMA_VERSION.to_string()));
    }

    /// Asserts `err` is the `BackendError::Internal` that
    /// `newer_schema_error` builds, with no source error, and returns its
    /// message.
    fn newer_schema_message(err: crate::error::StorageError) -> String {
        match err {
            crate::error::StorageError::Backend(crate::error::BackendError::Internal {
                backend_name,
                message,
                source,
            }) => {
                assert_eq!(backend_name, "sqlite");
                assert!(source.is_none(), "there is no source error");
                message
            }
            other => panic!("expected BackendError::Internal, got {other:?}"),
        }
    }

    /// #2365: a database that records a newer `schema_version` than this build
    /// is refused before anything is written. The refused steps are the ones
    /// that would change a database a newer HFS upgraded: the version row, the
    /// tenant registry self-heal, and the search-index self-heal, which drops
    /// and rebuilds a covering index whose shape differs from this build's.
    #[test]
    fn initialize_schema_refuses_a_newer_schema_version() {
        for newer in [SCHEMA_VERSION + 1, i32::MAX] {
            let conn = Connection::open_in_memory().unwrap();
            initialize_schema(&conn).unwrap();
            // One probe per step that must not run: `ensure_tenants_table`
            // would recreate `tenants`, `ensure_search_value_indexes` would
            // recreate `idx_search_string`, and would drop and rebuild
            // `idx_search_token` in its pre-v46 non-covering shape.
            conn.execute_batch(
                "DROP TABLE tenants;
                 DROP INDEX idx_search_string;
                 DROP INDEX idx_search_token;
                 CREATE INDEX idx_search_token ON search_index(tenant_id, resource_type, param_name, value_token_system, value_token_code) WHERE value_token_system IS NOT NULL OR value_token_code IS NOT NULL;",
            )
            .unwrap();
            conn.execute("UPDATE schema_version SET version = ?1", [newer])
                .unwrap();
            let before = schema_objects(&conn);

            for attempt in 1..=2 {
                let err = initialize_schema(&conn).expect_err(&format!(
                    "{newer}, attempt {attempt}: a newer database must be refused"
                ));
                let message = newer_schema_message(err);
                for expected in [
                    "SQLite database ':memory:'".to_string(),
                    format!("has schema_version {newer}"),
                    format!("newer than the {SCHEMA_VERSION} this HFS build supports"),
                    "written by a newer HFS".to_string(),
                    "The schema was not changed".to_string(),
                ] {
                    assert!(
                        message.contains(&expected),
                        "{newer}: message should contain {expected:?}: {message}"
                    );
                }

                // No migration, no tenants table, no index created, dropped or
                // reshaped ...
                assert_eq!(
                    schema_objects(&conn),
                    before,
                    "{newer}, attempt {attempt}: the schema must not be touched"
                );
                // ... and the recorded version is neither lowered nor rewritten.
                assert_eq!(
                    stored_version(&conn),
                    (1, newer.to_string()),
                    "{newer}, attempt {attempt}: the stored version must be left alone"
                );
            }

            // Positive control: the probes are sensitive. Once the version is
            // one this build supports, the same startup does repair them.
            force_schema_version(&conn, SCHEMA_VERSION).unwrap();
            initialize_schema(&conn).unwrap();
            assert_ne!(
                schema_objects(&conn),
                before,
                "{newer}: the probes are inert"
            );
            assert!(table_names(&conn).contains(&"tenants".to_string()));
            let sql_of = |name: &str| -> Option<String> {
                conn.query_row(
                    "SELECT sql FROM sqlite_master WHERE type='index' AND name=?1",
                    [name],
                    |r| r.get(0),
                )
                .optional()
                .unwrap()
            };
            assert!(sql_of("idx_search_string").is_some());
            let canonical = SEARCH_VALUE_INDEXES
                .iter()
                .find(|(name, _)| *name == "idx_search_token")
                .map(|(_, sql)| normalise_index_sql(sql))
                .unwrap();
            assert_eq!(
                normalise_index_sql(&sql_of("idx_search_token").unwrap()),
                canonical
            );
        }

        // A database that holds only a `schema_version` row: nothing is created
        // beside it (before #2365 `ensure_tenants_table` made `tenants` here).
        let newer = SCHEMA_VERSION + 1;
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE schema_version (version INTEGER NOT NULL);
             INSERT INTO schema_version VALUES ({newer})"
        ))
        .unwrap();

        let err = initialize_schema(&conn).expect_err("a newer database must be refused");
        let message = newer_schema_message(err);
        assert!(
            message.contains(&format!("has schema_version {newer}")),
            "{message}"
        );
        assert_eq!(table_names(&conn), vec!["schema_version".to_string()]);
        assert_eq!(stored_version(&conn), (1, newer.to_string()));
    }

    /// #2365: a legacy `schema_version` table can hold more than one row (the
    /// old DELETE + INSERT write left several after interleaved starts). The
    /// newer-schema refusal must look at the highest row, not at whichever row
    /// comes first in rowid order, or a newer database behind a lower row would
    /// pass the check and have its startup steps run on it.
    #[test]
    fn initialize_schema_refuses_a_newer_schema_version_behind_a_lower_row() {
        let newer = SCHEMA_VERSION + 1;
        let conn = Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();
        // The same probe as `initialize_schema_refuses_a_newer_schema_version`:
        // `ensure_tenants_table` would recreate `tenants` if it ran.
        conn.execute_batch("DROP TABLE tenants").unwrap();
        // The lower row is inserted first, so rowid order is `[SCHEMA_VERSION,
        // SCHEMA_VERSION + 1]` and a read without an ORDER BY returns the lower.
        conn.execute_batch(&format!(
            "DELETE FROM schema_version;
             INSERT INTO schema_version VALUES ({SCHEMA_VERSION});
             INSERT INTO schema_version VALUES ({newer})"
        ))
        .unwrap();
        let all_rows = |conn: &Connection| -> Vec<String> {
            conn.prepare("SELECT quote(version) FROM schema_version ORDER BY rowid")
                .unwrap()
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        let rows = vec![SCHEMA_VERSION.to_string(), newer.to_string()];
        assert_eq!(
            all_rows(&conn),
            rows,
            "the fixture holds the lower row first in rowid order"
        );
        let before = schema_objects(&conn);

        for attempt in 1..=2 {
            let err = initialize_schema(&conn).expect_err(&format!(
                "attempt {attempt}: a newer database behind a lower row must be refused"
            ));
            let message = newer_schema_message(err);
            assert!(
                message.contains(&format!("has schema_version {newer}")),
                "attempt {attempt}: {message}"
            );
            assert_eq!(
                schema_objects(&conn),
                before,
                "attempt {attempt}: the schema must not be touched"
            );
            assert_eq!(
                all_rows(&conn),
                rows,
                "attempt {attempt}: both rows must be left alone"
            );
        }
    }

    /// #2365: the version write never lowers the stored value and never adds a
    /// row to a non-empty table.
    #[test]
    fn set_schema_version_never_lowers_and_never_adds_a_row() {
        // (a) The first stamp of a fresh database goes into the empty table.
        let conn = Connection::open_in_memory().unwrap();
        assert_eq!(get_schema_version(&conn).unwrap(), 0);
        set_schema_version(&conn, 1).unwrap();
        assert_eq!(stored_version(&conn), (1, "1".to_string()));

        // (b) On an initialized database a lower or equal value is a no-op, and
        // a higher one raises the single row.
        let conn = Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();
        let current = (1, SCHEMA_VERSION.to_string());
        set_schema_version(&conn, 10).unwrap();
        assert_eq!(stored_version(&conn), current);
        set_schema_version(&conn, SCHEMA_VERSION).unwrap();
        assert_eq!(stored_version(&conn), current);
        set_schema_version(&conn, SCHEMA_VERSION + 1).unwrap();
        assert_eq!(stored_version(&conn), (1, (SCHEMA_VERSION + 1).to_string()));
        set_schema_version(&conn, SCHEMA_VERSION).unwrap();
        assert_eq!(stored_version(&conn), (1, (SCHEMA_VERSION + 1).to_string()));

        // (c) A legacy table with two rows (two interleaved old-binary starts,
        // or a manual edit): every lower row is raised and no row is added.
        let conn = Connection::open_in_memory().unwrap();
        assert_eq!(get_schema_version(&conn).unwrap(), 0);
        conn.execute_batch(
            "INSERT INTO schema_version VALUES (3); INSERT INTO schema_version VALUES (5)",
        )
        .unwrap();
        set_schema_version(&conn, 4).unwrap();
        let mut versions: Vec<i32> = conn
            .prepare("SELECT version FROM schema_version ORDER BY version")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        versions.sort_unstable();
        assert_eq!(versions, vec![4, 5]);
    }

    /// The startup error names the database and both versions, and its whole
    /// text is pinned: it is worded as on MongoDB (#2352) and PostgreSQL
    /// (#2367).
    #[test]
    fn newer_schema_error_names_the_database_and_both_versions() {
        let err = newer_schema_error("/data/fhir.db", 48, 47);
        let rendered = err.to_string();
        let message = newer_schema_message(err);

        assert_eq!(
            message,
            "SQLite database '/data/fhir.db' has schema_version 48, newer than the 47 this \
             HFS build supports: the database was written by a newer HFS. The schema was not \
             changed; run an HFS release that supports schema version 48 or later."
        );
        assert!(
            rendered.contains(&message),
            "the Display text should carry the message: {rendered}"
        );
    }

    /// v41 -> v42: the old-shape quantity/token indexes are rebuilt with
    /// `resource_key`, the covering composite index is added, and a replay is a
    /// no-op. A subquery over the new indexes must be answered covering.
    #[test]
    fn migrate_v41_to_v42_makes_value_indexes_covering() {
        let conn = Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();
        conn.execute_batch(
            "DROP INDEX idx_search_quantity;
             DROP INDEX idx_search_token;
             DROP INDEX idx_search_composite_cov;
             CREATE INDEX idx_search_quantity ON search_index(tenant_id, resource_type, param_name, value_quantity_value, value_quantity_unit) WHERE value_quantity_value IS NOT NULL;
             CREATE INDEX idx_search_token ON search_index(tenant_id, resource_type, param_name, value_token_system, value_token_code) WHERE value_token_system IS NOT NULL OR value_token_code IS NOT NULL;",
        )
        .unwrap();
        force_schema_version(&conn, 41).unwrap();
        initialize_schema(&conn).unwrap();
        assert_eq!(get_schema_version(&conn).unwrap(), SCHEMA_VERSION);
        let sql_of = |name: &str| -> String {
            conn.query_row(
                "SELECT sql FROM sqlite_master WHERE type='index' AND name=?1",
                [name],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert!(sql_of("idx_search_quantity").contains("value_quantity_unit, resource_key)"));
        assert!(
            sql_of("idx_search_token")
                .contains("value_token_code, resource_key, value_token_system")
        );
        assert!(
            sql_of("idx_search_composite_cov")
                .contains("param_name, resource_key, composite_group")
        );
        // The quantity subquery is covering.
        let plan: Vec<String> = conn
            .prepare(
                "EXPLAIN QUERY PLAN SELECT resource_key FROM search_index WHERE tenant_id = ?1 \
                 AND resource_type = ?2 AND param_name = 'value-quantity' AND value_quantity_value > 100",
            )
            .unwrap()
            .query_map(["t", "Observation"], |r| r.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert!(
            plan.iter()
                .any(|l| l.contains("COVERING INDEX idx_search_quantity")),
            "plan: {plan:?}"
        );
        // Replay is a no-op.
        migrate_v41_to_v42(&conn).unwrap();
    }

    /// v46 -> v47 indexes `bulk_submissions(updated_at)`; a replay is a no-op.
    #[test]
    fn migrate_v46_to_v47_indexes_submission_updated_at() {
        let conn = Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();
        conn.execute("DROP INDEX idx_bulk_submissions_updated_at", [])
            .unwrap();
        force_schema_version(&conn, 46).unwrap();
        initialize_schema(&conn).unwrap();
        assert_eq!(get_schema_version(&conn).unwrap(), SCHEMA_VERSION);
        let count = |c: &Connection| -> i64 {
            c.query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='index' AND name='idx_bulk_submissions_updated_at'",
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(count(&conn), 1);
        // A replay is a no-op.
        migrate_v46_to_v47(&conn).unwrap();
        assert_eq!(count(&conn), 1);
    }

    /// v48 -> v49 adds the quantity upper bound columns, backfills
    /// `high = value` (raw and canonical) for existing quantity rows, leaves
    /// non-quantity rows NULL, and builds the high-leading and Range-only indexes (#2602).
    #[test]
    fn migrate_v48_to_v49_backfills_quantity_high() {
        let conn = Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        conn.execute("DROP INDEX idx_search_quantity_high", [])
            .unwrap();
        conn.execute("DROP INDEX idx_search_quantity_canonical_high", [])
            .unwrap();
        conn.execute("DROP INDEX idx_search_quantity_range", [])
            .unwrap();
        conn.execute("DROP INDEX idx_search_quantity_canonical_range", [])
            .unwrap();
        conn.execute(
            "ALTER TABLE search_index DROP COLUMN value_quantity_high",
            [],
        )
        .unwrap();
        conn.execute(
            "ALTER TABLE search_index DROP COLUMN value_quantity_canonical_high",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO search_index (tenant_id, resource_type, resource_id, param_name,
                 value_quantity_value, value_quantity_canonical_value)
             VALUES ('t', 'Observation', 'q1', 'value-quantity', 5.0, 5000.0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO search_index (tenant_id, resource_type, resource_id, param_name, value_string)
             VALUES ('t', 'Patient', 'p1', 'family', 'x')",
            [],
        )
        .unwrap();
        force_schema_version(&conn, 48).unwrap();
        initialize_schema(&conn).unwrap();
        assert_eq!(get_schema_version(&conn).unwrap(), SCHEMA_VERSION);
        let high: (Option<f64>, Option<f64>) = conn
            .query_row(
                "SELECT value_quantity_high, value_quantity_canonical_high
                   FROM search_index WHERE resource_id = 'q1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(high, (Some(5.0), Some(5000.0)));
        let none: Option<f64> = conn
            .query_row(
                "SELECT value_quantity_high FROM search_index WHERE resource_id = 'p1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(none, None);
        let index_count: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='index'
                   AND name IN ('idx_search_quantity_high', 'idx_search_quantity_canonical_high',
                                'idx_search_quantity_range', 'idx_search_quantity_canonical_range')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(index_count, 4);
        // The Range-only indexes hold no row of a database that never indexed
        // a Range: every migrated row is a point.
        for index in [
            "idx_search_quantity_range",
            "idx_search_quantity_canonical_range",
        ] {
            let sql: String = conn
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE name = ?1",
                    [index],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(sql.contains("WHERE value_quantity_"), "{sql}");
            assert!(sql.contains("_high > value_quantity_"), "{sql}");
        }
        // A replay is a no-op.
        migrate_v48_to_v49(&conn).unwrap();
    }

    /// v47 -> v48 adds `value_reference_target`, backfills it for absolute
    /// http(s) references only (stripping `_history`), indexes it, and a
    /// replay is a no-op.
    #[test]
    fn migrate_v47_to_v48_backfills_absolute_reference_targets() {
        let conn = Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        conn.execute("DROP INDEX idx_search_reference_target", [])
            .unwrap();
        conn.execute(
            "ALTER TABLE search_index DROP COLUMN value_reference_target",
            [],
        )
        .unwrap();
        for (i, reference) in [
            "Patient/rel",
            "http://example.org/fhir/Patient/p1",
            "https://h/r4/Patient/p2/_history/2",
        ]
        .iter()
        .enumerate()
        {
            conn.execute(
                "INSERT INTO search_index (tenant_id, resource_type, resource_id, param_name, value_reference)
                 VALUES ('t', 'Observation', ?1, 'subject', ?2)",
                rusqlite::params![format!("o{i}"), reference],
            )
            .unwrap();
        }
        force_schema_version(&conn, 47).unwrap();
        initialize_schema(&conn).unwrap();
        assert_eq!(get_schema_version(&conn).unwrap(), SCHEMA_VERSION);
        let targets = |c: &Connection| -> Vec<Option<String>> {
            c.prepare("SELECT value_reference_target FROM search_index ORDER BY resource_id")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        let expected = vec![
            None,
            Some("Patient/p1".to_string()),
            Some("Patient/p2".to_string()),
        ];
        assert_eq!(targets(&conn), expected);
        let index_count: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='index' AND name='idx_search_reference_target'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(index_count, 1);
        // A replay is a no-op.
        migrate_v47_to_v48(&conn).unwrap();
        assert_eq!(targets(&conn), expected);
    }

    /// v45 -> v46 drops the two extra code-first indexes of the earlier
    /// v43/v44, rebuilds `idx_search_token` code-first, and a replay is a
    /// no-op. The searches the reshape serves seek it: a bare code, a
    /// `system|code`, and the token half of a token+quantity composite paired
    /// from the index alone with the `EXISTS` form seeking `(code,
    /// resource_key)`; a bare `system|` still answers from the index range.
    #[test]
    fn migrate_v45_to_v46_reshapes_the_token_index_code_first() {
        let conn = Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();
        // A v45 database as the earlier branch left it.
        conn.execute_batch(
            "DROP INDEX idx_search_token;
             CREATE INDEX idx_search_token ON search_index(tenant_id, resource_type, param_name, value_token_system, value_token_code, resource_key) WHERE value_token_system IS NOT NULL OR value_token_code IS NOT NULL;
             CREATE INDEX idx_search_composite_code ON search_index(tenant_id, resource_type, param_name, value_token_code, resource_key, composite_group, value_token_system) WHERE composite_group IS NOT NULL AND is_contained = 0 AND value_token_code IS NOT NULL;
             CREATE INDEX idx_search_token_code ON search_index(tenant_id, resource_type, param_name, value_token_code, value_token_system, resource_key) WHERE value_token_code IS NOT NULL;",
        )
        .unwrap();
        force_schema_version(&conn, 45).unwrap();
        initialize_schema(&conn).unwrap();
        assert_eq!(get_schema_version(&conn).unwrap(), SCHEMA_VERSION);
        let exists = |name: &str| -> bool {
            conn.query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='index' AND name=?1",
                [name],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
                == 1
        };
        assert!(!exists("idx_search_composite_code") && !exists("idx_search_token_code"));
        let (sql, rowid) = index_sql_and_rowid(&conn, "idx_search_token");
        assert!(
            sql.contains("param_name, value_token_code, resource_key, value_token_system, composite_group, is_contained)"),
            "{sql}"
        );
        // A replay leaves the rebuilt index alone.
        migrate_v45_to_v46(&conn).unwrap();
        assert_eq!(index_sql_and_rowid(&conn, "idx_search_token").1, rowid);

        let plan_of = |sql: &str| -> String {
            conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map([], |r| r.get::<_, String>(3))
                .unwrap()
                .map(|r| r.unwrap())
                .collect::<Vec<_>>()
                .join(" | ")
        };
        let membership = |predicate: &str| {
            plan_of(&format!(
                "SELECT resource_key FROM search_index WHERE tenant_id = 't' \
                 AND resource_type = 'Observation' AND param_name = 'code' AND {predicate}"
            ))
        };
        for predicate in [
            "value_token_code = '8302-2'",
            "value_token_system IN ('http://loinc.org', 'x') AND value_token_code = '8302-2'",
            "(value_token_system IS NULL OR value_token_system IN ('', 'x')) AND value_token_code = '8302-2'",
        ] {
            let plan = membership(predicate);
            assert!(
                plan.contains("COVERING INDEX idx_search_token (tenant_id=? AND resource_type=? AND param_name=? AND value_token_code=?"),
                "{predicate}: {plan}"
            );
        }
        // A bare `system|` has no seek on the system any more, but the index
        // still answers it, covering.
        let system_only = membership("value_token_system = 'http://loinc.org'");
        assert!(
            system_only.contains("COVERING INDEX idx_search_token"),
            "{system_only}"
        );
        // The code-first pairing of a token+quantity composite: the token
        // rows seek the index by code, each pairs with its quantity row of the
        // same group through the covering composite index, and the
        // `EXISTS` form probes `(code, resource_key)`.
        let pairing = "c.tenant_id = 't' AND c.resource_type = 'Observation' AND c.param_name = 'code-value-quantity' \
             AND c.is_contained = 0 AND c.composite_group IS NOT NULL AND c.value_token_code IS NOT NULL \
             AND (value_token_code = '8302-2') AND EXISTS (SELECT 1 FROM search_index AS q \
             INDEXED BY idx_search_composite_cov WHERE q.tenant_id = 't' AND q.resource_type = 'Observation' \
             AND q.param_name = 'code-value-quantity' AND q.resource_key = c.resource_key \
             AND q.composite_group = c.composite_group AND q.composite_group IS NOT NULL \
             AND q.is_contained = 0 AND (value_quantity_value > 5))";
        let rows = plan_of(&format!(
            "SELECT c.resource_key FROM search_index AS c INDEXED BY idx_search_token WHERE {pairing}"
        ));
        assert!(
            rows.contains("SEARCH c USING COVERING INDEX idx_search_token (tenant_id=? AND resource_type=? AND param_name=? AND value_token_code=?)"),
            "{rows}"
        );
        let window = plan_of(&format!(
            "SELECT 1 FROM resources AS w WHERE EXISTS (SELECT 1 FROM search_index AS c \
             INDEXED BY idx_search_token WHERE c.resource_key = w.rowid AND {pairing})"
        ));
        assert!(
            window.contains("USING COVERING INDEX idx_search_token (tenant_id=? AND resource_type=? AND param_name=? AND value_token_code=? AND resource_key=?)"),
            "{window}"
        );
    }

    /// v42 -> v43 and v43 -> v44 build nothing any more: the indexes they
    /// used to build are superseded by v46, which drops them when present.
    #[test]
    fn migrate_v43_and_v44_build_no_index() {
        let conn = Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();
        let count = |conn: &Connection| -> i64 {
            conn.query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='index'",
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        let before = count(&conn);
        migrate_v42_to_v43(&conn).unwrap();
        migrate_v43_to_v44(&conn).unwrap();
        assert_eq!(count(&conn), before);
    }

    /// v44 -> v45 drops the two exact-prefix indexes and nothing else; the
    /// lookups they served seek the primary keys. A same-named index of
    /// another shape is left alone, and a replay is a no-op.
    #[test]
    fn migrate_v44_to_v45_drops_the_prefix_indexes() {
        let conn = Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();
        let exists = |name: &str| -> bool {
            conn.query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='index' AND name=?1",
                [name],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
                == 1
        };
        assert!(!exists("idx_resources_type") && !exists("idx_history_resource"));
        // An older database has them; the ladder drops them.
        conn.execute_batch(
            "CREATE INDEX idx_resources_type ON resources(tenant_id, resource_type);
             CREATE INDEX idx_history_resource ON resource_history(tenant_id, resource_type, id);",
        )
        .unwrap();
        force_schema_version(&conn, 44).unwrap();
        initialize_schema(&conn).unwrap();
        assert!(!exists("idx_resources_type") && !exists("idx_history_resource"));
        // Other shapes under the same names survive.
        conn.execute_batch(
            "CREATE INDEX idx_resources_type ON resources(tenant_id, resource_type, id);",
        )
        .unwrap();
        migrate_v44_to_v45(&conn).unwrap();
        assert!(exists("idx_resources_type"));
        conn.execute_batch("DROP INDEX idx_resources_type").unwrap();
        migrate_v44_to_v45(&conn).unwrap();
        // The lookups they served use the primary keys.
        let plan_of = |sql: &str| -> String {
            conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map([], |r| r.get::<_, String>(3))
                .unwrap()
                .map(|r| r.unwrap())
                .collect::<Vec<_>>()
                .join(" | ")
        };
        let resources =
            plan_of("SELECT id FROM resources WHERE tenant_id = 't' AND resource_type = 'Patient'");
        assert!(
            resources.contains("sqlite_autoindex_resources_1")
                || resources.contains("idx_resources_reindex"),
            "{resources}"
        );
        let history = plan_of(
            "SELECT version_id FROM resource_history WHERE tenant_id = 't' AND resource_type = 'Patient' AND id = 'x'",
        );
        assert!(
            history.contains("sqlite_autoindex_resource_history_1"),
            "{history}"
        );
    }

    fn index_sql_and_rowid(conn: &Connection, name: &str) -> (String, i64) {
        conn.query_row(
            "SELECT sql, rowid FROM sqlite_master WHERE type='index' AND name=?1",
            [name],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    }

    /// An old-shape index left at v42 (rollback to a v41 binary, out-of-band
    /// step) is detected and rebuilt covering by the startup self-repair; a
    /// second pass changes nothing.
    #[test]
    #[tracing_test::traced_test]
    fn startup_repair_rebuilds_stale_non_covering_index() {
        let conn = Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();
        conn.execute_batch(
            "DROP INDEX idx_search_quantity;
             CREATE INDEX idx_search_quantity ON search_index(tenant_id, resource_type, param_name, value_quantity_value, value_quantity_unit) WHERE value_quantity_value IS NOT NULL;",
        )
        .unwrap();
        assert!(
            !index_sql_and_rowid(&conn, "idx_search_quantity")
                .0
                .contains("resource_key")
        );

        initialize_schema(&conn).unwrap();
        let (sql, rowid) = index_sql_and_rowid(&conn, "idx_search_quantity");
        assert!(sql.contains("resource_key"), "sql: {sql}");
        assert!(logs_contain("stale (non-covering) shape"));
        let plan: Vec<String> = conn
            .prepare(
                "EXPLAIN QUERY PLAN SELECT resource_key FROM search_index WHERE tenant_id = ?1 \
                 AND resource_type = ?2 AND param_name = 'value-quantity' AND value_quantity_value > 100",
            )
            .unwrap()
            .query_map(["t", "Observation"], |r| r.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert!(
            plan.iter()
                .any(|l| l.contains("COVERING INDEX idx_search_quantity")),
            "plan: {plan:?}"
        );

        // Idempotent: nothing rebuilt, the sqlite_master entry is untouched.
        assert_eq!(ensure_search_value_indexes(&conn).unwrap(), 0);
        initialize_schema(&conn).unwrap();
        assert_eq!(
            index_sql_and_rowid(&conn, "idx_search_quantity"),
            (sql, rowid)
        );
    }

    #[test]
    fn composite_slot_migration_preserves_legacy_rows_and_replays() {
        let conn = Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();
        assert!(
            table_columns(&conn, "search_index")
                .unwrap()
                .contains(&"composite_slot".to_string())
        );
        conn.execute_batch(
            "DROP INDEX idx_search_composite_legacy;
             DROP INDEX idx_search_contained_composite_legacy;
             DROP INDEX idx_search_composite_cov;
             ALTER TABLE search_index DROP COLUMN composite_slot;
             PRAGMA foreign_keys = OFF;
             INSERT INTO search_index (tenant_id, resource_type, resource_id, param_name,
                 composite_group, value_token_code)
             VALUES ('t', 'Observation', 'old', 'pair', 7, 'A');",
        )
        .unwrap();
        force_schema_version(&conn, 37).unwrap();
        initialize_schema(&conn).unwrap();
        let row: (i64, String, Option<i64>) = conn.query_row(
            "SELECT composite_group, value_token_code, composite_slot FROM search_index WHERE resource_id = 'old'",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
        assert_eq!(row, (7, "A".into(), None));
        conn.execute(
            "UPDATE search_index SET composite_slot = 2 WHERE resource_id = 'old'",
            [],
        )
        .unwrap();
        migrate_v37_to_v38(&conn).unwrap();
        initialize_schema(&conn).unwrap();
        assert_eq!(
            conn.query_row("SELECT composite_slot FROM search_index", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert_eq!(get_schema_version(&conn).unwrap(), SCHEMA_VERSION);
        for name in [
            "idx_search_composite_legacy",
            "idx_search_contained_composite_legacy",
        ] {
            let definition: String = conn
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE name = ?1",
                    [name],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(definition.contains("composite_group IS NOT NULL AND composite_slot IS NULL"));
        }
    }

    #[test]
    fn test_schema_idempotent() {
        let conn = Connection::open_in_memory().unwrap();

        // Initialize twice - should not fail
        initialize_schema(&conn).unwrap();
        initialize_schema(&conn).unwrap();

        let version = get_schema_version(&conn).unwrap();
        assert_eq!(version, SCHEMA_VERSION);
    }

    /// The index layout the write path pays for on every `search_index` row
    /// (#947). Two properties, both load-bearing:
    ///
    /// * `idx_search_resource` is gone (v21). It was a strict leftmost prefix
    ///   of `idx_search_composite`, so it answered no query that index cannot
    ///   while charging every row a second b-tree insertion.
    /// * The three indexes rebuilt in v22 are partial. A full index over a
    ///   column almost every row leaves NULL takes an entry per row for
    ///   nothing.
    ///
    /// `idx_search_string_folded` joined the partial set in v28; the
    /// `LIKE`-shaped searches that used to depend on it being full now carry
    /// their own `IS NOT NULL` (see [`migrate_v27_to_v28`]).
    ///
    /// In v31 (#945) the composite index swapped the 36-byte `resource_id` UUID
    /// for the integer `resource_key` (see [`migrate_v30_to_v31`]).
    #[test]
    fn search_index_carries_no_redundant_or_full_value_indexes() {
        let conn = Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();

        let index_sql = |name: &str| -> Option<String> {
            conn.query_row(
                "SELECT sql FROM sqlite_master WHERE type='index' AND name=?1",
                [name],
                |row| row.get::<_, Option<String>>(0),
            )
            .ok()
            .flatten()
        };

        assert!(
            index_sql("idx_search_resource").is_none(),
            "idx_search_resource is a prefix of idx_search_composite and must not be recreated"
        );
        assert!(
            index_sql("idx_search_composite")
                .expect("composite index")
                .contains("resource_key"),
            "idx_search_composite must carry the integer resource_key (v31, #945), \
             not the resource_id UUID it replaced"
        );

        for (name, predicate) in [
            (
                "idx_search_string_folded",
                "value_string_folded IS NOT NULL",
            ),
            (
                "idx_search_reference_display",
                "value_reference_display IS NOT NULL",
            ),
            (
                "idx_search_quantity_canonical",
                "value_quantity_canonical_value IS NOT NULL",
            ),
            ("idx_search_contained", "is_contained = 1"),
        ] {
            let sql = index_sql(name).unwrap_or_else(|| panic!("{name} must exist"));
            assert!(
                sql.contains(predicate),
                "{name} must be partial on `{predicate}`, got: {sql}"
            );
        }
    }

    /// Delete-by-resource must seek `idx_search_composite`, never full-scan
    /// `search_index`. The composite leads with `(tenant_id, resource_type,
    /// resource_key, …)`, so the DELETE has to carry the `tenant_id` /
    /// `resource_type` equality prefix; a predicate on `resource_key` alone
    /// scans the whole table — O(rows) on every resource UPDATE and re-index
    /// (#1197). This guards against dropping the prefix again.
    #[test]
    fn delete_by_resource_key_seeks_the_composite_index() {
        let conn = Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();
        let plan: Vec<String> = conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 DELETE FROM search_index
                  WHERE tenant_id = ?1 AND resource_type = ?2
                    AND resource_key = (
                        SELECT rowid FROM resources
                         WHERE tenant_id = ?1 AND resource_type = ?2 AND id = ?3
                    )",
            )
            .unwrap()
            .query_map(["t1", "Patient", "p1"], |r| r.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        let joined = plan.join(" | ");
        assert!(
            joined.contains("idx_search_composite"),
            "delete-by-resource must seek idx_search_composite; plan was: {joined}"
        );
        assert!(
            !joined.contains("SCAN search_index"),
            "delete-by-resource must not full-scan search_index; plan was: {joined}"
        );
    }

    /// The canonical value-index list must be exactly what a fresh schema
    /// carries, name and definition alike — it is what a bulk index rebuild
    /// recreates and what startup self-heals from, so drift here would
    /// silently change the indexes of a database that went through either.
    #[test]
    fn search_value_indexes_match_the_fresh_schema() {
        let conn = Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();
        let normalise = |sql: &str| {
            sql.replace("IF NOT EXISTS ", "")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        };
        let mut actual: Vec<(String, String)> = conn
            .prepare(
                "SELECT name, sql FROM sqlite_master
                 WHERE type = 'index' AND tbl_name = 'search_index' AND name != 'idx_search_composite'",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .map(|(n, s)| (n, normalise(&s)))
            .collect();
        actual.sort();
        let mut expected: Vec<(String, String)> = SEARCH_VALUE_INDEXES
            .iter()
            .map(|(n, s)| (n.to_string(), normalise(s)))
            .collect();
        expected.sort();
        assert_eq!(actual, expected);

        // Drop, then self-heal: every entry comes back, and a second pass
        // finds nothing to do.
        drop_search_value_indexes(&conn).unwrap();
        assert_eq!(
            ensure_search_value_indexes(&conn).unwrap(),
            SEARCH_VALUE_INDEXES.len()
        );
        assert_eq!(ensure_search_value_indexes(&conn).unwrap(), 0);
    }

    /// The bulk index rebuild drops a named subset of the value indexes;
    /// the kept ones and `idx_search_composite` never leave, and the
    /// startup self-heal brings exactly the dropped subset back.
    #[test]
    fn bulk_rebuild_drops_only_the_large_value_indexes() {
        let conn = Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();
        let names = |conn: &Connection| -> Vec<String> {
            let mut stmt = conn
                .prepare(
                    "SELECT name FROM sqlite_master \
                     WHERE type = 'index' AND tbl_name = 'search_index' ORDER BY name",
                )
                .unwrap();
            stmt.query_map([], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        for name in BULK_REBUILD_DROPPED_INDEXES {
            assert!(
                SEARCH_VALUE_INDEXES.iter().any(|(n, _)| *n == name),
                "{name} is not a search_index value index"
            );
        }

        let before = names(&conn);
        assert_eq!(
            drop_bulk_rebuild_indexes(&conn).unwrap(),
            BULK_REBUILD_DROPPED_INDEXES.len()
        );
        let during = names(&conn);
        assert_eq!(
            during.len(),
            before.len() - BULK_REBUILD_DROPPED_INDEXES.len()
        );
        for name in BULK_REBUILD_DROPPED_INDEXES {
            assert!(!during.iter().any(|n| n == name), "{name} still present");
        }
        for (name, _) in SEARCH_VALUE_INDEXES {
            if !BULK_REBUILD_DROPPED_INDEXES.contains(&name) {
                assert!(during.iter().any(|n| n == name), "{name} was dropped");
            }
        }
        assert!(during.iter().any(|n| n == "idx_search_composite"));

        // Dropping again finds nothing; the self-heal recreates exactly the
        // subset and nothing else.
        assert_eq!(drop_bulk_rebuild_indexes(&conn).unwrap(), 0);
        assert_eq!(
            ensure_search_value_indexes(&conn).unwrap(),
            BULK_REBUILD_DROPPED_INDEXES.len()
        );
        assert_eq!(names(&conn), before);
    }

    /// A database upgraded through the ladder must end up with exactly the
    /// index set a fresh one gets — otherwise a long-lived server keeps paying
    /// for indexes new installs no longer create.
    /// #1961: upgrading an existing database logs the migration at `info` —
    /// a start line, one line per step with its duration, and a finish line —
    /// while creating a fresh database stays quiet.
    #[test]
    #[tracing_test::traced_test]
    fn upgrading_an_existing_database_logs_the_migration() {
        let conn = Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();
        assert!(!logs_contain("Migrating the SQLite schema"));
        assert!(!logs_contain("SQLite schema migration step applied"));

        force_schema_version(&conn, SCHEMA_VERSION - 1).unwrap();
        initialize_schema(&conn).unwrap();
        assert_eq!(get_schema_version(&conn).unwrap(), SCHEMA_VERSION);
        assert!(logs_contain("Migrating the SQLite schema"));
        assert!(logs_contain("SQLite schema migration step applied"));
        assert!(logs_contain("SQLite schema migrated"));
        assert!(logs_contain("elapsed_ms"));
    }

    #[test]
    fn upgraded_database_has_the_same_search_index_indexes_as_a_fresh_one() {
        let index_set = |conn: &Connection| -> Vec<(String, Option<String>)> {
            let mut stmt = conn
                .prepare(
                    "SELECT name, sql FROM sqlite_master
                     WHERE type='index' AND tbl_name='search_index' ORDER BY name",
                )
                .unwrap();
            let rows: Vec<(String, Option<String>)> = stmt
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .filter_map(|r| r.ok())
                .collect();
            rows
        };

        let fresh = Connection::open_in_memory().unwrap();
        initialize_schema(&fresh).unwrap();

        let upgraded = Connection::open_in_memory().unwrap();
        create_schema_v1(&upgraded).unwrap();
        // Creates the version table, as `initialize_schema` would.
        let _ = get_schema_version(&upgraded).unwrap();
        set_schema_version(&upgraded, 1).unwrap();
        initialize_schema(&upgraded).unwrap();

        assert_eq!(index_set(&fresh), index_set(&upgraded));
    }

    /// #959: the dashboard's live-resource counts must be answerable from an
    /// index alone. `idx_resources_type` on `(tenant_id, resource_type)` has no
    /// `is_deleted`, so SQLite had to visit every matching table row just to
    /// test `is_deleted = 0` — ~30 s to render `/ui` over 6M resources.
    ///
    /// The column order of the v24 index is the whole point, so it is asserted
    /// exactly: `tenant_id` and `is_deleted` are equality-matched and form the
    /// probed prefix, after which `resource_type` is already sorted within that
    /// prefix and the `GROUP BY` needs no sort. Reordering the columns compiles
    /// and passes every functional test while quietly restoring the 30 s load.
    #[test]
    fn resources_carries_the_live_type_covering_index_in_order() {
        let resources_index_set = |conn: &Connection| -> Vec<(String, Option<String>)> {
            let mut stmt = conn
                .prepare(
                    "SELECT name, sql FROM sqlite_master
                     WHERE type='index' AND tbl_name='resources' ORDER BY name",
                )
                .unwrap();
            let rows: Vec<(String, Option<String>)> = stmt
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .filter_map(|r| r.ok())
                .collect();
            rows
        };
        // `PRAGMA index_info` returns one row per indexed column, in index
        // order (seqno, cid, name) — exactly what we need to pin down.
        let index_columns = |conn: &Connection, name: &str| -> Vec<String> {
            let mut stmt = conn
                .prepare(&format!("PRAGMA index_info({name})"))
                .unwrap_or_else(|e| panic!("index_info({name}): {e}"));
            stmt.query_map([], |row| row.get::<_, String>(2))
                .unwrap()
                .filter_map(|r| r.ok())
                .collect()
        };
        let has_index = |conn: &Connection, name: &str| -> bool {
            conn.query_row(
                "SELECT 1 FROM sqlite_master WHERE type='index' AND name=?1",
                [name],
                |_| Ok(true),
            )
            .unwrap_or(false)
        };

        // A fresh database gets the index from `create_indexes`.
        let fresh = Connection::open_in_memory().unwrap();
        initialize_schema(&fresh).unwrap();
        assert!(
            has_index(&fresh, "idx_resources_live_type"),
            "a fresh database must carry idx_resources_live_type"
        );
        assert_eq!(
            index_columns(&fresh, "idx_resources_live_type"),
            vec![
                "tenant_id".to_string(),
                "is_deleted".to_string(),
                "resource_type".to_string()
            ],
            "the equality-matched columns must come first, resource_type last, \
             or the GROUP BY loses both its seek prefix and its free ordering"
        );

        // A database walked up the whole ladder must match a fresh one, or a
        // long-lived server never gets the index new installs are created with.
        let upgraded = Connection::open_in_memory().unwrap();
        create_schema_v1(&upgraded).unwrap();
        let _ = get_schema_version(&upgraded).unwrap();
        set_schema_version(&upgraded, 1).unwrap();
        initialize_schema(&upgraded).unwrap();
        assert_eq!(resources_index_set(&fresh), resources_index_set(&upgraded));

        // A genuine v23-era database: everything current except the v24 index.
        let v23 = Connection::open_in_memory().unwrap();
        initialize_schema(&v23).unwrap();
        v23.execute("DROP INDEX idx_resources_live_type", [])
            .unwrap();
        force_schema_version(&v23, 23).unwrap();
        assert!(!has_index(&v23, "idx_resources_live_type"));

        // The same entry point the server uses on an existing database.
        initialize_schema(&v23).unwrap();
        assert_eq!(get_schema_version(&v23).unwrap(), SCHEMA_VERSION);
        assert!(
            has_index(&v23, "idx_resources_live_type"),
            "the v23 -> v24 migration must create idx_resources_live_type"
        );
        assert_eq!(
            index_columns(&v23, "idx_resources_live_type"),
            index_columns(&fresh, "idx_resources_live_type"),
            "the migrated index must match the one a fresh database creates"
        );
    }

    /// #967: the v23 mapping must exist and be backfilled from whatever FTS
    /// rows a pre-v23 database already had, or those rows could never be
    /// deleted by rowid and would linger as stale `_text`/`_content` matches.
    #[test]
    fn v23_backfills_the_fts_rowid_mapping_from_existing_rows() {
        let conn = Connection::open_in_memory().unwrap();
        // A database at v22, with FTS content written the pre-v23 way.
        create_schema_v1(&conn).unwrap();
        let _ = get_schema_version(&conn).unwrap();
        set_schema_version(&conn, 1).unwrap();
        migrate_schema(&conn, 1, false).unwrap();
        conn.execute("DROP TABLE IF EXISTS resource_fts_map", [])
            .unwrap();
        force_schema_version(&conn, 22).unwrap();

        let fts_exists: bool = conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='resource_fts'",
                [],
                |_| Ok(true),
            )
            .unwrap_or(false);
        if !fts_exists {
            return; // built without FTS5; nothing to map
        }
        for (id, text) in [("a", "alpha"), ("b", "beta")] {
            conn.execute(
                "INSERT INTO resource_fts (resource_id, resource_type, tenant_id, narrative_text, full_content)
                 VALUES (?1, 'Patient', 't', ?2, ?2)",
                rusqlite::params![id, text],
            )
            .unwrap();
        }

        initialize_schema(&conn).unwrap();
        assert_eq!(get_schema_version(&conn).unwrap(), SCHEMA_VERSION);

        let mapped: Vec<(String, i64)> = conn
            .prepare("SELECT resource_id, fts_rowid FROM resource_fts_map ORDER BY resource_id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();
        assert_eq!(mapped.len(), 2, "both pre-existing FTS rows must be mapped");

        // Every mapping must point at the row it claims to.
        for (resource_id, rowid) in mapped {
            let found: String = conn
                .query_row(
                    "SELECT resource_id FROM resource_fts WHERE rowid = ?1",
                    [rowid],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(found, resource_id);
        }
    }

    #[test]
    fn publication_migration_preserves_clean_and_exact_duplicate_artifacts() {
        let conn = Connection::open_in_memory().unwrap();
        migrate_through_v25(&conn);
        seed_v25_submission(&conn, "tenant-a", "alice", "submission-1");
        seed_v25_manifest(
            &conn,
            "tenant-a",
            "alice",
            "submission-1",
            "manifest-clean",
            Some("http://provider/clean.json"),
            "completed",
            7,
        );
        seed_v25_manifest(
            &conn,
            "tenant-a",
            "alice",
            "submission-1",
            "manifest-failed",
            Some("http://provider/failed.json"),
            "failed",
            8,
        );
        let output = seed_v25_artifact(
            &conn,
            "tenant-a",
            "alice",
            "submission-1",
            Some("http://provider/clean.json"),
            "output",
            Some("Patient"),
            0,
            7,
            "tenant/submit/output-0.ndjson",
            3,
            120,
            None,
        );
        let failed_error = seed_v25_artifact(
            &conn,
            "tenant-a",
            "alice",
            "submission-1",
            Some("http://provider/failed.json"),
            "error",
            Some("OperationOutcome"),
            0,
            8,
            "tenant/submit/error-0.ndjson",
            2,
            88,
            Some(r#"{"warning":1,"error":2}"#),
        );
        let duplicate = seed_v25_artifact(
            &conn,
            "tenant-a",
            "alice",
            "submission-1",
            Some("http://provider/clean.json"),
            "output",
            Some("Patient"),
            0,
            7,
            "tenant/submit/output-0.ndjson",
            3,
            120,
            None,
        );

        initialize_schema(&conn).unwrap();
        assert_eq!(get_schema_version(&conn).unwrap(), SCHEMA_VERSION);
        assert_eq!(
            artifact_classification(&conn, output),
            (Some("manifest-clean".to_string()), None)
        );
        assert_eq!(
            artifact_classification(&conn, failed_error),
            (Some("manifest-failed".to_string()), None)
        );
        assert_eq!(
            artifact_classification(&conn, duplicate),
            (None, Some(LEGACY_REASON_EXACT_DUPLICATE.to_string()))
        );
        assert_eq!(
            publication_marker(&conn, "tenant-a", "alice", "submission-1", "manifest-clean",),
            Some((Some(7), Some("completed".to_string()), None, None))
        );
        assert_eq!(
            publication_marker(
                &conn,
                "tenant-a",
                "alice",
                "submission-1",
                "manifest-failed",
            ),
            Some((Some(8), Some("failed".to_string()), None, None))
        );
        assert_eq!(publication_index_names(&conn).len(), 2);
    }

    #[test]
    fn publication_migration_quarantines_conflicting_or_incomplete_generations() {
        let conn = Connection::open_in_memory().unwrap();
        migrate_through_v25(&conn);
        seed_v25_submission(&conn, "tenant-a", "alice", "submission-conflicts");
        seed_v25_manifest(
            &conn,
            "tenant-a",
            "alice",
            "submission-conflicts",
            "manifest-conflicts",
            Some("http://provider/conflicts.json"),
            "completed",
            9,
        );
        seed_v25_manifest(
            &conn,
            "tenant-a",
            "alice",
            "submission-conflicts",
            "manifest-incomplete",
            Some("http://provider/incomplete.json"),
            "completed",
            10,
        );
        let conflicting_first = seed_v25_artifact(
            &conn,
            "tenant-a",
            "alice",
            "submission-conflicts",
            Some("http://provider/conflicts.json"),
            "output",
            Some("Patient"),
            0,
            9,
            "tenant/submit/first.ndjson",
            1,
            10,
            None,
        );
        let conflicting_second = seed_v25_artifact(
            &conn,
            "tenant-a",
            "alice",
            "submission-conflicts",
            Some("http://provider/conflicts.json"),
            "output",
            Some("Patient"),
            0,
            9,
            "tenant/submit/second.ndjson",
            2,
            20,
            None,
        );
        let unique_conflict_member = seed_v25_artifact(
            &conn,
            "tenant-a",
            "alice",
            "submission-conflicts",
            Some("http://provider/conflicts.json"),
            "output",
            Some("Observation"),
            0,
            9,
            "tenant/submit/observation.ndjson",
            1,
            11,
            None,
        );
        let recognized_with_null = seed_v25_artifact(
            &conn,
            "tenant-a",
            "alice",
            "submission-conflicts",
            Some("http://provider/incomplete.json"),
            "output",
            Some("Patient"),
            0,
            10,
            "tenant/submit/recognized.ndjson",
            1,
            12,
            None,
        );
        let null_url = seed_v25_artifact(
            &conn,
            "tenant-a",
            "alice",
            "submission-conflicts",
            None,
            "output",
            Some("Patient"),
            1,
            10,
            "tenant/submit/null-url.ndjson",
            1,
            13,
            None,
        );

        initialize_schema(&conn).unwrap();
        for id in [
            conflicting_first,
            conflicting_second,
            unique_conflict_member,
        ] {
            assert_eq!(
                artifact_classification(&conn, id),
                (None, Some(LEGACY_REASON_CONFLICTING_DUPLICATE.to_string()))
            );
        }
        assert_eq!(
            artifact_classification(&conn, recognized_with_null),
            (None, Some(LEGACY_REASON_INCOMPLETE_GENERATION.to_string()))
        );
        assert_eq!(
            artifact_classification(&conn, null_url),
            (None, Some(LEGACY_REASON_NULL_URL.to_string()))
        );
        assert_eq!(
            publication_marker(
                &conn,
                "tenant-a",
                "alice",
                "submission-conflicts",
                "manifest-conflicts",
            ),
            Some((None, None, None, None))
        );
        assert_eq!(
            publication_marker(
                &conn,
                "tenant-a",
                "alice",
                "submission-conflicts",
                "manifest-incomplete",
            ),
            Some((None, None, None, None))
        );
    }

    #[test]
    fn publication_unique_indexes_distinguish_none_and_empty_resource_type() {
        let conn = Connection::open_in_memory().unwrap();
        migrate_through_v25(&conn);
        seed_v25_submission(&conn, "tenant-a", "alice", "submission-types");
        seed_v25_manifest(
            &conn,
            "tenant-a",
            "alice",
            "submission-types",
            "manifest-types",
            Some("http://provider/types.json"),
            "completed",
            3,
        );
        seed_v25_artifact(
            &conn,
            "tenant-a",
            "alice",
            "submission-types",
            Some("http://provider/types.json"),
            "output",
            None,
            0,
            3,
            "tenant/submit/none.ndjson",
            1,
            10,
            None,
        );
        seed_v25_artifact(
            &conn,
            "tenant-a",
            "alice",
            "submission-types",
            Some("http://provider/types.json"),
            "output",
            Some(""),
            0,
            3,
            "tenant/submit/empty.ndjson",
            1,
            11,
            None,
        );

        initialize_schema(&conn).unwrap();
        initialize_schema(&conn).unwrap();
        let count = |resource: Option<&str>| -> i64 {
            conn.query_row(
                "SELECT COUNT(*) FROM bulk_submit_files
                 WHERE manifest_id = 'manifest-types'
                   AND publication_excluded_reason IS NULL
                   AND resource_type IS ?1",
                rusqlite::params![resource],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(count(None), 1);
        assert_eq!(count(Some("")), 1);

        let duplicate = |resource: Option<&str>| {
            conn.execute(
                "INSERT INTO bulk_submit_files
                 (tenant_id, submitter, submission_id, manifest_id, manifest_url, file_type,
                  resource_type, part_index, fencing_token, file_path, line_count, byte_count,
                  created_at)
                 VALUES ('tenant-a', 'alice', 'submission-types', 'manifest-types',
                         'http://provider/types.json', 'output', ?1, 0, 3,
                         'tenant/submit/duplicate.ndjson', 1, 10,
                         '2026-01-01T00:00:00Z')",
                rusqlite::params![resource],
            )
        };
        for resource in [None, Some("")] {
            let error = duplicate(resource).unwrap_err();
            assert_eq!(
                error.sqlite_error().unwrap().extended_code,
                rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
            );
        }
    }

    #[test]
    fn publication_migration_rolls_back_trigger_failure_and_replays() {
        let conn = Connection::open_in_memory().unwrap();
        migrate_through_v25(&conn);
        seed_v25_submission(&conn, "tenant-a", "alice", "submission-rollback");
        seed_v25_manifest(
            &conn,
            "tenant-a",
            "alice",
            "submission-rollback",
            "manifest-rollback",
            Some("http://provider/rollback.json"),
            "completed",
            5,
        );
        let output = seed_v25_artifact(
            &conn,
            "tenant-a",
            "alice",
            "submission-rollback",
            Some("http://provider/rollback.json"),
            "output",
            Some("Patient"),
            0,
            5,
            "tenant/submit/output.ndjson",
            1,
            10,
            None,
        );
        let before = artifact_snapshot(&conn);
        conn.execute(
            &format!(
                "CREATE TRIGGER fail_v26_publication BEFORE UPDATE ON bulk_submit_files
                 WHEN old.id = {output}
                 BEGIN SELECT RAISE(ABORT, 'injected v26 publication failure'); END"
            ),
            [],
        )
        .unwrap();

        let error = initialize_schema(&conn).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("injected v26 publication failure")
        );
        assert_eq!(get_schema_version(&conn).unwrap(), 25);
        assert!(v26_column_names(&conn, "bulk_manifests").is_empty());
        assert!(v26_column_names(&conn, "bulk_submit_files").is_empty());
        assert!(publication_index_names(&conn).is_empty());
        assert_eq!(artifact_snapshot(&conn), before);

        conn.execute("DROP TRIGGER fail_v26_publication", [])
            .unwrap();
        initialize_schema(&conn).unwrap();
        assert_eq!(get_schema_version(&conn).unwrap(), SCHEMA_VERSION);
        assert_eq!(
            artifact_classification(&conn, output),
            (Some("manifest-rollback".to_string()), None)
        );
        assert_eq!(
            publication_marker(
                &conn,
                "tenant-a",
                "alice",
                "submission-rollback",
                "manifest-rollback",
            ),
            Some((Some(5), Some("completed".to_string()), None, None))
        );

        // Simulate a crash after the committed classification but before the
        // version stamp. Replay must preserve the marker and classifications.
        let classified = artifact_classification(&conn, output);
        let marker = publication_marker(
            &conn,
            "tenant-a",
            "alice",
            "submission-rollback",
            "manifest-rollback",
        );
        force_schema_version(&conn, 25).unwrap();
        initialize_schema(&conn).unwrap();
        assert_eq!(get_schema_version(&conn).unwrap(), SCHEMA_VERSION);
        assert_eq!(artifact_classification(&conn, output), classified);
        assert_eq!(
            publication_marker(
                &conn,
                "tenant-a",
                "alice",
                "submission-rollback",
                "manifest-rollback",
            ),
            marker
        );
    }

    #[test]
    fn publication_migration_excludes_ambiguous_stale_and_malformed_rows() {
        let conn = Connection::open_in_memory().unwrap();
        migrate_through_v25(&conn);
        let cases = [
            (
                "ambiguous",
                "completed",
                7,
                1,
                None,
                LEGACY_REASON_AMBIGUOUS_URL,
            ),
            (
                "stale",
                "completed",
                6,
                1,
                None,
                LEGACY_REASON_TOKEN_MISMATCH,
            ),
            (
                "future",
                "completed",
                99,
                1,
                None,
                LEGACY_REASON_TOKEN_MISMATCH,
            ),
            (
                "processing",
                "processing",
                7,
                1,
                None,
                LEGACY_REASON_NONTERMINAL,
            ),
            (
                "replaced",
                "replaced",
                7,
                1,
                None,
                LEGACY_REASON_NONTERMINAL,
            ),
            (
                "negative",
                "completed",
                7,
                -1,
                None,
                LEGACY_REASON_INVALID_DOMAIN,
            ),
            (
                "invalid-json",
                "completed",
                7,
                1,
                Some("{"),
                LEGACY_REASON_INVALID_DOMAIN,
            ),
            (
                "scalar",
                "completed",
                7,
                1,
                Some("[]"),
                LEGACY_REASON_INVALID_DOMAIN,
            ),
            (
                "negative-severity",
                "completed",
                7,
                1,
                Some(r#"{"error":-1}"#),
                LEGACY_REASON_INVALID_DOMAIN,
            ),
        ];
        let mut expected = Vec::new();
        for (submission, status, token, lines, severity, reason) in cases {
            seed_v25_submission(&conn, "tenant-a", "alice", submission);
            seed_v25_manifest(
                &conn,
                "tenant-a",
                "alice",
                submission,
                "m",
                Some("url"),
                status,
                7,
            );
            if submission == "ambiguous" {
                seed_v25_manifest(
                    &conn,
                    "tenant-a",
                    "alice",
                    submission,
                    "other",
                    Some("url"),
                    status,
                    7,
                );
            }
            let row = seed_v25_artifact(
                &conn,
                "tenant-a",
                "alice",
                submission,
                Some("url"),
                "error",
                Some("OperationOutcome"),
                0,
                token,
                "preserved-path",
                lines,
                10,
                severity,
            );
            expected.push((row, reason));
            if reason == LEGACY_REASON_INVALID_DOMAIN {
                let sibling = seed_v25_artifact(
                    &conn,
                    "tenant-a",
                    "alice",
                    submission,
                    Some("url"),
                    "output",
                    Some("Patient"),
                    0,
                    7,
                    "valid-sibling",
                    1,
                    10,
                    None,
                );
                expected.push((sibling, reason));
            }
        }
        let before = artifact_snapshot(&conn);
        initialize_schema(&conn).unwrap();
        for (row, reason) in expected {
            assert_eq!(
                artifact_classification(&conn, row),
                (None, Some(reason.to_string()))
            );
        }
        assert_eq!(artifact_snapshot(&conn), before);
    }

    #[test]
    fn publication_migration_associates_urls_within_the_complete_submission_scope() {
        let conn = Connection::open_in_memory().unwrap();
        migrate_through_v25(&conn);
        let scopes = [
            ("a", "alice", "one"),
            ("b", "alice", "one"),
            ("a", "bob", "one"),
            ("a", "alice", "two"),
        ];
        let mut rows = Vec::new();
        for (tenant, submitter, submission) in scopes {
            seed_v25_submission(&conn, tenant, submitter, submission);
            seed_v25_manifest(
                &conn,
                tenant,
                submitter,
                submission,
                "shared-id",
                Some("shared-url"),
                "completed",
                7,
            );
            rows.push(seed_v25_artifact(
                &conn,
                tenant,
                submitter,
                submission,
                Some("shared-url"),
                "output",
                Some("Patient"),
                0,
                7,
                "preserved-path",
                1,
                10,
                None,
            ));
        }
        initialize_schema(&conn).unwrap();
        for row in rows {
            assert_eq!(
                artifact_classification(&conn, row),
                (Some("shared-id".to_string()), None)
            );
        }
    }

    /// Replay migrations against an already current database, including a
    /// retry after the schema transaction committed before its version stamp.
    #[test]
    fn test_migration_ladder_replays_on_a_current_database() {
        for from in 1..SCHEMA_VERSION {
            let conn = Connection::open_in_memory().unwrap();
            initialize_schema(&conn).unwrap();
            force_schema_version(&conn, from).unwrap();
            initialize_schema(&conn)
                .unwrap_or_else(|e| panic!("replay from v{from} failed: {e:?}"));
            assert_eq!(get_schema_version(&conn).unwrap(), SCHEMA_VERSION);
        }
    }

    /// #1391: v35 adds `value_date_end` and backfills every existing date row
    /// with the end of its own precision, as the writer would; rows without a
    /// readable date keep NULL, and a replay leaves ends already set alone.
    #[test]
    fn test_v35_backfills_value_date_end_by_precision() {
        let conn = Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();
        // Index rows without their resources: only the date columns matter.
        conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        let rows = [
            ("a", Some("2020-01-01T00:00:00"), Some("year")),
            ("b", Some("2020-06-01T00:00:00"), Some("month")),
            ("c", Some("2020-06-15T00:00:00"), Some("day")),
            ("d", Some("2020-06-15T10:00:00+02:00"), Some("second")),
            ("e", Some("2026-09-06T08:44:27.828123+00:00"), None),
            ("f", Some("garbage"), Some("day")),
            ("g", None, None),
        ];
        for (id, value, precision) in rows {
            conn.execute(
                "INSERT INTO search_index (tenant_id, resource_type, resource_id, param_name,
                     value_date, value_date_precision, value_string)
                 VALUES ('t', 'Patient', ?1, 'date', ?2, ?3, ?4)",
                rusqlite::params![id, value, precision, value.is_none().then_some("x")],
            )
            .unwrap();
        }
        force_schema_version(&conn, 34).unwrap();
        initialize_schema(&conn).unwrap();
        assert_eq!(get_schema_version(&conn).unwrap(), SCHEMA_VERSION);

        let end = |id: &str| -> Option<String> {
            conn.query_row(
                "SELECT value_date_end FROM search_index WHERE resource_id = ?1",
                [id],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(end("a").as_deref(), Some("2021-01-01 00:00:00.000"));
        assert_eq!(end("b").as_deref(), Some("2020-07-01 00:00:00.000"));
        assert_eq!(end("c").as_deref(), Some("2020-06-16 00:00:00.000"));
        assert_eq!(end("d").as_deref(), Some("2020-06-15 08:00:01.000"));
        // No precision recorded: the instant's own shape, a microsecond.
        assert_eq!(end("e").as_deref(), Some("2026-09-06 08:44:27.829"));
        assert_eq!(end("f"), None);
        assert_eq!(end("g"), None);

        // A replay neither fails on the existing column nor rewrites an end.
        conn.execute(
            "UPDATE search_index SET value_date_end = 'kept' WHERE resource_id = 'a'",
            [],
        )
        .unwrap();
        migrate_v34_to_v35(&conn).unwrap();
        assert_eq!(end("a").as_deref(), Some("kept"));
    }

    /// #2107: v40 widens a v39 database's `idx_history_updated` so the
    /// dashboard's history counts are covered, and a replay leaves it as is.
    #[test]
    fn migrate_v39_to_v40_widens_the_history_updated_index() {
        let conn = Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();
        conn.execute_batch(
            "DROP INDEX idx_history_updated;
             CREATE INDEX idx_history_updated ON resource_history(tenant_id, last_updated);",
        )
        .unwrap();
        force_schema_version(&conn, 39).unwrap();
        let shape = || -> String {
            conn.query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = 'idx_history_updated'",
                [],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert!(!shape().contains("version_id"));

        initialize_schema(&conn).unwrap();
        assert_eq!(get_schema_version(&conn).unwrap(), SCHEMA_VERSION);
        let widened = shape();
        assert!(
            widened.ends_with("(tenant_id, last_updated, resource_type, is_deleted, version_id)"),
            "{widened}"
        );
        migrate_v39_to_v40(&conn).unwrap();
        assert_eq!(shape(), widened, "a replay keeps the index");
    }

    /// A v38 database: the v39 column and both date-end indexes un-applied.
    fn v38_database_with_date_rows(rows: &[(&str, Option<&str>)]) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys = OFF;
             DROP INDEX idx_search_date_start;
             DROP INDEX idx_search_date_end;
             ALTER TABLE search_index DROP COLUMN value_date_start;
             CREATE INDEX idx_search_date_end ON search_index(tenant_id, resource_type, param_name, value_date_end, value_date) WHERE value_date_end IS NOT NULL;",
        )
        .unwrap();
        for (id, value) in rows {
            conn.execute(
                "INSERT INTO search_index (tenant_id, resource_type, resource_id, param_name,
                     value_date, value_date_precision, value_date_end, value_string)
                 VALUES ('t', 'Patient', ?1, 'date', ?2, 'day', '2030-01-01 00:00:00.000', ?3)",
                rusqlite::params![id, value, value.is_none().then_some("x")],
            )
            .unwrap();
        }
        force_schema_version(&conn, 38).unwrap();
        conn
    }

    fn start_of(conn: &Connection, id: &str) -> Option<String> {
        conn.query_row(
            "SELECT value_date_start FROM search_index WHERE resource_id = ?1",
            [id],
            |row| row.get(0),
        )
        .unwrap()
    }

    /// #1506: v39 backfills `value_date_start` as UTC millisecond text, leaves
    /// unreadable rows NULL, swaps `idx_search_date_end` for the new shape,
    /// and a replay resumes without rewriting a start already set.
    #[test]
    fn test_v39_backfills_value_date_start() {
        let conn = v38_database_with_date_rows(&[
            ("a", Some("2020-01-01T00:00:00")),
            ("b", Some("2020-06-15T10:00:00+02:00")),
            ("c", Some("2026-09-06T08:44:27.828123+00:00")),
            ("d", Some("garbage")),
            ("e", None),
        ]);
        initialize_schema(&conn).unwrap();
        assert_eq!(get_schema_version(&conn).unwrap(), SCHEMA_VERSION);

        assert_eq!(
            start_of(&conn, "a").as_deref(),
            Some("2020-01-01 00:00:00.000")
        );
        assert_eq!(
            start_of(&conn, "b").as_deref(),
            Some("2020-06-15 08:00:00.000")
        );
        assert_eq!(
            start_of(&conn, "c").as_deref(),
            Some("2026-09-06 08:44:27.828")
        );
        assert_eq!(start_of(&conn, "d"), None);
        assert_eq!(start_of(&conn, "e"), None);

        let sql = |name: &str| -> String {
            conn.query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = ?1",
                [name],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert!(
            sql("idx_search_date_end").contains("value_date_end, value_date_start, resource_key)")
        );
        assert!(
            sql("idx_search_date_start")
                .contains("value_date_start, value_date_end, resource_key)")
        );

        conn.execute(
            "UPDATE search_index SET value_date_start = 'kept' WHERE resource_id = 'a'",
            [],
        )
        .unwrap();
        migrate_v38_to_v39(&conn).unwrap();
        assert_eq!(start_of(&conn, "a").as_deref(), Some("kept"));
    }

    /// A crash between two batches leaves some starts filled: the next start
    /// fills the rest and lands on the same result as a single pass.
    #[test]
    fn test_v39_resumes_from_a_half_backfilled_table() {
        let rows: Vec<(String, Option<String>)> = (1..=25)
            .map(|i| (format!("r{i}"), Some(format!("2020-01-{i:02}T00:00:00"))))
            .collect();
        let rows: Vec<(&str, Option<&str>)> = rows
            .iter()
            .map(|(i, v)| (i.as_str(), v.as_deref()))
            .collect();
        let whole = v38_database_with_date_rows(&rows);
        initialize_schema(&whole).unwrap();

        let half = v38_database_with_date_rows(&rows);
        half.execute(
            "ALTER TABLE search_index ADD COLUMN value_date_start TEXT",
            [],
        )
        .unwrap();
        half.execute(
            "UPDATE search_index SET value_date_start = replace(value_date, 'T', ' ') || '.000'
              WHERE rowid % 2 = 0",
            [],
        )
        .unwrap();
        initialize_schema(&half).unwrap();
        for (id, _) in &rows {
            assert_eq!(start_of(&half, id), start_of(&whole, id), "{id}");
            assert!(start_of(&half, id).is_some(), "{id}");
        }
    }

    /// The stored start is what the per-row `strftime` expression the range
    /// path used to evaluate over `value_date` produced.
    #[test]
    fn test_value_date_start_matches_the_old_strftime_expression() {
        use crate::backends::sqlite::search::writer::{sqlite_instant, stored_date_start};
        let conn = Connection::open_in_memory().unwrap();
        for value in [
            "2020-01-01T00:00:00",
            "2020-06-15T10:30:00",
            "2020-06-15T10:30:00Z",
            "2020-06-15T10:30:00+02:00",
            "2020-06-15T10:30:00-05:30",
            "2020-06-15T10:30:00.5Z",
            "2020-06-15T10:30:00.123+01:00",
            "2020-06-15T23:59:59.999Z",
            "0001-01-01T00:00:00Z",
            "9999-12-31T23:59:59Z",
        ] {
            let old: Option<String> = conn
                .query_row("SELECT strftime('%Y-%m-%d %H:%M:%f', ?1)", [value], |r| {
                    r.get(0)
                })
                .unwrap();
            let new = stored_date_start(value).map(sqlite_instant);
            assert_eq!(new, old, "{value}");
        }
        // Past the millisecond the stored form is cut, as the old expression
        // cut the fraction before reading it.
        assert_eq!(
            stored_date_start("2020-06-15T10:30:00.123987Z")
                .map(sqlite_instant)
                .as_deref(),
            Some("2020-06-15 10:30:00.123")
        );
    }

    /// `lt` seeks `idx_search_date_start` instead of scanning the parameter.
    #[test]
    fn test_start_bounded_date_condition_seeks_the_start_index() {
        let conn = Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();
        let (cond, binds) =
            crate::backends::sqlite::search::parameter_handlers::date::date_range_condition(
                "value_date_start",
                "value_date_end",
                crate::types::SearchPrefix::Lt,
                "1955",
                1,
            )
            .unwrap();
        let sql = format!(
            "EXPLAIN QUERY PLAN SELECT resource_key FROM search_index
              WHERE tenant_id = 't' AND resource_type = 'Encounter' AND param_name = 'date'
                AND {cond}"
        );
        let plan: Vec<String> = conn
            .prepare(&sql)
            .unwrap()
            .query_map(rusqlite::params_from_iter(binds.iter()), |r| r.get(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        let plan = plan.join("\n");
        assert!(
            plan.contains("COVERING INDEX idx_search_date_start"),
            "{plan}"
        );
        assert!(!plan.contains("SCAN search_index"), "{plan}");
    }

    /// #1391: a row with no `value_date_precision` (written before the column,
    /// or by the fallback indexer) whose value is a padded midnight cannot say
    /// whether it was a year, a month, a day or a second. The backfill keeps
    /// the shape-derived one-second range rather than guess, and counts those
    /// rows so the migration can warn; a real instant with an offset, a row
    /// with a precision, and an already-filled row are not counted.
    #[test]
    fn test_v35_counts_padded_rows_of_unknown_precision() {
        let conn = Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        let rows = [
            // Padded date-only values of three different precisions.
            ("year", "2020-01-01T00:00:00", None),
            ("month", "2020-06-01T00:00:00", None),
            ("day", "2020-06-15T00:00:00", None),
            // A real instant: its shape says the precision, not unknown.
            ("instant", "2020-06-15T00:00:00Z", None),
            ("time", "2020-06-15T10:30:00", None),
            // Precision recorded: not unknown.
            ("known", "2020-06-15T00:00:00", Some("day")),
        ];
        for (id, value, precision) in rows {
            conn.execute(
                "INSERT INTO search_index (tenant_id, resource_type, resource_id, param_name,
                     value_date, value_date_precision)
                 VALUES ('t', 'Patient', ?1, 'date', ?2, ?3)",
                rusqlite::params![id, value, precision],
            )
            .unwrap();
        }
        // The v34 shape: no row has an end yet.
        conn.execute("UPDATE search_index SET value_date_end = NULL", [])
            .unwrap();

        assert_eq!(backfill_value_date_end(&conn).unwrap(), 3);

        let end = |id: &str| -> String {
            conn.query_row(
                "SELECT value_date_end FROM search_index WHERE resource_id = ?1",
                [id],
                |row| row.get(0),
            )
            .unwrap()
        };
        // Unknown precision: one second, whatever the padded text was.
        assert_eq!(end("year"), "2020-01-01 00:00:01.000");
        assert_eq!(end("month"), "2020-06-01 00:00:01.000");
        assert_eq!(end("day"), "2020-06-15 00:00:01.000");
        assert_eq!(end("instant"), "2020-06-15 00:00:01.000");
        assert_eq!(end("time"), "2020-06-15 10:30:01.000");
        // The same text with its precision recorded is the whole day.
        assert_eq!(end("known"), "2020-06-16 00:00:00.000");

        // Every row now has an end: a replay visits nothing and counts nothing.
        assert_eq!(backfill_value_date_end(&conn).unwrap(), 0);
    }

    /// #1610: `completed` on the per-file progress table, on a fresh database
    /// and on one migrated from v36.
    #[test]
    fn test_v37_adds_file_progress_completed() {
        let has_completed = |conn: &Connection| {
            table_columns(conn, "bulk_manifest_file_progress")
                .unwrap()
                .iter()
                .any(|column| column == "completed")
        };
        let conn = Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();
        assert!(has_completed(&conn));

        let migrated = Connection::open_in_memory().unwrap();
        initialize_schema(&migrated).unwrap();
        migrated
            .execute_batch("ALTER TABLE bulk_manifest_file_progress DROP COLUMN completed;")
            .unwrap();
        force_schema_version(&migrated, 36).unwrap();
        assert!(!has_completed(&migrated));
        initialize_schema(&migrated).unwrap();
        assert_eq!(get_schema_version(&migrated).unwrap(), SCHEMA_VERSION);
        assert!(has_completed(&migrated));
    }

    /// #1481: the v36 login-sessions table exists on a fresh database and on
    /// one migrated from v35, with the sweep index in place.
    #[test]
    fn test_v36_adds_login_sessions() {
        let conn = Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();
        let columns = table_columns(&conn, "login_sessions").unwrap();
        for expected in ["id", "kind", "data", "version", "expires_at", "updated_at"] {
            assert!(columns.iter().any(|c| c == expected), "missing {expected}");
        }
        let indexed: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' \
                 AND name = 'idx_login_sessions_expires'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(indexed, 1);

        let migrated = Connection::open_in_memory().unwrap();
        initialize_schema(&migrated).unwrap();
        migrated
            .execute_batch("DROP INDEX idx_login_sessions_expires; DROP TABLE login_sessions;")
            .unwrap();
        force_schema_version(&migrated, 35).unwrap();
        initialize_schema(&migrated).unwrap();
        assert_eq!(get_schema_version(&migrated).unwrap(), SCHEMA_VERSION);
        assert!(
            !table_columns(&migrated, "login_sessions")
                .unwrap()
                .is_empty()
        );
    }

    /// #3021: the v51 subscription-authority table exists on a fresh database
    /// and on one migrated from v50.
    #[test]
    fn test_v51_adds_subscription_authority() {
        let conn = Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();
        let columns = table_columns(&conn, "subscription_authority").unwrap();
        for expected in ["tenant_id", "subscription_id", "data", "recorded_at"] {
            assert!(columns.iter().any(|c| c == expected), "missing {expected}");
        }

        let migrated = Connection::open_in_memory().unwrap();
        initialize_schema(&migrated).unwrap();
        migrated
            .execute_batch("DROP TABLE subscription_authority;")
            .unwrap();
        force_schema_version(&migrated, 50).unwrap();
        initialize_schema(&migrated).unwrap();
        assert_eq!(get_schema_version(&migrated).unwrap(), SCHEMA_VERSION);
        assert!(
            !table_columns(&migrated, "subscription_authority")
                .unwrap()
                .is_empty()
        );
    }

    /// #1127: the v32 file-progress table and skipped counter exist on a fresh
    /// database, and replaying the migration on one that has them is a no-op.
    #[test]
    fn test_v32_adds_file_progress_and_skipped_entries() {
        let conn = Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();
        assert!(
            table_columns(&conn, "bulk_manifests")
                .unwrap()
                .iter()
                .any(|column| column == "skipped_entries")
        );
        let file_columns = table_columns(&conn, "bulk_manifest_file_progress").unwrap();
        for column in ["file_url", "max_line", "total_entries", "skipped_entries"] {
            assert!(file_columns.iter().any(|c| c == column), "missing {column}");
        }
        migrate_v31_to_v32(&conn).unwrap();
    }

    #[test]
    fn test_bulk_tables_exist() {
        let conn = Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();

        // Verify bulk export tables exist
        let tables: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();

        // Bulk export tables
        assert!(tables.contains(&"bulk_export_jobs".to_string()));
        assert!(tables.contains(&"bulk_export_progress".to_string()));
        assert!(tables.contains(&"bulk_export_files".to_string()));

        // Bulk submit tables
        assert!(tables.contains(&"bulk_submissions".to_string()));
        assert!(tables.contains(&"bulk_manifests".to_string()));
        assert!(tables.contains(&"bulk_entry_results".to_string()));
        assert!(tables.contains(&"bulk_submission_changes".to_string()));
    }

    #[test]
    fn test_migration_v5_to_v6() {
        let conn = Connection::open_in_memory().unwrap();

        // Create schema at version 5 (without bulk tables)
        create_schema_v1(&conn).unwrap();
        // Initialize schema_version table via get_schema_version
        let _ = get_schema_version(&conn).unwrap();
        migrate_v1_to_v2(&conn).unwrap();
        migrate_v2_to_v3(&conn).unwrap();
        migrate_v3_to_v4(&conn).unwrap();
        migrate_v4_to_v5(&conn).unwrap();
        set_schema_version(&conn, 5).unwrap();

        // Verify bulk tables don't exist yet
        let table_count: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name LIKE 'bulk_%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(table_count, 0);

        // Run migration
        migrate_v5_to_v6(&conn).unwrap();

        // Verify bulk tables now exist
        let table_count: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name LIKE 'bulk_%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(table_count, 7); // 3 export + 4 submit tables
    }

    #[test]
    fn test_migration_v8_to_v9_adds_submit_worker_columns() {
        let conn = Connection::open_in_memory().unwrap();
        create_schema_v1(&conn).unwrap();
        let _ = get_schema_version(&conn).unwrap();
        migrate_v1_to_v2(&conn).unwrap();
        migrate_v2_to_v3(&conn).unwrap();
        migrate_v3_to_v4(&conn).unwrap();
        migrate_v4_to_v5(&conn).unwrap();
        migrate_v5_to_v6(&conn).unwrap();
        migrate_v6_to_v7(&conn).unwrap();
        migrate_v7_to_v8(&conn).unwrap();
        set_schema_version(&conn, 8).unwrap();

        migrate_v8_to_v9(&conn).unwrap();

        let has_column = |table: &str, col: &str| -> bool {
            let mut stmt = conn
                .prepare(&format!("PRAGMA table_info({table})"))
                .unwrap();
            stmt.query_map([], |row| row.get::<_, String>(1))
                .unwrap()
                .filter_map(|r| r.ok())
                .any(|c| c == col)
        };

        for col in [
            "owner_subject",
            "poll_token",
            "transaction_time",
            "requires_access_token",
            "request_url",
        ] {
            assert!(has_column("bulk_submissions", col), "missing {col}");
        }
        for col in [
            "worker_id",
            "lease_expiry",
            "fencing_token",
            "fhir_base_url",
            "output_format",
            "file_request_headers",
            "oauth_metadata_urls",
            "file_encryption_key",
            "last_processed_line",
            "import_directives",
            "submission_metadata",
        ] {
            assert!(has_column("bulk_manifests", col), "missing {col}");
        }

        let files_exists: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='bulk_submit_files'",
                [],
                |row| row.get::<_, i32>(0),
            )
            .unwrap()
            > 0;
        assert!(files_exists);

        // Idempotent re-run (mirrors initialize_schema running it on a fresh DB).
        migrate_v8_to_v9(&conn).unwrap();
    }

    #[test]
    fn test_migration_v7_to_v8_backfills_duplicate_file_rows() {
        // Build a v6/v7-era schema (bulk tables without the v8 lease/part columns).
        let conn = Connection::open_in_memory().unwrap();
        create_schema_v1(&conn).unwrap();
        let _ = get_schema_version(&conn).unwrap();
        migrate_v1_to_v2(&conn).unwrap();
        migrate_v2_to_v3(&conn).unwrap();
        migrate_v3_to_v4(&conn).unwrap();
        migrate_v4_to_v5(&conn).unwrap();
        migrate_v5_to_v6(&conn).unwrap();
        migrate_v6_to_v7(&conn).unwrap();
        set_schema_version(&conn, 7).unwrap();

        // Seed a job and THREE output files for the same (job, file_type,
        // resource_type) — all default part_index would collide.
        conn.execute(
            "INSERT INTO bulk_export_jobs
             (id, tenant_id, status, level, request_json, transaction_time, created_at)
             VALUES ('j1', 't1', 'complete', 'system', '{}', '2026-01-01T00:00:00Z',
                     '2026-01-01T00:00:00Z')",
            [],
        )
        .unwrap();
        for i in 0..3 {
            conn.execute(
                "INSERT INTO bulk_export_files
                 (job_id, resource_type, file_type, file_path, resource_count, byte_count)
                 VALUES ('j1', 'Patient', 'output', ?1, 10, 100)",
                rusqlite::params![format!("/exports/j1/Patient-{i}.ndjson")],
            )
            .unwrap();
        }

        // Run the v7 -> v8 migration.
        migrate_v7_to_v8(&conn).unwrap();

        // The backfill must have produced distinct 0-based part_index values
        // per group, so the unique index built without a collision.
        let mut stmt = conn
            .prepare(
                "SELECT part_index FROM bulk_export_files
                 WHERE job_id = 'j1' ORDER BY part_index",
            )
            .unwrap();
        let part_indexes: Vec<i64> = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();
        assert_eq!(part_indexes, vec![0, 1, 2]);

        // The unique index exists.
        let idx_count: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type='index' AND name='idx_export_files_part'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(idx_count, 1);

        // Re-running the migration is a no-op (idempotent).
        migrate_v7_to_v8(&conn).unwrap();

        // New lease columns are present on bulk_export_jobs.
        let has_worker_id: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('bulk_export_jobs')
                 WHERE name='worker_id'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(has_worker_id, 1);
    }

    #[test]
    fn test_initialize_schema_adds_types_done_and_types_total_to_bulk_export_jobs() {
        let conn = Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();

        let columns: Vec<String> = conn
            .prepare("PRAGMA table_info(bulk_export_jobs)")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();

        assert!(
            columns.iter().any(|c| c == "types_done"),
            "bulk_export_jobs must have a types_done column"
        );
        assert!(
            columns.iter().any(|c| c == "types_total"),
            "bulk_export_jobs must have a types_total column"
        );
    }
}
