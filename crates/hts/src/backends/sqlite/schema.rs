//! SQLite DDL and migrations for the HTS terminology schema.
//!
//! # Layout
//!
//! - [`SCHEMA`] — the initial DDL, applied idempotently on every startup via
//!   [`apply`].  Uses `CREATE TABLE IF NOT EXISTS` / `CREATE INDEX IF NOT EXISTS`
//!   throughout so repeated application is a no-op.
//! - [`migrate_search_columns`] — additive migration that adds columns and
//!   indexes required by the search handlers to pre-existing databases.
//!
//! Tables model the core FHIR terminology resources — `code_systems`,
//! `concepts`, `concept_hierarchy`, `value_sets`, `value_set_expansions`,
//! `concept_maps`, and their child tables (properties, designations, group
//! elements) — plus `concept_closure` used by `$closure`.

use crate::backends::concept_closure::{
    ClosureRebuild, Hierarchy, MAX_CLOSURE_ROWS, MAX_REST_CLOSURE_ROWS, Walk, refused_closure,
};
use crate::error::HtsError;

/// SQL DDL for the HTS SQLite schema.
///
/// All statements use `CREATE TABLE IF NOT EXISTS` / `CREATE INDEX IF NOT EXISTS`
/// so this can be applied safely on every startup without error.
///
/// # Multi-version code systems
///
/// `code_systems` allows multiple rows with the same `url` provided each row
/// has a distinct `version`. Uniqueness is enforced via the composite index
/// `idx_code_systems_url_version` (the column-level `UNIQUE` constraint on
/// `url` was dropped to make multi-version coexistence possible). Rows whose
/// `version` is `NULL` are coalesced to the empty string by the index so two
/// imports of the same URL with no version still collide.
pub const SCHEMA: &str = "
-- ── Code Systems ──────────────────────────────────────────────────────────────
CREATE TABLE IF NOT EXISTS code_systems (
    id            TEXT PRIMARY KEY,
    url           TEXT NOT NULL,
    version       TEXT,
    name          TEXT,
    title         TEXT,
    status        TEXT NOT NULL DEFAULT 'active',
    content       TEXT NOT NULL DEFAULT 'complete',
    created_at    TEXT NOT NULL,
    updated_at    TEXT NOT NULL,
    resource_json TEXT,
    -- Provenance precedence among rows sharing `url`; lower wins. 0 = the
    -- source owns this canonical URL (or came from outside any package);
    -- 2 = a package re-published someone else's canonical (e.g. hl7.fhir.r4.core
    -- shipping a truncated copy of a terminology.hl7.org CodeSystem).
    --
    -- Deliberately NULLABLE with no default: NULL means 'no source has claimed
    -- this row yet', which is what every pre-existing row looks like immediately
    -- after the column is added. Readers COALESCE it to 0, so an un-re-imported
    -- database behaves exactly as it did before. Had this defaulted to 0 the
    -- upsert below could not distinguish 'asserted authoritative' from 'never
    -- asserted', and a re-imported copy could not demote itself.
    authority_rank INTEGER,
    -- Whether operations may use the resource: NULL = not assessed yet, '' =
    -- usable, otherwise the reason it is refused (an unknown modifier
    -- extension or unknown implicit rules). See `crate::modifiers` and
    -- `super::use_refusal`.
    use_refusal    TEXT
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_code_systems_url_version
    ON code_systems(url, COALESCE(version, ''));
CREATE INDEX IF NOT EXISTS idx_code_systems_url ON code_systems(url);

-- ── Concepts ───────────────────────────────────────────────────────────────────
CREATE TABLE IF NOT EXISTS concepts (
    id          INTEGER PRIMARY KEY,
    system_id   TEXT NOT NULL REFERENCES code_systems(id) ON DELETE CASCADE,
    code        TEXT NOT NULL,
    display     TEXT,
    definition  TEXT,
    UNIQUE(system_id, code)
);
-- The UNIQUE(system_id, code) constraint already creates an automatic index on
-- exactly those columns, so the old explicit idx_concepts_system_code was a
-- redundant duplicate that doubled index maintenance on every concept insert.
-- Drop it on startup (idempotent); the autoindex serves all the same lookups.
DROP INDEX IF EXISTS idx_concepts_system_code;

-- ── Hierarchy (pre-materialized parent-child links) ───────────────────────────
CREATE TABLE IF NOT EXISTS concept_hierarchy (
    system_id   TEXT NOT NULL REFERENCES code_systems(id) ON DELETE CASCADE,
    parent_code TEXT NOT NULL,
    child_code  TEXT NOT NULL,
    PRIMARY KEY (system_id, parent_code, child_code)
);
CREATE INDEX IF NOT EXISTS idx_hierarchy_child ON concept_hierarchy(system_id, child_code);

-- ── Concept Properties (arbitrary FHIR properties) ────────────────────────────
CREATE TABLE IF NOT EXISTS concept_properties (
    id          INTEGER PRIMARY KEY,
    concept_id  INTEGER NOT NULL REFERENCES concepts(id) ON DELETE CASCADE,
    property    TEXT NOT NULL,
    value_type  TEXT NOT NULL,
    value       TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_concept_properties_lookup
    ON concept_properties(concept_id, property, value);
-- Reverse index: supports property=value filter queries (e.g. EX06 tradename_of).
-- The forward index starts with concept_id and cannot serve property-value lookups.
CREATE INDEX IF NOT EXISTS idx_concept_properties_value
    ON concept_properties(property, value, concept_id);

-- ── Designations (alternate names / translations) ─────────────────────────────
CREATE TABLE IF NOT EXISTS concept_designations (
    id          INTEGER PRIMARY KEY,
    concept_id  INTEGER NOT NULL REFERENCES concepts(id) ON DELETE CASCADE,
    language    TEXT,
    use_system  TEXT,
    use_code    TEXT,
    value       TEXT NOT NULL
);
-- Index on concept_id is essential: it is the sole access path for both the
-- per-concept designation reads ($lookup/$expand/$validate-code) and the
-- delete-before-reinsert that every import performs. Without it each
-- `WHERE concept_id = ?` is a full table scan, making a bulk import of a
-- designation-heavy source (SNOMED CT, LOINC) O(n²) — the dominant import
-- cost. (concept_properties already has an equivalent leading-column index.)
CREATE INDEX IF NOT EXISTS idx_concept_designations_concept
    ON concept_designations(concept_id);

CREATE INDEX IF NOT EXISTS idx_code_systems_created_at ON code_systems(created_at);
-- Covering index for metadata-only list queries (summary=true / _count without resource_json).
-- Allows ORDER BY created_at LIMIT N to be served entirely from the index,
-- with no main B-tree access for the large resource_json column.
CREATE INDEX IF NOT EXISTS idx_code_systems_meta
    ON code_systems(created_at, id, url, version, name, title, status);

-- ── Value Sets ─────────────────────────────────────────────────────────────────

CREATE TABLE IF NOT EXISTS value_sets (
    id            TEXT PRIMARY KEY,
    url           TEXT NOT NULL,
    version       TEXT,
    name          TEXT,
    title         TEXT,
    status        TEXT NOT NULL DEFAULT 'active',
    compose_json  TEXT,
    created_at    TEXT NOT NULL,
    updated_at    TEXT NOT NULL,
    resource_json TEXT,
    -- See code_systems.authority_rank.
    authority_rank INTEGER,
    -- See code_systems.use_refusal.
    use_refusal    TEXT
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_value_sets_url_version
    ON value_sets(url, COALESCE(version, ''));
CREATE INDEX IF NOT EXISTS idx_value_sets_url ON value_sets(url);
CREATE INDEX IF NOT EXISTS idx_value_sets_created_at ON value_sets(created_at);
-- Covering index for metadata-only list queries (analogous to idx_code_systems_meta).
CREATE INDEX IF NOT EXISTS idx_value_sets_meta
    ON value_sets(created_at, id, url, version, name, title, status);

-- ── Value Set Expansions (materialized cache) ─────────────────────────────────
-- `version` carries the resolved CodeSystem version for each cached entry so
-- multi-version overload ValueSets (one VS pinning the same `system` at two
-- distinct `version` values) round-trip correctly through the cache. Note
-- the PRIMARY KEY still excludes `version`: when a VS pins the same code at
-- multiple versions the cache is bypassed at the call sites (writer skips
-- populate_cache, reader recomputes from compose) so the dedupe is fine.
CREATE TABLE IF NOT EXISTS value_set_expansions (
    value_set_id TEXT NOT NULL REFERENCES value_sets(id) ON DELETE CASCADE,
    system_url   TEXT NOT NULL,
    code         TEXT NOT NULL,
    display      TEXT,
    version      TEXT,
    PRIMARY KEY (value_set_id, system_url, code)
);

-- ── Implicit expansion cache ───────────────────────────────────────────────────
-- Caches expansions for implicit ValueSet URLs (e.g. ?fhir_vs patterns) that
-- have no corresponding row in value_sets. Keyed by the full URL string.
CREATE TABLE IF NOT EXISTS implicit_expansion_cache (
    url        TEXT NOT NULL,
    system_url TEXT NOT NULL,
    code       TEXT NOT NULL,
    display    TEXT,
    PRIMARY KEY (url, system_url, code)
);
CREATE INDEX IF NOT EXISTS idx_implicit_expansion_cache_url
    ON implicit_expansion_cache(url);
CREATE INDEX IF NOT EXISTS idx_implicit_expansion_cache_url_code
    ON implicit_expansion_cache(url, code);

-- One row per key of implicit_expansion_cache with the time it was last used
-- (milliseconds since the Unix epoch). The cache keeps a fixed number of keys
-- and drops the ones used longest ago; see trim_implicit_cache_keys.
CREATE TABLE IF NOT EXISTS implicit_expansion_cache_keys (
    url       TEXT PRIMARY KEY,
    last_used INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;

-- ── Concept Maps ───────────────────────────────────────────────────────────────
CREATE TABLE IF NOT EXISTS concept_maps (
    id          TEXT PRIMARY KEY,
    url         TEXT NOT NULL UNIQUE,
    version     TEXT,
    source_uri  TEXT,
    target_uri  TEXT,
    status      TEXT NOT NULL DEFAULT 'active',
    created_at  TEXT NOT NULL,
    -- See code_systems.authority_rank.
    authority_rank INTEGER,
    -- See code_systems.use_refusal.
    use_refusal    TEXT,
    -- 1 once the map's groups are in concept_map_groups; see
    -- `super::translate_store`.
    groups_indexed INTEGER
);

-- ── Concept Map Elements ───────────────────────────────────────────────────────
-- One row per source code and target. `source_code` is empty for an element
-- that names a value set, `target_code` for a target that does and for the
-- statement that a code has no mapping; `extra` (JSON) says which, and holds
-- the comments and the dependsOn / product of the target.
CREATE TABLE IF NOT EXISTS concept_map_elements (
    id            INTEGER PRIMARY KEY,
    map_id        TEXT NOT NULL REFERENCES concept_maps(id) ON DELETE CASCADE,
    source_system TEXT NOT NULL,
    source_code   TEXT NOT NULL,
    target_system TEXT NOT NULL,
    target_code   TEXT NOT NULL,
    equivalence   TEXT NOT NULL DEFAULT 'equivalent',
    extra         TEXT
);

-- `concept_map_groups` (ConceptMap.group without its elements) is created
-- by `super::translate_store::migrate`, which also replaces an earlier form
-- of the table.
CREATE INDEX IF NOT EXISTS idx_map_source
    ON concept_map_elements(map_id, source_system, source_code);
-- Forward and reverse lookup by code (without knowing map_id first).
-- Needed when the caller knows only the source/target code and optionally system.
CREATE INDEX IF NOT EXISTS idx_map_elements_source_code
    ON concept_map_elements(source_code, source_system, map_id);
CREATE INDEX IF NOT EXISTS idx_map_elements_target_code
    ON concept_map_elements(target_code, target_system, map_id);

-- ── FTS5 trigram index for implicit expansion text search ─────────────────────
-- Enables fast substring matching on code and display in implicit_expansion_cache.
-- url and system_url are UNINDEXED (stored, not tokenised).
-- case_sensitive=0 makes queries match regardless of case.
-- Requires SQLite ≥ 3.38 with FTS5 (provided by the bundled rusqlite feature).
CREATE VIRTUAL TABLE IF NOT EXISTS implicit_expansion_fts
USING fts5(url UNINDEXED, system_url UNINDEXED, code, display,
           tokenize='trigram case_sensitive 0');

-- ── FTS5 word-prefix index for implicit expansion short-filter search ───────────
-- Complements implicit_expansion_fts (trigram, >= 3-char terms) for 1-2 char
-- filters. Uses unicode61 so prefix queries match tokens starting with the
-- filter term rather than requiring a full trigram.
-- Populated alongside implicit_expansion_fts in ensure_implicit_fts().
CREATE VIRTUAL TABLE IF NOT EXISTS implicit_expansion_word_fts
USING fts5(url UNINDEXED, system_url UNINDEXED, code, display,
           tokenize='unicode61 remove_diacritics 1');

-- ── FTS5 trigram index for direct concept text search ─────────────────────────
-- Enables fast substring matching on concepts.code and concepts.display.
-- Used by expand_inline_filtered for full-system includes with a text filter.
-- system_id is UNINDEXED: stored for post-filter, not tokenised.
-- Populated lazily per system_id on first filtered expand; cleared on startup.
CREATE VIRTUAL TABLE IF NOT EXISTS concepts_fts
USING fts5(system_id UNINDEXED, code, display,
           tokenize='trigram case_sensitive 0');

-- ── FTS5 word-prefix index for short-filter concept search ───────────────────
-- Complements concepts_fts (trigram, ≥ 3-char terms) for 1–2 character filters.
-- Uses the unicode61 tokenizer so that `a*` matches any token starting with 'a'
-- rather than requiring a full trigram.  system_id is UNINDEXED (stored only).
-- Populated at startup alongside concepts_fts; cleared on startup.
CREATE VIRTUAL TABLE IF NOT EXISTS concepts_word_fts
USING fts5(system_id UNINDEXED, code, display,
           tokenize='unicode61 remove_diacritics 1');

-- ── FTS5 search index over preferred terms and synonym designations ──────────
-- Backs the ranked typeahead/text-filter path (fts_candidates_ranked_for_system).
-- Unlike concepts_fts (display only) this also indexes every designation value,
-- so a synonym hit surfaces its concept. One row per (concept, term): preferred
-- terms use the concept id as rowid, designation rows use -cd.id so the two
-- never collide. bm25() ranks hits; system_id is UNINDEXED (post-filter only).
-- Trigram like concepts_fts, which serves the same MATCH expression as the
-- fallback when this index is empty — callers guard on filter length >= 3.
-- Populated at startup by prebuild_concepts_fts; cleared on startup.
CREATE VIRTUAL TABLE IF NOT EXISTS concepts_search_fts
USING fts5(system_id UNINDEXED, code, term,
           tokenize='trigram case_sensitive 0');

-- ── FTS build tracker ─────────────────────────────────────────────────────────
-- O(1) lookup to check whether concepts_fts is populated for a given system_id.
-- Replaces the slow FTS content scan (O(N_total_concepts)) used previously.
-- Cleared on startup alongside concepts_fts; populated in ensure_concepts_fts
-- and prebuild_concepts_fts.
CREATE TABLE IF NOT EXISTS concepts_fts_built (
    system_id TEXT PRIMARY KEY
);

-- ── Transitive ancestor closure ───────────────────────────────────────────────
-- Precomputed (ancestor, descendant) pairs for every code system, including
-- self-links (code, code).  Populated at import time for each code system so
-- that is-a, descendent-of, generalizes, and $subsumes queries are O(1) index
-- lookups rather than O(depth) recursive CTEs at request time.
CREATE TABLE IF NOT EXISTS concept_closure (
    system_id       TEXT NOT NULL,
    ancestor_code   TEXT NOT NULL,
    descendant_code TEXT NOT NULL,
    PRIMARY KEY (system_id, ancestor_code, descendant_code)
);
-- Reverse lookup: all ancestors of a given descendant code.
CREATE INDEX IF NOT EXISTS idx_closure_descendant
    ON concept_closure(system_id, descendant_code);
-- Systems whose closure was kept across a deferred (chunked) write and no
-- longer covers every concept; rebuilt at the next finalize or startup.
CREATE TABLE IF NOT EXISTS concept_closure_stale (
    system_id TEXT PRIMARY KEY
);
-- Systems whose closure was not built because of its size. Reads that need it
-- are refused instead of answering from an absent or outdated closure. It is
-- not measured again under `row_limit` or less until the system is written.
CREATE TABLE IF NOT EXISTS concept_closure_refused (
    system_id TEXT PRIMARY KEY,
    row_limit INTEGER NOT NULL
);

-- ── $closure tables ───────────────────────────────────────────────────────────
-- The closure tables clients keep on the server with `$closure`: the concepts
-- a client has sent, each with the ancestors it had when it was added, and
-- the entries (narrower code, broader code) between them, each stamped with
-- the table version that added it. A table that is initialised again gets a
-- new id (AUTOINCREMENT never reuses one), so its rows are never taken for
-- those of the table it replaced. Mirrored in backends/postgres/schema.rs.
CREATE TABLE IF NOT EXISTS closure_tables (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    name           TEXT    NOT NULL UNIQUE,
    version        INTEGER NOT NULL DEFAULT 0,
    concept_count  INTEGER NOT NULL DEFAULT 0,
    ancestor_count INTEGER NOT NULL DEFAULT 0,
    entry_count    INTEGER NOT NULL DEFAULT 0,
    updated_at     TEXT    NOT NULL
);
-- The `tx-resource` code systems a table was initialised with.
CREATE TABLE IF NOT EXISTS closure_table_resources (
    table_id      INTEGER NOT NULL,
    seq           INTEGER NOT NULL,
    resource_json TEXT    NOT NULL,
    PRIMARY KEY (table_id, seq)
);
CREATE TABLE IF NOT EXISTS closure_table_concepts (
    table_id   INTEGER NOT NULL,
    system_url TEXT    NOT NULL,
    code       TEXT    NOT NULL,
    version    INTEGER NOT NULL,
    PRIMARY KEY (table_id, system_url, code)
);
CREATE INDEX IF NOT EXISTS idx_closure_table_concepts_version
    ON closure_table_concepts(table_id, version);
CREATE TABLE IF NOT EXISTS closure_table_ancestors (
    table_id   INTEGER NOT NULL,
    system_url TEXT    NOT NULL,
    code       TEXT    NOT NULL,
    ancestor   TEXT    NOT NULL,
    PRIMARY KEY (table_id, system_url, code, ancestor)
);
-- Reverse lookup: the concepts of a table that have a given ancestor.
CREATE INDEX IF NOT EXISTS idx_closure_table_ancestors_ancestor
    ON closure_table_ancestors(table_id, system_url, ancestor);
CREATE TABLE IF NOT EXISTS closure_table_entries (
    table_id    INTEGER NOT NULL,
    system_url  TEXT    NOT NULL,
    source_code TEXT    NOT NULL,
    target_code TEXT    NOT NULL,
    version     INTEGER NOT NULL,
    PRIMARY KEY (table_id, system_url, source_code, target_code)
);
CREATE INDEX IF NOT EXISTS idx_closure_table_entries_version
    ON closure_table_entries(table_id, version);

-- ── Bootstrap import ledger ───────────────────────────────────────────────────
-- Records which files in HTS_BOOTSTRAP_DIR have already been imported, keyed on
-- file name with the SHA-256 of the file's contents. On every startup the
-- bootstrap sync stats each file in the directory and skips re-importing those
-- whose (size_bytes, mtime_unix) match the recorded values, falling back to a
-- full content hash only when the cheap stat disagrees — so unchanged files
-- (including multi-GB SNOMED/LOINC archives) are recognized without re-reading
-- their contents, while newly added files and updated terminology releases are
-- still picked up. `languages` records the BCP-47 filter that was applied so a
-- changed HTS_IMPORT_LANGUAGES re-triggers import of affected files, and
-- `snomed_edition` does the same for HTS_SNOMED_ARCHIVE_EDITIONS and for the
-- rules that detect the edition.
CREATE TABLE IF NOT EXISTS bootstrap_imports (
    path          TEXT PRIMARY KEY,
    content_hash  TEXT NOT NULL,
    size_bytes    INTEGER NOT NULL,
    mtime_unix    INTEGER,
    languages     TEXT NOT NULL DEFAULT '',
    snomed_edition TEXT NOT NULL DEFAULT '',
    imported_at   TEXT NOT NULL DEFAULT (datetime('now'))
);

-- Resources a bootstrap file's last import left out because a REST resource
-- held their canonical or id. The file is skipped while every one of them is
-- still held, and imported again once one is free. `version` is '' when the
-- source states none.
CREATE TABLE IF NOT EXISTS bootstrap_refusals (
    path          TEXT NOT NULL,
    resource_type TEXT NOT NULL,
    source_id     TEXT NOT NULL,
    url           TEXT NOT NULL,
    version       TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (path, resource_type, source_id, url, version)
);
";

/// Apply the HTS schema to the given database connection.
///
/// Safe to call on every startup — all statements are idempotent.
pub fn apply(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    conn.execute_batch(SCHEMA)
}

/// Create the index that finds a code written in another case than it is
/// stored in, for code systems that are not case sensitive (#4130).
///
/// It is a partial index: only concepts whose code has an upper-case ASCII
/// letter are in it, keyed by `(system_id, code COLLATE NOCASE)`. A code
/// without one is its own lower-case form and is found through the unique
/// `(system_id, code)` index, so numeric code systems (SNOMED CT, RxNorm,
/// NDC) add no entry. See [`crate::backends::code_case`].
///
/// On a database from before the index existed this reads `concepts` once
/// and empties the stored expansions, in one transaction. That is a one-off,
/// logged with its duration; later starts find the index and do nothing. An older `hts` binary keeps working on the database
/// afterwards: SQLite maintains the index for its writes too.
pub fn ensure_code_case_index(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    let name = super::code_case::CODE_CASE_INDEX;
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = ?1)",
        [name],
        |row| row.get(0),
    )?;
    if exists {
        return Ok(());
    }
    let has_concepts: bool =
        conn.query_row("SELECT EXISTS(SELECT 1 FROM concepts)", [], |row| {
            row.get(0)
        })?;
    if has_concepts {
        tracing::info!(
            index = name,
            "Building the index for codes written in another case; this reads every concept once"
        );
    }
    let started = std::time::Instant::now();
    // One transaction: the index is what says "done" to the next start, so
    // it must not exist unless the stored expansions are gone. A start that
    // is interrupted here leaves neither change behind and the next start
    // does both again.
    //
    // The expansions go because a release that compared every code exactly
    // stored them, and they may lack codes this one finds. They are a cache:
    // the next `$expand` of each value set computes it again.
    let tx = conn.unchecked_transaction()?;
    let dropped = tx.execute("DELETE FROM value_set_expansions", [])?
        + tx.execute("DELETE FROM implicit_expansion_cache", [])?;
    tx.execute_batch(&format!(
        "CREATE INDEX IF NOT EXISTS {name} \
             ON concepts(system_id, code COLLATE NOCASE) WHERE code <> lower(code);"
    ))?;
    tx.commit()?;
    if has_concepts || dropped > 0 {
        tracing::info!(
            index = name,
            elapsed_ms = started.elapsed().as_millis() as u64,
            stored_expansion_rows_dropped = dropped,
            "Built the index for codes written in another case"
        );
    }
    Ok(())
}

/// Build (or rebuild) the transitive ancestor closure for one code system.
///
/// Deletes any existing closure rows for `system_id`, then recomputes the
/// full set of `(ancestor, descendant)` pairs — including self-links
/// `(code, code)`.
///
/// Uses a Rust-based BFS instead of a recursive SQL CTE.  The CTE approach
/// requires SQLite to maintain an in-memory deduplication set that grows to
/// O(closure_size) rows — for SNOMED CT (~20M pairs) this takes 15–20 minutes.
/// The BFS (see [`Walk`]) completes the same work in ~30–60 seconds.
///
/// A hierarchy whose closure would take more than [`MAX_CLOSURE_ROWS`] rows is
/// refused with [`HtsError::TooCostly`], before anything is written.
///
/// All BFS inserts are issued inside a single `BEGIN IMMEDIATE` transaction so
/// that the ~20 M rows for SNOMED CT pay at most one WAL fsync instead of one
/// per row.  Without this, autocommit INSERTs on EBS-backed CI storage
/// (~1 500 IOPS) would take ~7 hours for SNOMED.
pub fn build_concept_closure(conn: &rusqlite::Connection, system_id: &str) -> Result<(), HtsError> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
        .map_err(db)?;
    write_concept_closure(&tx, system_id, MAX_CLOSURE_ROWS)?;
    tx.commit().map_err(db)
}

fn db(error: rusqlite::Error) -> HtsError {
    HtsError::StorageError(error.to_string())
}

/// Builds the closure within the caller's transaction, including uncommitted
/// concepts. One of more than `max_rows` rows is refused with
/// [`HtsError::TooCostly`], before anything is written.
pub(crate) fn write_concept_closure(
    conn: &rusqlite::Connection,
    system_id: &str,
    max_rows: usize,
) -> Result<(), HtsError> {
    let concepts = concept_codes(conn, system_id).map_err(db)?;
    let mut hierarchy = Hierarchy::new(&concepts);
    load_hierarchy(conn, system_id, &mut hierarchy).map_err(db)?;
    hierarchy.ensure_closure_within(max_rows)?;
    store_concept_closure(conn, system_id, &concepts, &hierarchy).map_err(db)
}

/// Refuses `system_id` with [`HtsError::TooCostly`] when its closure would
/// take more than `max_rows` rows. Builds nothing.
pub(crate) fn ensure_closure_within(
    conn: &rusqlite::Connection,
    system_id: &str,
    max_rows: usize,
) -> Result<(), HtsError> {
    let concepts = concept_codes(conn, system_id).map_err(db)?;
    let mut hierarchy = Hierarchy::new(&concepts);
    load_hierarchy(conn, system_id, &mut hierarchy).map_err(db)?;
    hierarchy.ensure_closure_within(max_rows)
}

fn concept_codes(conn: &rusqlite::Connection, system_id: &str) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare_cached("SELECT code FROM concepts WHERE system_id = ?1")?;
    stmt.query_map(rusqlite::params![system_id], |r| r.get(0))?
        .collect()
}

fn load_hierarchy(
    conn: &rusqlite::Connection,
    system_id: &str,
    hierarchy: &mut Hierarchy<'_>,
) -> rusqlite::Result<()> {
    let mut stmt = conn.prepare_cached(
        "SELECT parent_code, child_code FROM concept_hierarchy WHERE system_id = ?1",
    )?;
    let mut rows = stmt.query(rusqlite::params![system_id])?;
    while let Some(row) = rows.next()? {
        hierarchy.add_edge(row.get_ref(0)?.as_str()?, row.get_ref(1)?.as_str()?);
    }
    Ok(())
}

/// Replaces the stored closure of `system_id`. The caller owns the
/// transaction covering all inserts.
fn store_concept_closure(
    conn: &rusqlite::Connection,
    system_id: &str,
    concepts: &[String],
    hierarchy: &Hierarchy<'_>,
) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM concept_closure WHERE system_id = ?1",
        rusqlite::params![system_id],
    )?;
    let mut cycles = crate::backends::closure::HierarchyCycles::default();
    let mut insert_stmt = conn.prepare_cached(
        "INSERT INTO concept_closure (system_id, ancestor_code, descendant_code)
         VALUES (?1, ?2, ?3)",
    )?;
    let mut walk = Walk::new(hierarchy);
    for (position, ancestor) in concepts.iter().enumerate() {
        for &descendant in walk.descendants(position) {
            insert_stmt.execute(rusqlite::params![
                system_id,
                ancestor,
                &concepts[descendant]
            ])?;
        }
        if walk.started_in_a_cycle() {
            cycles.found(ancestor);
        }
    }
    cycles.report(system_id);
    conn.execute(
        "DELETE FROM concept_closure_stale WHERE system_id = ?1",
        rusqlite::params![system_id],
    )?;
    clear_refused_closure(conn, system_id)
}

/// Names the code system whose refused closure is `?1`, if it is refused.
///
/// The name comes from a subquery and not from a join because of what SQLite
/// does with its `ANALYZE` samples (`SQLITE_ENABLE_STAT4`): when the planner
/// looks a parameter up in them, every new binding recompiles the statement,
/// so `prepare_cached` saves nothing. It is even worse than preparing it each
/// time, because statements prepared to be kept are compiled without the
/// lookaside memory of the connection and every allocation takes the global
/// allocator lock (#3994). A lookup of one table by its whole key, as both
/// parts are here, is planned without the samples.
const REFUSED_CLOSURE_SQL: &str = "SELECT (SELECT cs.url || COALESCE('|' || cs.version, '')
             FROM   code_systems cs
             WHERE  cs.id = r.system_id)
     FROM   concept_closure_refused r
     WHERE  r.system_id = ?1";

/// Refuses a read that needs the closure of `system_id` when that closure was
/// not built because of its size. Every query on `concept_closure` that
/// answers a request comes after this check, one primary-key lookup. It reads
/// the table each time, because another process (`hts import`) can write it.
///
/// # Errors
///
/// [`HtsError::TooCostly`] naming the code system.
pub(crate) fn ensure_closure_usable(
    conn: &rusqlite::Connection,
    system_id: &str,
) -> Result<(), HtsError> {
    use rusqlite::OptionalExtension as _;

    let refused: Option<Option<String>> = conn
        .prepare_cached(REFUSED_CLOSURE_SQL)
        .and_then(|mut stmt| stmt.query_row([system_id], |r| r.get(0)).optional())
        .map_err(db)?;
    refused
        .flatten()
        .map_or(Ok(()), |canonical| Err(refused_closure(&canonical)))
}

/// Forgets that the closure of `system_id` was refused.
pub(crate) fn clear_refused_closure(
    conn: &rusqlite::Connection,
    system_id: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM concept_closure_refused WHERE system_id = ?1",
        [system_id],
    )
    .map(drop)
}

/// Records that the closure of `system_id` takes more than `max_rows` rows, in
/// the transaction that measured it, so that a write in between stays marked
/// as stale. The first time, the stored expansions go too: any of them may have been answered from the
/// closure the system had, or as if it had no hierarchy.
fn mark_closure_refused(
    tx: &rusqlite::Connection,
    system_id: &str,
    max_rows: usize,
) -> Result<(), HtsError> {
    let row_limit = row_limit(max_rows);
    let known = tx
        .execute(
            "UPDATE concept_closure_refused SET row_limit = ?2 WHERE system_id = ?1",
            rusqlite::params![system_id, row_limit],
        )
        .map_err(db)?;
    if known == 0 {
        tx.execute(
            "INSERT INTO concept_closure_refused (system_id, row_limit) VALUES (?1, ?2)",
            rusqlite::params![system_id, row_limit],
        )
        .map_err(db)?;
        let url: String = tx
            .query_row(
                "SELECT url FROM code_systems WHERE id = ?1",
                [system_id],
                |r| r.get(0),
            )
            .map_err(db)?;
        crate::import::fhir_bundle::invalidate_expansion_cache_for_system(tx, &url)?;
        // An expansion that excludes by hierarchy may hold no concept of the
        // system, so it cannot be told from the others.
        tx.execute("DELETE FROM value_set_expansions", [])
            .map_err(db)?;
    }
    tx.execute(
        "DELETE FROM concept_closure_stale WHERE system_id = ?1",
        [system_id],
    )
    .map(drop)
    .map_err(db)
}

/// `max_rows` as stored in `concept_closure_refused.row_limit`.
fn row_limit(max_rows: usize) -> i64 {
    i64::try_from(max_rows).unwrap_or(i64::MAX)
}

/// Which code systems were written with `POST` or `PUT`: the resource store,
/// when this database holds one, has them under their public id.
struct RestWritten {
    has_resources: bool,
}

impl RestWritten {
    fn of(conn: &rusqlite::Connection) -> rusqlite::Result<Self> {
        let has_resources = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'resources')",
            [],
            |row| row.get(0),
        )?;
        Ok(Self { has_resources })
    }

    fn wrote(&self, conn: &rusqlite::Connection, system_id: &str) -> rusqlite::Result<bool> {
        use crate::backends::resource_identity::ResourceKind;
        if !self.has_resources {
            return Ok(false);
        }
        conn.prepare_cached(&format!(
            "SELECT EXISTS(
                 SELECT 1
                 FROM   (SELECT {} AS public_id FROM code_systems WHERE id = ?1) AS stored
                 JOIN   resources r ON r.id = stored.public_id
                 WHERE  r.tenant_id = ?2 AND r.resource_type = ?3 AND r.is_deleted = 0)",
            ResourceKind::CodeSystem.sqlite_identity_expression(),
        ))?
        .query_row(
            rusqlite::params![
                system_id,
                helios_persistence::tenant::SYSTEM_TENANT,
                ResourceKind::CodeSystem.resource_type()
            ],
            |row| row.get(0),
        )
    }
}

/// [`build_concept_closure`] with another limit, that also records a refusal.
fn build_or_refuse_closure(
    conn: &rusqlite::Connection,
    system_id: &str,
    max_rows: usize,
) -> Result<(), HtsError> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
        .map_err(db)?;
    let built = write_concept_closure(&tx, system_id, max_rows);
    match &built {
        // Refused before anything was written.
        Err(HtsError::TooCostly(_)) => mark_closure_refused(&tx, system_id, max_rows)?,
        Err(_) => return built,
        Ok(()) => {}
    }
    tx.commit().map_err(db)?;
    built
}

/// One-time backfill: write the hierarchy edges that the code systems stored
/// by an earlier release state in properties that release did not read (see
/// [`PropertyBackfill`](crate::import::hierarchy_edges::PropertyBackfill)).
///
/// The edges are added to `concept_hierarchy`; nothing is removed and no
/// table changes shape, so an earlier release keeps working on the database.
/// A code system that gains an edge is marked in `concept_closure_stale`, and
/// [`migrate_concept_closure`], which runs next, rebuilds its closure and
/// drops the expansions cached from the old one.
///
/// Everything, the ledger row that records the run included, is one
/// transaction: a server that stops part-way leaves the database as it was
/// and the next start does the whole of it. The closure rebuilds are their
/// own transactions, and the stale marks make the next start take up the
/// ones that are left.
///
/// Reads only the rows of the properties concerned, through the
/// `(property, value)` index: a database with SNOMED CT and no code system
/// of this kind reads nothing of SNOMED CT.
pub fn migrate_property_hierarchy(conn: &mut rusqlite::Connection) -> rusqlite::Result<()> {
    use crate::import::hierarchy_edges::{
        CodeSpellings, PROPERTY_HIERARCHY_MARKER, PropertyBackfill, stated_edge,
    };
    use rusqlite::OptionalExtension;

    let ran = |conn: &rusqlite::Connection| -> rusqlite::Result<bool> {
        Ok(conn
            .query_row(
                "SELECT 1 FROM bootstrap_imports WHERE path = ?1",
                [PROPERTY_HIERARCHY_MARKER],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false))
    };
    if ran(conn)? {
        return Ok(());
    }
    let started = std::time::Instant::now();
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if ran(&tx)? {
        return Ok(());
    }

    let mut backfill = PropertyBackfill::default();
    {
        let mut stmt = tx.prepare(
            "SELECT id, json_extract(resource_json, '$.property'),
                    json_extract(resource_json, '$.caseSensitive')
             FROM   code_systems
             WHERE  resource_json IS NOT NULL AND json_valid(resource_json)
               AND  json_type(resource_json, '$.property') = 'array'",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let declared: Option<serde_json::Value> = row
                .get::<_, Option<String>>(1)?
                .and_then(|text| serde_json::from_str(&text).ok());
            // SQLite hands a JSON boolean back as 0 or 1.
            let case_sensitive = row.get::<_, Option<i64>>(2).ok().flatten().map(|v| v != 0);
            backfill.declare(row.get(0)?, declared.as_ref(), case_sensitive);
        }
    }

    // (concept code, kind, value) of every stored property that states an
    // edge, by code system.
    let mut stated: std::collections::BTreeMap<String, Vec<(String, _, String)>> =
        std::collections::BTreeMap::new();
    for property in backfill.property_codes() {
        let mut stmt = tx.prepare(
            "SELECT c.system_id, c.code, p.value
             FROM   concept_properties p INDEXED BY idx_concept_properties_value
             CROSS JOIN concepts c
             WHERE  p.property = ?1 AND p.value_type = 'code' AND c.id = p.concept_id",
        )?;
        let mut rows = stmt.query([&property])?;
        while let Some(row) = rows.next()? {
            let system_id: String = row.get(0)?;
            if let Some(kind) = backfill.kind(&system_id, &property) {
                stated
                    .entry(system_id)
                    .or_default()
                    .push((row.get(1)?, kind, row.get(2)?));
            }
        }
    }

    let mut systems = 0usize;
    let mut edges = 0usize;
    for (system_id, rows) in &stated {
        let case_sensitive = backfill.case_sensitive(system_id);
        let codes: Vec<String> = if case_sensitive == Some(true) {
            Vec::new()
        } else {
            tx.prepare("SELECT code FROM concepts WHERE system_id = ?1")?
                .query_map([system_id], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        let spellings = (case_sensitive != Some(true))
            .then(|| CodeSpellings::new(codes.iter().map(String::as_str), case_sensitive));
        let mut insert = tx.prepare_cached(
            "INSERT OR IGNORE INTO concept_hierarchy (system_id, parent_code, child_code)
             VALUES (?1, ?2, ?3)",
        )?;
        let mut added = 0usize;
        for (concept, kind, value) in rows {
            if let Some((parent, child)) = stated_edge(*kind, concept, value, spellings.as_ref()) {
                added += insert.execute(rusqlite::params![system_id, parent, child])?;
            }
        }
        if added > 0 {
            tx.execute(
                "INSERT OR IGNORE INTO concept_closure_stale (system_id) VALUES (?1)",
                [system_id],
            )?;
            systems += 1;
            edges += added;
        }
    }

    tx.execute(
        "INSERT INTO bootstrap_imports (path, content_hash, size_bytes) VALUES (?1, '', 0)",
        [PROPERTY_HIERARCHY_MARKER],
    )?;
    tx.commit()?;

    if systems > 0 {
        tracing::info!(
            code_systems = systems,
            edges,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "Added the hierarchy edges that stored code systems state in parent/child \
             properties under other codes than `parent`; their closures are rebuilt next"
        );
    }
    Ok(())
}

/// Populate `concept_closure` for all code systems that have concepts but no
/// closure rows yet, and for those marked stale.
///
/// A code system without hierarchy has a closure too: one row per concept,
/// the concept as its own ancestor. Every read of the hierarchy (`is-a`,
/// `is-not-a`, `generalizes`, `$subsumes`) then finds a concept to be within
/// itself whether or not its code system has edges, without a second rule
/// for code systems that have none (#4131).
///
/// Checks per-system rather than globally, so a database that already has
/// closure for SNOMED but is missing it for a newly imported system is handled
/// correctly without rebuilding the existing closure.
///
/// Called once at startup so that existing databases (imported before the
/// closure table was introduced) are migrated automatically, and again after a
/// chunked `POST /import?finalize=true` — see
/// [`BundleImportBackend::rebuild_missing_closures`](crate::import::BundleImportBackend::rebuild_missing_closures).
///
/// A system refused for the size of its closure is logged and marked, so that
/// [`ensure_closure_usable`] refuses the reads that need it: it cannot keep the
/// server from starting, and the callers that finish an import turn it into an
/// error. One that was refused before, under this limit or a higher one, and
/// has not been written since is not measured again, only logged and reported
/// apart. Every deferred write marks the system as stale, which is how one
/// written again is told from it.
pub fn migrate_concept_closure(conn: &rusqlite::Connection) -> Result<ClosureRebuild, HtsError> {
    migrate_concept_closure_within(conn, MAX_CLOSURE_ROWS)
}

pub(crate) fn migrate_concept_closure_within(
    conn: &rusqlite::Connection,
    max_rows: usize,
) -> Result<ClosureRebuild, HtsError> {
    // Find every system that has concepts but no closure rows at all (two
    // index probes per code system, whatever the number of concepts), the
    // limit it was refused under if it was, and whether it was written since.
    let systems_needing_closure: Vec<(String, Option<i64>, bool)> = {
        let mut stmt = conn
            .prepare(
                "WITH needing AS (
             SELECT s.id AS system_id
             FROM   code_systems s
             WHERE  EXISTS (SELECT 1 FROM concepts k WHERE k.system_id = s.id)
               AND  NOT EXISTS (
                        SELECT 1 FROM concept_closure c
                        WHERE  c.system_id = s.id
                        LIMIT  1
                    )
             UNION
             SELECT system_id FROM concept_closure_stale
             UNION
             SELECT system_id FROM concept_closure_refused)
             SELECT system_id,
                    (SELECT r.row_limit FROM concept_closure_refused r
                     WHERE  r.system_id = needing.system_id),
                    EXISTS (SELECT 1 FROM concept_closure_stale s
                            WHERE  s.system_id = needing.system_id)
             FROM   needing",
            )
            .map_err(db)?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .and_then(Iterator::collect)
            .map_err(db)?
    };
    let mut outcome = ClosureRebuild::default();
    let rest = RestWritten::of(conn).map_err(db)?;

    let started = std::time::Instant::now();
    for (sid, refused_under, stale) in &systems_needing_closure {
        // A code system written with `POST` or `PUT` gets no more rows here
        // than that request would have given it: an earlier release stored
        // it without reading the hierarchy its properties state (#4131), so
        // its closure was never measured.
        let max_rows = if rest.wrote(conn, sid).map_err(db)? {
            max_rows.min(MAX_REST_CLOSURE_ROWS)
        } else {
            max_rows
        };
        let still_refused =
            !stale && refused_under.is_some_and(|limit| limit >= row_limit(max_rows));
        let (built, refused) = if still_refused {
            (ensure_closure_usable(conn, sid), &mut outcome.still_refused)
        } else {
            (
                build_or_refuse_closure(conn, sid, max_rows),
                &mut outcome.refused,
            )
        };
        match built {
            Err(HtsError::TooCostly(reason)) => {
                let canonical: String = conn
                    .query_row(
                        "SELECT url || COALESCE('|' || version, '') FROM code_systems WHERE id = ?1",
                        [sid],
                        |r| r.get(0),
                    )
                    .map_err(db)?;
                tracing::error!(
                    code_system = %canonical, reason,
                    "Skipping the concept closure; requests that need this code system's \
                     hierarchy index are refused"
                );
                refused.push(canonical);
                continue;
            }
            // Written or built by another process since the query above.
            Ok(()) if still_refused => continue,
            result => result?,
        }
        outcome.rebuilt += 1;
        // Expansions answered from the stale closure were persisted; drop
        // them so the rebuilt closure is what the next `$expand` reads.
        let url: Option<String> = conn
            .query_row("SELECT url FROM code_systems WHERE id = ?1", [sid], |r| {
                r.get(0)
            })
            .ok();
        if let Some(url) = url {
            if let Err(e) =
                crate::import::fhir_bundle::invalidate_expansion_cache_for_system(conn, &url)
            {
                tracing::warn!(system_id = %sid, error = %e, "Failed to invalidate expansions after closure rebuild");
            }
        }
    }

    if outcome.rebuilt > 0 {
        tracing::info!(
            code_systems = outcome.rebuilt,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "Built the concept closure of the code systems that had none or a stale one"
        );
    }
    Ok(outcome)
}

/// Add search-related columns to the existing tables.
///
/// `title` and `resource_json` are added to all three resource tables.
/// `name` is added to `concept_maps` (it was absent from the original schema).
///
/// Uses `ALTER TABLE … ADD COLUMN` and silently ignores
/// "duplicate column name" errors so this is safe to run on every startup.
pub fn migrate_search_columns(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    let migrations = [
        "ALTER TABLE code_systems ADD COLUMN title TEXT",
        "ALTER TABLE code_systems ADD COLUMN resource_json TEXT",
        "ALTER TABLE value_sets ADD COLUMN title TEXT",
        "ALTER TABLE value_sets ADD COLUMN resource_json TEXT",
        "ALTER TABLE concept_maps ADD COLUMN name TEXT",
        "ALTER TABLE concept_maps ADD COLUMN title TEXT",
        "ALTER TABLE concept_maps ADD COLUMN resource_json TEXT",
        // Track the resolved CodeSystem version that produced each expansion
        // entry. Required so multi-version overload ValueSets (a single VS
        // including the same `system` at two `version` pins) can return
        // multiple `(system, code)` rows from the cache. Without it the
        // PRIMARY KEY (vs_id, system_url, code) silently dedupes.
        "ALTER TABLE value_set_expansions ADD COLUMN version TEXT",
    ];
    for sql in &migrations {
        match conn.execute_batch(sql) {
            Ok(_) => {}
            // SQLite error 1 with "duplicate column name" means the column already
            // exists — skip silently so this migration is idempotent.
            Err(e) if e.to_string().contains("duplicate column name") => {}
            Err(e) => return Err(e),
        }
    }

    // Idempotent index additions (IF NOT EXISTS handles repeated runs).
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_concept_properties_value
             ON concept_properties(property, value, concept_id);
         CREATE INDEX IF NOT EXISTS idx_map_elements_source_code
             ON concept_map_elements(source_code, source_system, map_id);
         CREATE INDEX IF NOT EXISTS idx_map_elements_target_code
             ON concept_map_elements(target_code, target_system, map_id);
         CREATE INDEX IF NOT EXISTS idx_code_systems_created_at
             ON code_systems(created_at);
         CREATE INDEX IF NOT EXISTS idx_value_sets_created_at
             ON value_sets(created_at);
         CREATE INDEX IF NOT EXISTS idx_code_systems_meta
             ON code_systems(created_at, id, url, version, name, title, status);
         CREATE INDEX IF NOT EXISTS idx_value_sets_meta
             ON value_sets(created_at, id, url, version, name, title, status);",
    )?;

    Ok(())
}

/// Add the `authority_rank` provenance column to `code_systems`, `value_sets`
/// and `concept_maps`, and force a re-import of packaged terminology when a
/// column is newly added.
///
/// `authority_rank` records whether the package that shipped a row actually owns
/// the canonical URL it claims (see
/// [`crate::import::bundle_parser::authority_rank_for`]). It cannot be derived
/// after the fact — nothing already in the row says which package supplied it —
/// so an existing database has to re-import its packages to learn the truth.
///
/// The `ALTER TABLE` returning `Ok` is precisely the signal that this database
/// predates provenance. In that case we drop the `.tgz` entries from the
/// `bootstrap_imports` ledger so the next startup re-imports those packages and
/// stamps the ranks. Without this the column would stay NULL on every existing
/// row, readers would coalesce it to 0, and the fix would be a silent no-op on any
/// server with a persistent database — the ledger skips files whose size and mtime
/// are unchanged, so the packages would never re-import and never stamp provenance.
///
/// Only `.tgz` rows are cleared. The multi-GB SNOMED/LOINC/RxNorm archives keep
/// their ledger entries and are not re-imported — they arrive through native
/// importers that are authoritative by construction, so they have nothing to
/// learn from a re-import.
pub fn migrate_authority_rank(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    let mut column_added = false;
    for sql in &[
        "ALTER TABLE code_systems ADD COLUMN authority_rank INTEGER",
        "ALTER TABLE value_sets ADD COLUMN authority_rank INTEGER",
        "ALTER TABLE concept_maps ADD COLUMN authority_rank INTEGER",
    ] {
        match conn.execute_batch(sql) {
            Ok(_) => column_added = true,
            Err(e) if e.to_string().contains("duplicate column name") => {}
            Err(e) => return Err(e),
        }
    }

    if column_added {
        let cleared = conn.execute("DELETE FROM bootstrap_imports WHERE path LIKE '%.tgz'", [])?;
        if cleared > 0 {
            tracing::info!(
                cleared_ledger_entries = cleared,
                "Added authority_rank; cleared .tgz bootstrap ledger entries so packages \
                 re-import and record which canonical URLs they own"
            );
        }
    }

    Ok(())
}

/// Report the rows that still have no `authority_rank`.
///
/// Clearing the `.tgz` ledger entries in [`migrate_authority_rank`] only
/// re-imports packages the bootstrap directory still holds. Content imported
/// with `hts import`, through `POST /import`, or from a package since removed
/// from the bootstrap directory has no ledger row and stays unranked until it
/// is imported again.
pub fn unranked_content(
    conn: &rusqlite::Connection,
) -> rusqlite::Result<crate::backends::UnrankedContent> {
    use crate::backends::{UNRANKED_COUNTS_SQL, UNRANKED_SAMPLE_SQL, UnrankedContent};

    let (code_systems, value_sets, concept_maps): (i64, i64, i64) =
        conn.query_row(UNRANKED_COUNTS_SQL, [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
    let mut unranked = UnrankedContent {
        code_systems,
        value_sets,
        concept_maps,
        sample_urls: Vec::new(),
    };
    if !unranked.is_empty() {
        let mut stmt = conn.prepare(UNRANKED_SAMPLE_SQL)?;
        unranked.sample_urls = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
    }
    Ok(unranked)
}

/// One-time backfill: rank the CodeSystem rows the native importers wrote as
/// [`AUTHORITY_OWNER`](crate::import::bundle_parser::AUTHORITY_OWNER).
///
/// Those importers are authoritative for the systems in
/// [`NATIVE_OWNED_SYSTEMS`](crate::import::NATIVE_OWNED_SYSTEMS), but their
/// rows were not ranked so: rows written before `authority_rank` existed are
/// NULL, and every importer but SNOMED CT and LOINC ranked its rows
/// `AUTHORITY_UNKNOWN`, like any other bundle. Either way the import check
/// let an unattributed bundle replace them. Their ledger entries are kept on
/// purpose (re-importing the archives costs hours), so they are never
/// re-imported to be ranked, and treating NULL as owner on write would block
/// the convergence `AUTHORITY_UNCLAIMED` exists for. This promotes them once.
///
/// Only the importer's own row is promoted: it is matched by URL and by the
/// id the importer assigns. Another source's row at the same URL keeps its
/// rank, for instance the copy of DICOM `hl7.fhir.r4.core` ships as
/// `dicom-dcim`, which the package could otherwise no longer re-import
/// (#3160). A row with `content = 'not-present'` is a package's placeholder
/// for an external terminology, not the importer's, and keeps its rank too. A sentinel ledger row records that the
/// backfill ran, as [`migrate_icd9cm_reimport`] does.
pub fn migrate_native_authority_rank(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    use crate::import::bundle_parser::{AUTHORITY_OWNER, AUTHORITY_UNKNOWN};
    use rusqlite::OptionalExtension;

    const MARKER: &str = "#migration:native-authority-rank-2899";

    let already_ran: bool = conn
        .query_row(
            "SELECT 1 FROM bootstrap_imports WHERE path = ?1",
            [MARKER],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    if already_ran {
        return Ok(());
    }

    // The storage id is the importer's id, alone or followed by `|<version>`
    // (see `fhir_bundle::storage_id_for`).
    let systems = crate::import::NATIVE_OWNED_SYSTEMS;
    let owned = vec!["(url = ? AND (id = ? OR id LIKE ? || '|%'))"; systems.len()].join(" OR ");
    let promoted = conn.execute(
        &format!(
            "UPDATE code_systems SET authority_rank = {AUTHORITY_OWNER}
             WHERE (authority_rank IS NULL OR authority_rank = {AUTHORITY_UNKNOWN})
               AND content <> 'not-present'
               AND ({owned})"
        ),
        rusqlite::params_from_iter(systems.iter().flat_map(|(url, id)| [*url, *id, *id])),
    )?;
    conn.execute(
        "INSERT INTO bootstrap_imports (path, content_hash, size_bytes) VALUES (?1, '', 0)",
        [MARKER],
    )?;

    if promoted > 0 {
        tracing::info!(
            promoted_code_systems = promoted,
            "Ranked natively imported CodeSystems as owned by their importer"
        );
    }

    Ok(())
}

/// One-time rewrite of SNOMED CT release versions to edition URIs (#4049).
///
/// The RF2 importer used to store only the release date as the version
/// (`20250101`). It now stores the edition's version URI
/// (`http://snomed.info/sct/{module}/version/{date}`, see
/// [`crate::snomed_edition`]). This rewrites the importer's own rows (URL
/// `http://snomed.info/sct`, id `snomed-ct` alone or followed by
/// `|<version>`) from a bare date to the International Edition's URI, so a
/// re-import of the same release updates the row instead of adding a second
/// copy. The importer could not tell editions apart before, so every such row
/// is taken to be the International Edition; the warning logged when rows are
/// rewritten says to re-import a national edition that was loaded. A row whose
/// target version already exists is left alone rather than colliding with it.
/// The cached expansions of stored ValueSets carry the resolved version too
/// and are rewritten the same way. A sentinel ledger row records that the
/// rewrite ran.
pub fn migrate_snomed_edition_versions(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    use crate::import::snomed_rf2::SNOMED_ID;
    use crate::snomed_edition::{INTERNATIONAL_EDITION, SNOMED_URL, version_uri};
    use rusqlite::OptionalExtension;

    const MARKER: &str = "#migration:snomed-edition-versions-4049";
    const DATE_GLOB: &str = "[0-9][0-9][0-9][0-9][0-9][0-9][0-9][0-9]";

    let already_ran: bool = conn
        .query_row(
            "SELECT 1 FROM bootstrap_imports WHERE path = ?1",
            [MARKER],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    if already_ran {
        return Ok(());
    }

    // `version_uri(module, "")` is the URI up to and including `/version/`.
    let prefix = version_uri(INTERNATIONAL_EDITION, "");
    let rewritten: Vec<String> = conn
        .prepare(
            "UPDATE code_systems
                SET version = ?2 || version,
                    resource_json = CASE WHEN resource_json IS NULL THEN NULL
                        ELSE json_set(resource_json, '$.version', ?2 || version) END
              WHERE url = ?1
                AND (id = ?3 OR id LIKE ?3 || '|%')
                AND version GLOB ?4
                AND NOT EXISTS (
                    SELECT 1 FROM code_systems other
                     WHERE other.url = code_systems.url
                       AND other.version = ?2 || code_systems.version)
              RETURNING version",
        )?
        .query_map(
            rusqlite::params![SNOMED_URL, prefix, SNOMED_ID, DATE_GLOB],
            |row| row.get(0),
        )?
        .collect::<rusqlite::Result<_>>()?;
    conn.execute(
        "UPDATE value_set_expansions SET version = ?2 || version
          WHERE system_url = ?1 AND version GLOB ?3",
        rusqlite::params![SNOMED_URL, prefix, DATE_GLOB],
    )?;
    conn.execute(
        "INSERT INTO bootstrap_imports (path, content_hash, size_bytes) VALUES (?1, '', 0)",
        [MARKER],
    )?;

    if !rewritten.is_empty() {
        tracing::warn!(
            versions = ?rewritten,
            "Relabelled SNOMED CT releases imported before edition support as the \
             International Edition. If one of them is a national edition, delete it \
             and import its archive again (with --edition if it is not detected)"
        );
    }

    Ok(())
}

/// One-time backfill: rank the association-refset ConceptMap rows the SNOMED
/// CT RF2 importer wrote as
/// [`AUTHORITY_OWNER`](crate::import::bundle_parser::AUTHORITY_OWNER).
///
/// The importer builds those maps from the publisher's own distribution, but
/// it wrote them unranked or as `AUTHORITY_UNKNOWN`, like any other bundle,
/// so the import check let an unattributed bundle replace them. The SNOMED CT
/// archive keeps its ledger entry and is not re-imported to rank them, as for
/// [`migrate_native_authority_rank`].
///
/// Only the importer's own row is promoted: its URL is the association-map
/// prefix followed by a refset id, and its id is the importer's id for that
/// refset. A map another source stored at such a URL under its own id keeps
/// its rank. A sentinel ledger row records that the backfill ran.
pub fn migrate_native_concept_map_authority_rank(
    conn: &rusqlite::Connection,
) -> rusqlite::Result<()> {
    use crate::import::bundle_parser::{AUTHORITY_OWNER, AUTHORITY_UNKNOWN};
    use crate::import::snomed_rf2::{SNOMED_ASSOC_MAP_ID_PREFIX, SNOMED_ASSOC_MAP_URL_PREFIX};
    use rusqlite::OptionalExtension;

    const MARKER: &str = "#migration:native-concept-map-authority-rank-3158";

    let already_ran: bool = conn
        .query_row(
            "SELECT 1 FROM bootstrap_imports WHERE path = ?1",
            [MARKER],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    if already_ran {
        return Ok(());
    }

    let promoted = conn.execute(
        &format!(
            "UPDATE concept_maps SET authority_rank = {AUTHORITY_OWNER}
             WHERE (authority_rank IS NULL OR authority_rank = {AUTHORITY_UNKNOWN})
               AND substr(url, 1, length(?1)) = ?1
               AND id = ?2 || substr(url, length(?1) + 1)"
        ),
        [SNOMED_ASSOC_MAP_URL_PREFIX, SNOMED_ASSOC_MAP_ID_PREFIX],
    )?;
    conn.execute(
        "INSERT INTO bootstrap_imports (path, content_hash, size_bytes) VALUES (?1, '', 0)",
        [MARKER],
    )?;

    if promoted > 0 {
        tracing::info!(
            promoted_concept_maps = promoted,
            "Ranked SNOMED CT association-refset ConceptMaps as owned by their importer"
        );
    }

    Ok(())
}

/// One-time backfill for issue #802: the ICD-9-CM importer previously
/// required a pipe delimiter that the real bundled CMS file never has, so
/// every code silently failed to parse and the file was still recorded as a
/// successful bootstrap import. Fixing the parser does not repair a database
/// that already has that stale, content-hash-unchanged ledger row — it would
/// be skipped on every future restart. This clears it exactly once.
///
/// Unlike [`migrate_authority_rank`], this fix needs no new column to
/// piggyback the one-shot detection on, so it uses a sentinel row in
/// `bootstrap_imports` itself: present means the migration already ran,
/// absent means run it now. The `#`-prefixed key can never collide with a
/// real bootstrap file path (those are always real directory entry names).
pub fn migrate_icd9cm_reimport(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    use rusqlite::OptionalExtension;

    const MARKER: &str = "#migration:icd9cm-space-delimited-802";

    let already_ran: bool = conn
        .query_row(
            "SELECT 1 FROM bootstrap_imports WHERE path = ?1",
            [MARKER],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    if already_ran {
        return Ok(());
    }

    // SQLite's LIKE is ASCII case-insensitive by default, so this also
    // catches 'ICD-9-CM...zip' regardless of case; 'icd10cm' matches
    // neither pattern.
    let cleared = conn.execute(
        "DELETE FROM bootstrap_imports WHERE path LIKE '%icd-9-cm%' OR path LIKE '%icd9cm%'",
        [],
    )?;
    conn.execute(
        "INSERT INTO bootstrap_imports (path, content_hash, size_bytes) VALUES (?1, '', 0)",
        [MARKER],
    )?;

    if cleared > 0 {
        tracing::info!(
            cleared_ledger_entries = cleared,
            "Cleared ICD-9-CM bootstrap ledger entry so the corrected parser re-imports it"
        );
    }

    Ok(())
}

/// Add the `mtime_unix`, `languages` and `snomed_edition` columns to an
/// existing `bootstrap_imports` ledger.
///
/// Older databases created the ledger with only `(path, content_hash,
/// size_bytes, imported_at)`. The size+mtime skip fast-path needs `mtime_unix`,
/// and the gates on the language filter and the SNOMED CT edition need
/// `languages` and `snomed_edition` stored separately from the content hash.
/// Uses `ALTER TABLE … ADD COLUMN`, ignoring "duplicate column name" so it is
/// safe to run on every startup.
pub fn migrate_bootstrap_imports_columns(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    let migrations = [
        "ALTER TABLE bootstrap_imports ADD COLUMN mtime_unix INTEGER",
        "ALTER TABLE bootstrap_imports ADD COLUMN languages TEXT NOT NULL DEFAULT ''",
        "ALTER TABLE bootstrap_imports ADD COLUMN snomed_edition TEXT NOT NULL DEFAULT ''",
    ];
    for sql in &migrations {
        match conn.execute_batch(sql) {
            Ok(_) => {}
            Err(e) if e.to_string().contains("duplicate column name") => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Drop the legacy `UNIQUE` constraint on `code_systems.url` so multiple rows
/// with the same canonical URL but different `version` values can coexist.
///
/// The original DDL declared `url TEXT NOT NULL UNIQUE`, baking the constraint
/// into an internal `sqlite_autoindex_*` index that cannot be dropped directly.
/// We detect that legacy index by inspecting `sqlite_master.sql` and, when
/// present, rebuild the table without the column-level `UNIQUE` so the new
/// composite `(url, version)` index in [`SCHEMA`] becomes the sole uniqueness
/// guarantee. Idempotent: a no-op once the rebuild has run.
pub fn migrate_code_systems_drop_url_unique(
    conn: &mut rusqlite::Connection,
) -> rusqlite::Result<()> {
    let needs_rebuild: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master \
             WHERE type='table' AND name='code_systems' \
               AND sql LIKE '%url%TEXT%NOT NULL%UNIQUE%'",
            [],
            |_| Ok(true),
        )
        .unwrap_or(false);

    if !needs_rebuild {
        return Ok(());
    }

    let tx = conn.transaction()?;
    tx.execute_batch(
        "CREATE TABLE code_systems_new (
             id            TEXT PRIMARY KEY,
             url           TEXT NOT NULL,
             version       TEXT,
             name          TEXT,
             status        TEXT NOT NULL DEFAULT 'active',
             content       TEXT NOT NULL DEFAULT 'complete',
             created_at    TEXT NOT NULL,
             updated_at    TEXT NOT NULL,
             title         TEXT,
             resource_json TEXT
         );
         INSERT INTO code_systems_new
             (id, url, version, name, status, content, created_at, updated_at, title, resource_json)
         SELECT id, url, version, name, status, content, created_at, updated_at, title, resource_json
           FROM code_systems;
         DROP TABLE code_systems;
         ALTER TABLE code_systems_new RENAME TO code_systems;
         CREATE UNIQUE INDEX IF NOT EXISTS idx_code_systems_url_version
             ON code_systems(url, COALESCE(version, ''));
         CREATE INDEX IF NOT EXISTS idx_code_systems_url ON code_systems(url);",
    )?;
    tx.commit()
}

/// Drop the legacy `UNIQUE` constraint on `value_sets.url`. Mirror of
/// [`migrate_code_systems_drop_url_unique`] for the value_sets table — the
/// HL7 tx-ecosystem ships per-version ValueSet fixtures (e.g.
/// `valueset-version-1.json` + `valueset-version-2.json`) that share a
/// canonical URL, and the legacy column-level UNIQUE caused later imports
/// to silently overwrite earlier rows.
pub fn migrate_value_sets_drop_url_unique(conn: &mut rusqlite::Connection) -> rusqlite::Result<()> {
    let needs_rebuild: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master \
             WHERE type='table' AND name='value_sets' \
               AND sql LIKE '%url%TEXT%NOT NULL%UNIQUE%'",
            [],
            |_| Ok(true),
        )
        .unwrap_or(false);

    if !needs_rebuild {
        return Ok(());
    }

    let tx = conn.transaction()?;
    tx.execute_batch(
        "CREATE TABLE value_sets_new (
             id            TEXT PRIMARY KEY,
             url           TEXT NOT NULL,
             version       TEXT,
             name          TEXT,
             title         TEXT,
             status        TEXT NOT NULL DEFAULT 'active',
             compose_json  TEXT,
             created_at    TEXT NOT NULL,
             updated_at    TEXT NOT NULL,
             resource_json TEXT
         );
         INSERT INTO value_sets_new
             (id, url, version, name, title, status, compose_json, created_at, updated_at, resource_json)
         SELECT id, url, version, name, title, status, compose_json, created_at, updated_at, resource_json
           FROM value_sets;
         DROP TABLE value_sets;
         ALTER TABLE value_sets_new RENAME TO value_sets;
         CREATE UNIQUE INDEX IF NOT EXISTS idx_value_sets_url_version
             ON value_sets(url, COALESCE(version, ''));
         CREATE INDEX IF NOT EXISTS idx_value_sets_url ON value_sets(url);",
    )?;
    tx.commit()
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_applies_to_in_memory_db() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        apply(&conn).expect("schema should apply without error");
    }

    #[test]
    fn schema_is_idempotent() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        apply(&conn).expect("first application should succeed");
        apply(&conn).expect("second application should also succeed (idempotent)");
    }

    /// A startup neither loads nor walks a hierarchy it has refused before,
    /// until the system is written again or the limit is higher.
    #[test]
    fn a_refused_closure_is_not_measured_again() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        apply(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO code_systems
                 (id, url, version, name, status, content, created_at, updated_at)
             VALUES ('s', 'http://x/cs', '1', 'n', 'active', 'complete', '2024', '2024');
             INSERT INTO concepts (system_id, code) VALUES ('s', 'a'), ('s', 'b'), ('s', 'c');
             INSERT INTO concept_hierarchy (system_id, parent_code, child_code)
             VALUES ('s', 'a', 'b'), ('s', 'b', 'c');",
        )
        .unwrap();
        let rebuild = |limit| {
            let outcome = migrate_concept_closure_within(&conn, limit).unwrap();
            (outcome.rebuilt, outcome.refused, outcome.still_refused)
        };
        let chain = || vec!["http://x/cs|1".to_owned()];
        let refused = (0, chain(), vec![]);
        let still_refused = (0, vec![], chain());

        assert_eq!(rebuild(4), refused);
        assert_eq!(rebuild(4), still_refused);
        assert_eq!(rebuild(5), refused, "a higher limit measures it");
        assert_eq!(rebuild(4), still_refused);
        assert_eq!(rebuild(6), (1, vec![], vec![]));
        let stale = "INSERT INTO concept_closure_stale (system_id) VALUES ('s')";
        conn.execute_batch(stale).unwrap();
        assert_eq!(rebuild(5), refused);
        conn.execute_batch(stale).unwrap();
        assert_eq!(rebuild(5), refused, "written again and refused again");

        // Small enough now, which only a walk could tell.
        conn.execute_batch("DELETE FROM concept_hierarchy WHERE child_code = 'c'")
            .unwrap();
        assert_eq!(rebuild(5), still_refused);
        conn.execute_batch(stale).unwrap();
        assert_eq!(rebuild(5).0, 1);
        assert_eq!(rebuild(5), (0, vec![], vec![]));
    }

    /// The refusal check runs on hot paths, so its cached statement must not
    /// be compiled again for every request, also with `ANALYZE` samples.
    #[test]
    fn the_refusal_check_keeps_its_compiled_statement() {
        use rusqlite::StatementStatus::RePrepare;

        let conn = rusqlite::Connection::open_in_memory().unwrap();
        apply(&conn).unwrap();
        conn.execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 50)
             INSERT INTO code_systems (id, url, version, status, content, created_at, updated_at)
             SELECT 's' || i, 'http://x/' || i, '1', 'active', 'complete', '', '' FROM n;
             INSERT INTO concept_closure_refused (system_id, row_limit)
             SELECT id, 5 FROM code_systems WHERE id > 's25';
             ANALYZE;",
        )
        .unwrap();
        let compiled_again = || {
            let stmt = conn.prepare_cached(REFUSED_CLOSURE_SQL).unwrap();
            stmt.get_status(RePrepare)
        };

        // The first run may still pick up the new statistics.
        ensure_closure_usable(&conn, "s1").unwrap();
        let before = compiled_again();
        for i in 1..=50 {
            let system_id = format!("s{i}");
            match ensure_closure_usable(&conn, &system_id) {
                Ok(()) => assert!(system_id.as_str() <= "s25", "{system_id}"),
                Err(HtsError::TooCostly(reason)) => {
                    assert!(system_id.as_str() > "s25", "{system_id}");
                    assert!(reason.contains(&format!("'http://x/{i}|1'")), "{reason}");
                }
                Err(other) => panic!("{system_id}: {other}"),
            }
        }
        assert_eq!(compiled_again(), before);
    }

    #[test]
    fn all_tables_exist_after_migration() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        apply(&conn).unwrap();

        let expected_tables = [
            "code_systems",
            "concepts",
            "concept_hierarchy",
            "concept_closure",
            "concept_properties",
            "concept_designations",
            "value_sets",
            "value_set_expansions",
            "concept_maps",
            "concept_map_elements",
            "implicit_expansion_cache",
            "implicit_expansion_cache_keys",
            "implicit_expansion_fts",
            "concepts_fts",
            "concepts_word_fts",
            "concepts_search_fts",
            "concepts_fts_built",
        ];

        for table in &expected_tables {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                    rusqlite::params![table],
                    |row| row.get(0),
                )
                .unwrap_or(0);
            assert_eq!(count, 1, "table '{table}' should exist after migration");
        }
    }

    #[test]
    fn foreign_key_cascade_works() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        apply(&conn).unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();

        // Insert a code system
        conn.execute(
            "INSERT INTO code_systems (id, url, status, content, created_at, updated_at)
             VALUES ('cs1', 'http://example.org/cs', 'active', 'complete', '2024-01-01', '2024-01-01')",
            [],
        )
        .unwrap();

        // Insert a concept in that system
        conn.execute(
            "INSERT INTO concepts (system_id, code, display) VALUES ('cs1', 'A', 'Alpha')",
            [],
        )
        .unwrap();

        // Deleting the code system should cascade to concepts
        conn.execute("DELETE FROM code_systems WHERE id='cs1'", [])
            .unwrap();

        let remaining: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM concepts WHERE system_id='cs1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0, "cascade delete should remove child concepts");
    }
    // ── authority_rank migration (issue #200) ─────────────────────────────────

    /// Build a database in the *pre-provenance* shape: the resource tables have
    /// no `authority_rank` column, and the bootstrap ledger already records the
    /// packages that were imported. This is what a deployed server looks like
    /// before the upgrade — and it is the only shape in which the interesting
    /// branch of `migrate_authority_rank` runs at all, since `SCHEMA` creates
    /// fresh tables with the column already present.
    fn legacy_db() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE code_systems (
                 id TEXT PRIMARY KEY, url TEXT NOT NULL, version TEXT,
                 status TEXT NOT NULL DEFAULT 'active',
                 content TEXT NOT NULL DEFAULT 'complete',
                 created_at TEXT NOT NULL, updated_at TEXT NOT NULL
             );
             CREATE TABLE value_sets (
                 id TEXT PRIMARY KEY, url TEXT NOT NULL, version TEXT,
                 status TEXT NOT NULL DEFAULT 'active',
                 created_at TEXT NOT NULL, updated_at TEXT NOT NULL
             );
             CREATE TABLE concept_maps (
                 id TEXT PRIMARY KEY, url TEXT NOT NULL UNIQUE, version TEXT,
                 status TEXT NOT NULL DEFAULT 'active', created_at TEXT NOT NULL
             );
             CREATE TABLE bootstrap_imports (
                 path TEXT PRIMARY KEY, content_hash TEXT NOT NULL,
                 size_bytes INTEGER NOT NULL, mtime_unix INTEGER,
                 languages TEXT NOT NULL DEFAULT '',
                 imported_at TEXT NOT NULL DEFAULT (datetime('now'))
             );

             INSERT INTO code_systems (id, url, version, created_at, updated_at)
             VALUES ('cs1', 'http://example.org/cs', '1.0.0', 'x', 'x');

             -- Packages carry provenance and must be re-imported; the bulk
             -- terminology archives do not and must be left alone.
             INSERT INTO bootstrap_imports (path, content_hash, size_bytes)
             VALUES ('/app/terminology-data/hl7.terminology-7.1.0.tgz', 'h1', 1),
                    ('/app/terminology-data/hl7.fhir.r4.core-4.0.1.tgz', 'h2', 2),
                    ('/app/terminology-data/icd10cm-table-and-index-2026.zip', 'h3', 3),
                    ('/app/terminology-data/ucum-essence-v2.2.xml', 'h4', 4);",
        )
        .unwrap();
        conn
    }

    fn ledger_paths(conn: &rusqlite::Connection) -> Vec<String> {
        let mut stmt = conn
            .prepare("SELECT path FROM bootstrap_imports ORDER BY path")
            .unwrap();
        stmt.query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn has_authority_rank(conn: &rusqlite::Connection, table: &str) -> bool {
        conn.prepare(&format!("SELECT authority_rank FROM {table} LIMIT 1"))
            .is_ok()
    }

    #[test]
    fn authority_rank_migration_adds_columns_and_forces_package_reimport() {
        let conn = legacy_db();
        for table in ["code_systems", "value_sets", "concept_maps"] {
            assert!(!has_authority_rank(&conn, table), "{table}");
        }

        migrate_authority_rank(&conn).expect("migration should succeed");

        for table in ["code_systems", "value_sets", "concept_maps"] {
            assert!(has_authority_rank(&conn, table), "{table}");
        }

        // The .tgz ledger entries are dropped so the next startup re-imports
        // those packages and stamps provenance. Without this the column would
        // stay NULL on every existing row and the fix would be a silent no-op:
        // the ledger skips any file whose size and mtime are unchanged.
        assert_eq!(
            ledger_paths(&conn),
            vec![
                "/app/terminology-data/icd10cm-table-and-index-2026.zip".to_string(),
                "/app/terminology-data/ucum-essence-v2.2.xml".to_string(),
            ],
            "only .tgz packages may be cleared; the bulk archives carry no \
             package provenance and re-importing them would cost hours"
        );
    }

    /// A database migrated before ConceptMaps were ranked has the column on
    /// `code_systems` and `value_sets` only. Adding it to `concept_maps` must
    /// re-import the packages too, or every stored map would stay unclaimed
    /// and any unattributed import could replace it.
    #[test]
    fn authority_rank_migration_ranks_concept_maps_on_a_database_ranked_before_them() {
        let conn = legacy_db();
        conn.execute_batch(
            "ALTER TABLE code_systems ADD COLUMN authority_rank INTEGER;
             ALTER TABLE value_sets ADD COLUMN authority_rank INTEGER;",
        )
        .unwrap();

        migrate_authority_rank(&conn).expect("migration should succeed");

        assert!(has_authority_rank(&conn, "concept_maps"));
        assert!(
            ledger_paths(&conn).iter().all(|p| !p.ends_with(".tgz")),
            "packages must re-import to rank their ConceptMaps: {:?}",
            ledger_paths(&conn)
        );
    }

    #[test]
    fn authority_rank_migration_leaves_existing_rows_unclaimed() {
        let conn = legacy_db();
        migrate_authority_rank(&conn).unwrap();

        // A pre-existing row is NULL, not 0: "no source has claimed this row".
        // Readers COALESCE it to 0, so behaviour is unchanged until the packages
        // re-import — and because it is NULL rather than 0, the upsert's
        // MIN(COALESCE(authority_rank, 9), ?) can still demote a copy.
        let rank: Option<i32> = conn
            .query_row("SELECT authority_rank FROM code_systems", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            rank, None,
            "existing rows must be unclaimed, not authoritative"
        );
    }

    #[test]
    fn authority_rank_migration_is_idempotent_and_spares_the_ledger() {
        let conn = legacy_db();
        migrate_authority_rank(&conn).unwrap();

        // Re-import happened; the ledger is repopulated as packages load.
        conn.execute(
            "INSERT INTO bootstrap_imports (path, content_hash, size_bytes)
             VALUES ('/app/terminology-data/hl7.terminology-7.1.0.tgz', 'h1', 1)",
            [],
        )
        .unwrap();

        // A second run must NOT clear the ledger again — the ALTER now fails with
        // "duplicate column name", so `column_added` stays false. If this branch
        // regressed, every restart would re-import every package.
        migrate_authority_rank(&conn).expect("migration must be idempotent");
        assert!(
            ledger_paths(&conn)
                .iter()
                .any(|p| p.ends_with("hl7.terminology-7.1.0.tgz")),
            "an already-migrated database must not re-clear the ledger on restart"
        );
    }

    #[test]
    fn authority_rank_migration_on_fresh_schema_is_a_noop() {
        // SCHEMA already declares the column, so the migration must be a no-op
        // and must not touch the ledger of a brand-new database.
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        apply(&conn).unwrap();
        conn.execute(
            "INSERT INTO bootstrap_imports (path, content_hash, size_bytes)
             VALUES ('/app/terminology-data/hl7.terminology-7.1.0.tgz', 'h1', 1)",
            [],
        )
        .unwrap();

        migrate_authority_rank(&conn).unwrap();

        assert_eq!(ledger_paths(&conn).len(), 1);
        assert!(has_authority_rank(&conn, "code_systems"));
    }

    #[test]
    fn unranked_content_is_empty_on_a_fresh_schema() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        apply(&conn).unwrap();

        let unranked = unranked_content(&conn).unwrap();

        assert_eq!(unranked, crate::backends::UnrankedContent::default());
        assert!(unranked.is_empty());
        assert!(!unranked.warn_if_any());
    }

    /// After the upgrade, a row no bootstrap package re-imports keeps a NULL
    /// rank. It must be reported, and a ranked row must not be.
    #[test]
    fn unranked_content_reports_rows_left_null_by_the_upgrade() {
        let conn = legacy_db();
        conn.execute_batch(
            "INSERT INTO code_systems (id, url, version, created_at, updated_at)
             VALUES ('cs2', 'http://example.org/cs', '2.0.0', 'x', 'x');
             INSERT INTO value_sets (id, url, version, created_at, updated_at)
             VALUES ('vs1', 'http://example.org/vs', '1.0.0', 'x', 'x'),
                    ('vs2', 'http://example.org/ranked-vs', '1.0.0', 'x', 'x');
             INSERT INTO concept_maps (id, url, created_at)
             VALUES ('cm1', 'http://example.org/cm', 'x');",
        )
        .unwrap();
        migrate_authority_rank(&conn).unwrap();
        conn.execute(
            "UPDATE value_sets SET authority_rank = 1 WHERE id = 'vs2'",
            [],
        )
        .unwrap();

        let unranked = unranked_content(&conn).unwrap();

        assert_eq!(unranked.code_systems, 2);
        assert_eq!(unranked.value_sets, 1);
        assert_eq!(unranked.concept_maps, 1);
        assert_eq!(unranked.total(), 4);
        assert_eq!(
            unranked.sample_urls,
            vec![
                "http://example.org/cm".to_string(),
                "http://example.org/cs".to_string(),
                "http://example.org/vs".to_string(),
            ],
            "URLs are distinct and sorted, and a ranked row is left out"
        );
        assert!(unranked.warn_if_any());
    }

    #[test]
    fn unranked_content_is_empty_once_every_row_is_ranked() {
        let conn = legacy_db();
        migrate_authority_rank(&conn).unwrap();
        assert_eq!(unranked_content(&conn).unwrap().code_systems, 1);

        conn.execute("UPDATE code_systems SET authority_rank = 0", [])
            .unwrap();

        assert!(unranked_content(&conn).unwrap().is_empty());
    }

    #[test]
    fn unranked_content_caps_the_sampled_urls() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        apply(&conn).unwrap();
        let rows = crate::backends::UnrankedContent::SAMPLE_LIMIT + 5;
        for i in 0..rows {
            conn.execute(
                "INSERT INTO code_systems (id, url, status, content, created_at, updated_at)
                 VALUES (?1, ?2, 'active', 'complete', 'x', 'x')",
                rusqlite::params![format!("cs{i}"), format!("http://example.org/cs/{i:03}")],
            )
            .unwrap();
        }

        let unranked = unranked_content(&conn).unwrap();

        assert_eq!(unranked.code_systems, rows as i64);
        assert_eq!(
            unranked.sample_urls.len(),
            crate::backends::UnrankedContent::SAMPLE_LIMIT
        );
        assert_eq!(unranked.sample_urls[0], "http://example.org/cs/000");
    }

    fn rank_of(conn: &rusqlite::Connection, id: &str) -> Option<i32> {
        conn.query_row(
            "SELECT authority_rank FROM code_systems WHERE id = ?1",
            [id],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn snomed_edition_version_migration_relabels_importer_rows_once() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        apply(&conn).unwrap();
        let int = |date: &str| {
            crate::snomed_edition::version_uri(crate::snomed_edition::INTERNATIONAL_EDITION, date)
        };
        conn.execute_batch(&format!(
            "INSERT INTO code_systems (id, url, version, status, content, created_at, updated_at, resource_json) VALUES
               ('snomed-ct', 'http://snomed.info/sct', '20240101', 'active', 'complete', 'x', 'x',
                '{{\"resourceType\":\"CodeSystem\",\"id\":\"snomed-ct\",\"version\":\"20240101\"}}'),
               ('snomed-ct|20250101', 'http://snomed.info/sct', '20250101', 'active', 'complete', 'x', 'x', NULL),
               ('snomed-ct|20260101', 'http://snomed.info/sct', '20260101', 'active', 'complete', 'x', 'x', NULL),
               ('snomed-ct|{taken}', 'http://snomed.info/sct', '{taken}', 'active', 'complete', 'x', 'x', NULL),
               ('vsac-stub', 'http://snomed.info/sct', '20230101', 'active', 'not-present', 'x', 'x', NULL),
               ('snomed-ct|current', 'http://snomed.info/sct', 'current', 'active', 'complete', 'x', 'x', NULL),
               ('loinc', 'http://loinc.org', '20240101', 'active', 'complete', 'x', 'x', NULL);
             INSERT INTO value_sets (id, url, status, created_at, updated_at)
               VALUES ('vs', 'http://example.org/vs', 'active', 'x', 'x');
             INSERT INTO value_set_expansions (value_set_id, system_url, code, version) VALUES
               ('vs', 'http://snomed.info/sct', '1', '20240101'),
               ('vs', 'http://loinc.org', '2', '20240101');",
            taken = int("20260101"),
        ))
        .unwrap();

        migrate_snomed_edition_versions(&conn).unwrap();

        let version_of = |id: &str| -> String {
            conn.query_row(
                "SELECT version FROM code_systems WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(version_of("snomed-ct"), int("20240101"));
        assert_eq!(version_of("snomed-ct|20250101"), int("20250101"));
        let resource_version: String = conn
            .query_row(
                "SELECT json_extract(resource_json, '$.version') FROM code_systems WHERE id = 'snomed-ct'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(resource_version, int("20240101"));
        assert_eq!(
            version_of("snomed-ct|20260101"),
            "20260101",
            "a row whose target version exists is left alone"
        );
        assert_eq!(version_of("vsac-stub"), "20230101", "another source's row");
        assert_eq!(version_of("snomed-ct|current"), "current");
        assert_eq!(version_of("loinc"), "20240101");
        let expansion_versions: Vec<String> = conn
            .prepare("SELECT version FROM value_set_expansions ORDER BY code")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(expansion_versions, [int("20240101"), "20240101".to_owned()]);

        // Runs once: a later bare-date row is not touched.
        conn.execute(
            "UPDATE code_systems SET version = '20240101' WHERE id = 'snomed-ct'",
            [],
        )
        .unwrap();
        migrate_snomed_edition_versions(&conn).unwrap();
        assert_eq!(version_of("snomed-ct"), "20240101");
    }

    #[test]
    fn native_authority_backfill_ranks_importer_rows_once() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        apply(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO code_systems (id, url, version, status, content, created_at, updated_at, authority_rank) VALUES
               ('rxnorm', 'http://www.nlm.nih.gov/research/umls/rxnorm', '2024', 'active', 'complete', 'x', 'x', NULL),
               ('icd10cm|2026', 'http://hl7.org/fhir/sid/icd-10-cm', '2026', 'active', 'complete', 'x', 'x', 1),
               ('snomed-ct', 'http://snomed.info/sct', NULL, 'active', 'not-present', 'x', 'x', NULL),
               ('dicom-dcim|01', 'http://dicom.nema.org/resources/ontology/DCM', '01', 'active', 'complete', 'x', 'x', 1),
               ('icd10cm-other', 'http://hl7.org/fhir/sid/icd-10-cm', '2025', 'active', 'complete', 'x', 'x', 1),
               ('other', 'http://example.org/cs', '1', 'active', 'complete', 'x', 'x', NULL),
               ('v2-0001', 'http://terminology.hl7.org/CodeSystem/v2-0001', 'current', 'active', 'complete', 'x', 'x', 1);",
        )
        .unwrap();

        migrate_native_authority_rank(&conn).unwrap();

        assert_eq!(rank_of(&conn, "rxnorm"), Some(0));
        assert_eq!(rank_of(&conn, "icd10cm|2026"), Some(0));
        assert_eq!(
            rank_of(&conn, "snomed-ct"),
            None,
            "a placeholder keeps its rank"
        );
        assert_eq!(
            rank_of(&conn, "dicom-dcim|01"),
            Some(1),
            "a package's copy at an importer's URL keeps its rank"
        );
        assert_eq!(
            rank_of(&conn, "icd10cm-other"),
            Some(1),
            "the id must be the importer's, not merely start with it"
        );
        assert_eq!(rank_of(&conn, "other"), None);
        assert_eq!(
            rank_of(&conn, "v2-0001"),
            Some(1),
            "THO owns the v2 table URLs"
        );

        // The sentinel makes it a one-time backfill: a row ranked later is
        // left as the import ranked it.
        conn.execute(
            "UPDATE code_systems SET authority_rank = 1 WHERE id = 'rxnorm'",
            [],
        )
        .unwrap();
        migrate_native_authority_rank(&conn).unwrap();
        assert_eq!(rank_of(&conn, "rxnorm"), Some(1));
    }

    fn concept_map_rank_of(conn: &rusqlite::Connection, id: &str) -> Option<i32> {
        conn.query_row(
            "SELECT authority_rank FROM concept_maps WHERE id = ?1",
            [id],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn native_concept_map_backfill_ranks_snomed_association_maps_once() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        apply(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO concept_maps (id, url, created_at, authority_rank) VALUES
               ('snomed-assoc-900000000000526001', 'http://snomed.info/sct?fhir_cm=900000000000526001', 'x', NULL),
               ('snomed-assoc-900000000000527005', 'http://snomed.info/sct?fhir_cm=900000000000527005', 'x', 1),
               ('foreign', 'http://snomed.info/sct?fhir_cm=900000000000528000', 'x', 1),
               ('snomed-assoc-900000000000523009', 'http://snomed.info/sctXfhirXcm=900000000000523009', 'x', 1),
               ('snomed-assoc-1', 'http://example.org/ConceptMap/1', 'x', NULL),
               ('other', 'http://example.org/ConceptMap/other', 'x', NULL);",
        )
        .unwrap();

        migrate_native_concept_map_authority_rank(&conn).unwrap();

        assert_eq!(
            concept_map_rank_of(&conn, "snomed-assoc-900000000000526001"),
            Some(0)
        );
        assert_eq!(
            concept_map_rank_of(&conn, "snomed-assoc-900000000000527005"),
            Some(0)
        );
        assert_eq!(
            concept_map_rank_of(&conn, "foreign"),
            Some(1),
            "a map another source stored at an association URL keeps its rank"
        );
        assert_eq!(
            concept_map_rank_of(&conn, "snomed-assoc-900000000000523009"),
            Some(1),
            "the URL prefix is matched literally"
        );
        assert_eq!(concept_map_rank_of(&conn, "snomed-assoc-1"), None);
        assert_eq!(concept_map_rank_of(&conn, "other"), None);

        conn.execute(
            "UPDATE concept_maps SET authority_rank = 1
              WHERE id = 'snomed-assoc-900000000000526001'",
            [],
        )
        .unwrap();
        migrate_native_concept_map_authority_rank(&conn).unwrap();
        assert_eq!(
            concept_map_rank_of(&conn, "snomed-assoc-900000000000526001"),
            Some(1),
            "the sentinel makes it a one-time backfill"
        );
    }

    const ICD9CM_MARKER: &str = "#migration:icd9cm-space-delimited-802";

    #[test]
    fn icd9cm_reimport_migration_clears_only_icd9_rows() {
        let conn = legacy_db();
        conn.execute(
            "INSERT INTO bootstrap_imports (path, content_hash, size_bytes)
             VALUES ('/app/terminology-data/ICD-9-CM-v32-master-descriptions.zip', 'h5', 5)",
            [],
        )
        .unwrap();

        migrate_icd9cm_reimport(&conn).expect("migration should succeed");

        let paths = ledger_paths(&conn);
        assert!(
            !paths
                .iter()
                .any(|p| p != ICD9CM_MARKER && (p.contains("ICD-9-CM") || p.contains("icd9cm"))),
            "the real ICD-9-CM file row must be cleared (marker itself is expected): {paths:?}"
        );
        assert!(
            paths.contains(&ICD9CM_MARKER.to_string()),
            "the sentinel marker must be planted: {paths:?}"
        );
        // Everything else — including icd10cm, which must NOT match the
        // icd9cm LIKE patterns — is left alone.
        assert!(
            paths
                .iter()
                .any(|p| p.ends_with("icd10cm-table-and-index-2026.zip")),
            "icd10cm must not be swept up by the icd9cm cleanup: {paths:?}"
        );
        assert!(
            paths
                .iter()
                .any(|p| p.ends_with("hl7.terminology-7.1.0.tgz"))
        );
        assert!(paths.iter().any(|p| p.ends_with("ucum-essence-v2.2.xml")));
    }

    /// A hierarchy whose closure is over the limit is refused before a row is
    /// written, and does not stop the startup migration.
    #[test]
    fn a_closure_over_the_row_limit_is_not_built() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        apply(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO code_systems (id, url, status, content, created_at, updated_at)
             VALUES ('chain', 'http://x/chain', 'active', 'complete', '', ''),
                    ('pair', 'http://x/pair', 'active', 'complete', '', '');
             INSERT INTO concepts (system_id, code)
             VALUES ('chain', 'a'), ('chain', 'b'), ('chain', 'c'),
                    ('pair', 'a'), ('pair', 'b');
             INSERT INTO concept_hierarchy (system_id, parent_code, child_code)
             VALUES ('chain', 'a', 'b'), ('chain', 'b', 'c'), ('pair', 'a', 'b');",
        )
        .unwrap();
        let rows = |system: &str| -> i64 {
            conn.query_row(
                "SELECT COUNT(*) FROM concept_closure WHERE system_id = ?1",
                [system],
                |row| row.get(0),
            )
            .unwrap()
        };

        let refused = write_concept_closure(&conn, "chain", 5);
        assert!(
            matches!(refused, Err(HtsError::TooCostly(_))),
            "{refused:?}"
        );
        let migrated = migrate_concept_closure_within(&conn, 5).unwrap();
        assert_eq!(migrated.rebuilt, 1);
        assert_eq!(migrated.refused, ["http://x/chain"]);
        assert_eq!((rows("chain"), rows("pair")), (0, 3));

        let migrated = migrate_concept_closure_within(&conn, 6).unwrap();
        assert_eq!((migrated.rebuilt, migrated.refused.len()), (1, 0));
        assert_eq!(rows("chain"), 6);
    }

    #[test]
    fn icd9cm_reimport_migration_is_idempotent() {
        let conn = legacy_db();
        conn.execute(
            "INSERT INTO bootstrap_imports (path, content_hash, size_bytes)
             VALUES ('/app/terminology-data/ICD-9-CM-v32-master-descriptions.zip', 'h5', 5)",
            [],
        )
        .unwrap();
        migrate_icd9cm_reimport(&conn).unwrap();

        // Simulate the corrected parser successfully re-importing the file.
        conn.execute(
            "INSERT INTO bootstrap_imports (path, content_hash, size_bytes)
             VALUES ('/app/terminology-data/ICD-9-CM-v32-master-descriptions.zip', 'h5-fixed', 5)",
            [],
        )
        .unwrap();

        // A second run (e.g. next restart) must NOT clear it again — the
        // marker is already present, so the function returns early.
        migrate_icd9cm_reimport(&conn).expect("migration must be idempotent");
        assert!(
            ledger_paths(&conn)
                .iter()
                .any(|p| p.ends_with("ICD-9-CM-v32-master-descriptions.zip")),
            "an already-migrated database must not re-clear a freshly re-imported row"
        );
    }

    #[test]
    fn icd9cm_reimport_migration_on_fresh_db_only_plants_marker() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        apply(&conn).unwrap();

        migrate_icd9cm_reimport(&conn).unwrap();

        assert_eq!(ledger_paths(&conn), vec![ICD9CM_MARKER.to_string()]);
    }

    // ── migrate_property_hierarchy (#4131) ─────────────────────────────────

    /// A database as a server before #4131 left it: the code system declares
    /// `subsumedBy` as its parent property and `narrower` as a child
    /// property, the concepts carry them, and no edge was written.
    fn db_before_property_hierarchy() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        apply(&conn).unwrap();
        let resource = serde_json::json!({
            "resourceType": "CodeSystem", "url": "http://example.org/v3", "caseSensitive": true,
            "property": [
                {"code": "subsumedBy", "type": "code",
                 "uri": "http://hl7.org/fhir/concept-properties#parent"},
                {"code": "narrower", "type": "code",
                 "uri": "http://hl7.org/fhir/concept-properties#child"},
                {"code": "status", "type": "code",
                 "uri": "http://hl7.org/fhir/concept-properties#status"}
            ]
        });
        conn.execute(
            "INSERT INTO code_systems (id, url, created_at, updated_at, resource_json)
             VALUES ('v3', 'http://example.org/v3', 't', 't', ?1),
                    ('plain', 'http://example.org/plain', 't', 't', '{}'),
                    ('native', 'http://example.org/native', 't', 't', NULL)",
            [resource.to_string()],
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO concepts (id, system_id, code) VALUES
                 (1, 'v3', 'ACT'), (2, 'v3', 'ENTRY'), (3, 'v3', 'GROUP'), (4, 'v3', 'LEAF'),
                 (10, 'plain', 'a'), (11, 'plain', 'b'),
                 (20, 'native', 'a'), (21, 'native', 'b');
             INSERT INTO concept_properties (concept_id, property, value_type, value) VALUES
                 (2, 'subsumedBy', 'code', 'ACT'),
                 (3, 'subsumedBy', 'code', 'ACT'),
                 (4, 'subsumedBy', 'code', 'ENTRY'),
                 (4, 'subsumedBy', 'code', 'GROUP'),
                 (4, 'subsumedBy', 'code', 'LEAF'),
                 (4, 'subsumedBy', 'string', 'ACT'),
                 (4, 'status', 'code', 'ACT'),
                 (1, 'narrower', 'code', 'GROUP'),
                 -- Not declared by its code system: states nothing.
                 (11, 'subsumedBy', 'code', 'a'),
                 (21, 'narrower', 'code', 'a');
             -- The closure of a code system that had no edges: none.
             INSERT INTO concept_hierarchy (system_id, parent_code, child_code)
                 VALUES ('native', 'a', 'b');
             INSERT INTO concept_closure (system_id, ancestor_code, descendant_code)
                 VALUES ('native', 'a', 'a'), ('native', 'b', 'b'), ('native', 'a', 'b');",
        )
        .unwrap();
        conn
    }

    fn edges(conn: &rusqlite::Connection, system_id: &str) -> Vec<(String, String)> {
        conn.prepare(
            "SELECT parent_code, child_code FROM concept_hierarchy
             WHERE system_id = ?1 ORDER BY 1, 2",
        )
        .unwrap()
        .query_map([system_id], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    }

    fn stale(conn: &rusqlite::Connection) -> Vec<String> {
        conn.prepare("SELECT system_id FROM concept_closure_stale ORDER BY 1")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn pair(parent: &str, child: &str) -> (String, String) {
        (parent.to_string(), child.to_string())
    }

    #[test]
    fn property_hierarchy_migration_adds_the_edges_stored_properties_state() {
        use crate::import::hierarchy_edges::PROPERTY_HIERARCHY_MARKER;
        let mut conn = db_before_property_hierarchy();

        migrate_property_hierarchy(&mut conn).unwrap();

        // Every parent and child property, both parents of LEAF, no self
        // edge, nothing from a value that is not a code or from a property
        // that is not a hierarchy property.
        assert_eq!(
            edges(&conn, "v3"),
            vec![
                pair("ACT", "ENTRY"),
                pair("ACT", "GROUP"),
                pair("ENTRY", "LEAF"),
                pair("GROUP", "LEAF"),
            ]
        );
        // A code system that does not declare the property is left alone,
        // and so is one that has no stored resource.
        assert!(edges(&conn, "plain").is_empty());
        assert_eq!(edges(&conn, "native"), vec![pair("a", "b")]);
        // Only the code system that gained edges has its closure rebuilt.
        assert_eq!(stale(&conn), vec!["v3".to_string()]);
        assert!(ledger_paths(&conn).contains(&PROPERTY_HIERARCHY_MARKER.to_string()));

        // The closure migration that follows at startup does the rest: the
        // code system that gained edges, and the one that has concepts and
        // never had a closure because it has no edges.
        assert_eq!(migrate_concept_closure(&conn).unwrap().rebuilt, 2);
        let plain: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM concept_closure
                 WHERE system_id = 'plain' AND ancestor_code = descendant_code",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(plain, 2);
        let below_act: Vec<String> = conn
            .prepare(
                "SELECT descendant_code FROM concept_closure
                 WHERE system_id = 'v3' AND ancestor_code = 'ACT' ORDER BY 1",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(below_act, ["ACT", "ENTRY", "GROUP", "LEAF"]);
        assert!(stale(&conn).is_empty());
    }

    #[test]
    fn property_hierarchy_migration_runs_once() {
        let mut conn = db_before_property_hierarchy();
        migrate_property_hierarchy(&mut conn).unwrap();
        migrate_concept_closure(&conn).unwrap();

        // What an import did since is not second-guessed at the next start.
        conn.execute(
            "DELETE FROM concept_hierarchy WHERE system_id = 'v3' AND child_code = 'LEAF'",
            [],
        )
        .unwrap();
        migrate_property_hierarchy(&mut conn).unwrap();
        assert_eq!(
            edges(&conn, "v3"),
            vec![pair("ACT", "ENTRY"), pair("ACT", "GROUP")]
        );
        assert!(stale(&conn).is_empty());
    }

    #[test]
    fn property_hierarchy_migration_that_fails_leaves_nothing_behind() {
        use crate::import::hierarchy_edges::PROPERTY_HIERARCHY_MARKER;
        let mut conn = db_before_property_hierarchy();
        // The step after the edges fails.
        conn.execute_batch("DROP TABLE concept_closure_stale;")
            .unwrap();

        assert!(migrate_property_hierarchy(&mut conn).is_err());
        assert!(edges(&conn, "v3").is_empty(), "edges without the marker");
        assert!(!ledger_paths(&conn).contains(&PROPERTY_HIERARCHY_MARKER.to_string()));

        // The next start does the whole of it.
        conn.execute_batch("CREATE TABLE concept_closure_stale (system_id TEXT PRIMARY KEY);")
            .unwrap();
        migrate_property_hierarchy(&mut conn).unwrap();
        assert_eq!(edges(&conn, "v3").len(), 4);
        assert!(ledger_paths(&conn).contains(&PROPERTY_HIERARCHY_MARKER.to_string()));
    }

    #[test]
    fn property_hierarchy_migration_names_the_stored_spelling() {
        let mut conn = db_before_property_hierarchy();
        conn.execute(
            "UPDATE code_systems SET resource_json =
                 json_set(resource_json, '$.caseSensitive', json('false')) WHERE id = 'v3'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE concept_properties SET value = 'act' WHERE value = 'ACT' AND concept_id = 2",
            [],
        )
        .unwrap();

        migrate_property_hierarchy(&mut conn).unwrap();
        assert!(edges(&conn, "v3").contains(&pair("ACT", "ENTRY")));
    }

    #[test]
    fn property_hierarchy_migration_reads_only_hierarchy_properties() {
        // The rows are found through the (property, value) index: a database
        // with millions of other properties is not scanned.
        let conn = db_before_property_hierarchy();
        let plan: Vec<String> = conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT c.system_id, c.code, p.value
                 FROM   concept_properties p INDEXED BY idx_concept_properties_value
                 CROSS JOIN concepts c
                 WHERE  p.property = ?1 AND p.value_type = 'code' AND c.id = p.concept_id",
            )
            .unwrap()
            .query_map(["subsumedBy"], |row| row.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            plan.iter()
                .any(|step| step.contains("idx_concept_properties_value (property=?)")),
            "{plan:?}"
        );
        assert!(
            plan.iter().all(|step| !step.starts_with("SCAN")),
            "{plan:?}"
        );
    }
}
