//! SQLite implementation of [`TerminologyBackend`].
//!
//! The backend owns an r2d2 connection pool and applies the schema from
//! [`schema::SCHEMA`] on construction.  Trait methods are split across private
//! sub-modules (`code_system`, `value_set`, `concept_map`) plus the
//! [`TerminologyMetadata`] impl in this file, so each source file stays
//! focused on one FHIR resource type.
//!
//! Synchronous `rusqlite` calls are dispatched through
//! [`tokio::task::spawn_blocking`] to avoid stalling the async runtime.
//! Work done for a request goes through [`request_blocking`], which stops it
//! when the request is dropped; startup and import work is not interrupted.
//!
//! [`TerminologyBackend`]: crate::traits::TerminologyBackend

pub mod schema;

mod closure_table;
pub(crate) mod code_case;
mod code_system;
pub(crate) mod concept_index_cache;
mod concept_map;
mod request_scope;
pub(crate) mod resource_identity;
mod supplement_filters;
pub(crate) mod translate_store;
pub(crate) mod use_refusal;
mod value_set;

pub(crate) use code_system::invalidate_cs_language_cache;
pub(crate) use request_scope::request_blocking;
pub(crate) use value_set::invalidate_cs_id_cache;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;
use r2d2::Pool;
use r2d2_sqlite::SqliteConnectionManager;
use tracing::info;

use crate::backends::concept_closure::{ClosureRebuild, MAX_CLOSURE_ROWS};
use crate::backends::response_cache::{ResponseCache, response_cache};
use crate::error::HtsError;
use crate::import::{BundleImportBackend, ImportStats};
use crate::string_search::{ResourceSearchRow, ResourceStringSearch, filter_rows};
use crate::traits::{TerminologyCaches, TerminologyMetadata};
use crate::types::{LookupResponse, ResourceSearchQuery, ValidateCodeResponse};
use helios_persistence::tenant::TenantContext;

// ─── Per-instance cache type aliases (see field docs on SqliteTerminologyBackend) ──
pub(crate) type PropCodesMap = HashMap<String, Arc<Vec<String>>>;
pub(crate) type ConceptFlagMap = HashMap<(String, String), bool>;
pub(crate) type ResolvedMeta = (String, String, Option<String>);
pub(crate) type ResolvedMetaMap = HashMap<(String, Option<String>), ResolvedMeta>;
pub(crate) type StringOptionMap = HashMap<String, Option<String>>;
pub(crate) type BoolMap = HashMap<String, bool>;
pub(crate) use crate::traits::GlobalSupplements;
pub(crate) type ValidateCodeResponseMap = HashMap<String, Arc<ValidateCodeResponse>>;

/// Search metadata using backend-neutral FHIR string matching, then hydrate
/// only the selected page. Exact URL/version/status predicates stay in SQL.
fn search_resources(
    conn: &mut rusqlite::Connection,
    table: &str,
    resource_type: &str,
    query: ResourceSearchQuery,
    search: ResourceStringSearch,
    synthetic_summary: bool,
) -> Result<Vec<serde_json::Value>, HtsError> {
    // A deferred transaction acquires no write lock. It pins the read snapshot
    // so metadata selection and subsequent JSON hydration cannot observe
    // different resource revisions.
    let transaction = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)
        .map_err(|error| HtsError::StorageError(error.to_string()))?;
    let result = search_resources_in_transaction(
        &transaction,
        table,
        resource_type,
        query,
        search,
        synthetic_summary,
    );
    match result {
        Ok(resources) => {
            transaction
                .commit()
                .map_err(|error| HtsError::StorageError(error.to_string()))?;
            Ok(resources)
        }
        Err(search_error) => match transaction.rollback() {
            Ok(()) => Err(search_error),
            Err(rollback_error) => Err(HtsError::StorageError(format!(
                "{search_error}; failed to roll back search snapshot: {rollback_error}"
            ))),
        },
    }
}

fn search_resources_in_transaction(
    conn: &rusqlite::Connection,
    table: &str,
    resource_type: &str,
    query: ResourceSearchQuery,
    search: ResourceStringSearch,
    synthetic_summary: bool,
) -> Result<Vec<serde_json::Value>, HtsError> {
    let public_id = if table == "concept_maps" {
        "id"
    } else {
        "COALESCE(json_extract(resource_json, '$.id'), id)"
    };
    let metadata_sql = format!(
        "SELECT id, url, version, name, title, status, {public_id}
         FROM {table}
         WHERE (?1 IS NULL OR url = ?1)
           AND (?2 IS NULL OR version = ?2)
           AND (?3 IS NULL OR status = ?3)
         ORDER BY created_at"
    );
    let mut statement = conn
        .prepare(&metadata_sql)
        .map_err(|error| HtsError::StorageError(error.to_string()))?;
    let rows = statement
        .query_map(
            rusqlite::params![
                query.url.as_deref(),
                query.version.as_deref(),
                query.status.as_deref()
            ],
            |row| {
                Ok(ResourceSearchRow {
                    id: row.get(0)?,
                    public_id: Some(row.get(6)?),
                    url: row.get(1)?,
                    version: row.get(2)?,
                    name: row.get(3)?,
                    title: row.get(4)?,
                    status: row.get(5)?,
                })
            },
        )
        .map_err(|error| HtsError::StorageError(error.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| HtsError::StorageError(error.to_string()))?;
    let selected = filter_rows(rows, &query, &search);

    let use_synthetic = synthetic_summary && query.summary.as_deref() == Some("true");
    let mut stored_resources = HashMap::<String, Option<String>>::new();
    if !use_synthetic {
        // Stay below SQLite's common 999-variable ceiling regardless of an
        // arbitrary u32 `_count`. Chunking also avoids loading unselected JSON.
        for chunk in selected.chunks(900) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let resource_sql =
                format!("SELECT id, resource_json FROM {table} WHERE id IN ({placeholders})");
            let mut resource_statement = conn
                .prepare(&resource_sql)
                .map_err(|error| HtsError::StorageError(error.to_string()))?;
            let resource_rows = resource_statement
                .query_map(
                    rusqlite::params_from_iter(chunk.iter().map(|row| row.id.as_str())),
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
                )
                .map_err(|error| HtsError::StorageError(error.to_string()))?;
            for resource in resource_rows {
                let (id, json) =
                    resource.map_err(|error| HtsError::StorageError(error.to_string()))?;
                stored_resources.insert(id, json);
            }
        }
    }

    let mut results = Vec::with_capacity(selected.len());
    for row in selected {
        let public_id = row.public_id.as_deref().unwrap_or(&row.id);
        let mut resource = stored_resources
            .remove(&row.id)
            .flatten()
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_else(|| {
                code_system::build_synthetic_resource(
                    resource_type,
                    public_id,
                    &row.url,
                    row.version.as_deref(),
                    row.name.as_deref(),
                    row.title.as_deref(),
                    &row.status,
                )
            });
        resource["id"] = serde_json::Value::String(public_id.to_owned());
        results.push(resource);
    }
    Ok(results)
}

/// Count the resources in `table` matching `query`, ignoring `_count` and
/// `_offset`, so a searchset Bundle can report the full match count.
///
/// Uses the same predicates as the search paths: exact `url`/`version`/
/// `status` in SQL and, when present, FHIR string matching of `name`/`title`
/// over the metadata rows.
fn count_resources(
    conn: &rusqlite::Connection,
    table: &str,
    query: &ResourceSearchQuery,
) -> Result<u64, HtsError> {
    let search = ResourceStringSearch::new(query);
    let params = rusqlite::params![
        query.url.as_deref(),
        query.version.as_deref(),
        query.status.as_deref()
    ];
    let filter = "WHERE (?1 IS NULL OR url = ?1)
           AND (?2 IS NULL OR version = ?2)
           AND (?3 IS NULL OR status = ?3)";

    if search.is_empty() {
        let count: i64 = conn
            .prepare_cached(&format!("SELECT COUNT(*) FROM {table} {filter}"))
            .and_then(|mut statement| statement.query_row(params, |row| row.get(0)))
            .map_err(|error| HtsError::StorageError(error.to_string()))?;
        return Ok(count.max(0) as u64);
    }

    let mut statement = conn
        .prepare_cached(&format!("SELECT name, title FROM {table} {filter}"))
        .map_err(|error| HtsError::StorageError(error.to_string()))?;
    let rows = statement
        .query_map(params, |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<String>>(1)?,
            ))
        })
        .map_err(|error| HtsError::StorageError(error.to_string()))?;
    let mut count = 0;
    for row in rows {
        let (name, title) = row.map_err(|error| HtsError::StorageError(error.to_string()))?;
        if search.matches(name.as_deref(), title.as_deref()) {
            count += 1;
        }
    }
    Ok(count)
}

impl SqliteTerminologyBackend {
    /// The cache of the refused-resource index ([`crate::modifiers`]), for
    /// reading its statement counters.
    pub fn refused_index_cache(&self) -> Arc<crate::modifiers::RefusedIndexCache> {
        self.refused_index.clone()
    }

    /// Async wrapper around [`count_resources`] for the per-type search traits.
    pub(super) async fn count_search_matches(
        &self,
        table: &'static str,
        query: ResourceSearchQuery,
    ) -> Result<u64, HtsError> {
        let pool = self.pool().clone();
        request_blocking(move || {
            let conn = pool
                .get()
                .map_err(|e| HtsError::StorageError(format!("Pool error: {e}")))?;
            count_resources(&conn, table, &query)
        })
        .await
        .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))?
    }
}

/// Insert `(key, value)` into a bounded cache, evicting one existing entry when
/// the map is already at `max` capacity.
///
/// The response and concept-flag caches are read under a shared (`read`) lock
/// on the `$lookup` / `$validate-code` hot paths, so we deliberately do **not**
/// track per-entry recency: true LRU would require taking a write lock on every
/// read to bump a recency counter, serializing the very lookups the cache
/// exists to speed up. Instead, when the map is full we evict a single
/// arbitrary entry (std `HashMap` iteration order is randomized per process, so
/// this is effectively random replacement) and admit the new key.
///
/// This replaces the previous "insert only while `len < max`" policy, which
/// *froze* each cache once it filled: the first `max` distinct keys held their
/// slots permanently and every later key missed forever, making the cache
/// useless for any working set larger than `max` (e.g. diverse-code `$lookup`
/// traffic against a 600 K-concept SNOMED system). Random replacement keeps the
/// same memory ceiling while letting hot keys re-enter the cache.
///
/// A key above [`super::BACKEND_CACHE_MAX_KEY_BYTES`] is not stored: the keys
/// are built from request parameters, so their size is the caller's choice.
///
/// Nothing is stored on behalf of a request that has been dropped: its
/// statements may have been interrupted, and `value` may come from one that
/// was (see [`request_scope`]).
pub(crate) fn bounded_cache_insert<K, V, S>(
    map: &mut HashMap<K, V, S>,
    key: K,
    value: V,
    max: usize,
) where
    K: std::hash::Hash + Eq + Clone + super::CacheKeyBytes,
    S: std::hash::BuildHasher,
{
    if max == 0 || !super::cache_key_fits(&key) || request_scope::cancelled() {
        return;
    }
    // Only evict when inserting a genuinely new key would exceed the bound;
    // overwriting an existing key does not grow the map.
    if map.len() >= max && !map.contains_key(&key) {
        // Clone one key to end the immutable borrow before removing. The keys
        // here are small (`String` / `(String, String)`) and this only runs on
        // a cache miss, so the clone is negligible next to the SQLite work that
        // produced `value`.
        if let Some(evict) = map.keys().next().cloned() {
            map.remove(&evict);
        }
    }
    map.insert(key, value);
}

/// Shared in-memory index for text-filtered implicit ValueSet expansions.
///
/// Keyed by the implicit ValueSet URL.  Values are the combined entry list
/// plus a trigram inverted index that enables O(k) filtered queries.
pub(crate) type ImplicitIndex = Arc<concept_index_cache::ConceptIndexCache>;

/// Shared in-memory index for inline-compose ValueSet expansions.
///
/// Keyed by the DB-level cache key (`"inline-compose:{sha256-hex}"`).  After
/// the first expansion for a given compose body the full result set is loaded
/// into this map so that subsequent requests bypass `spawn_blocking` entirely,
/// eliminating r2d2 pool contention under high concurrency (EX06 optimisation).
pub(crate) type InlineComposeIndex = Arc<concept_index_cache::ConceptIndexCache>;

/// Shared in-memory index for property-filtered inline ValueSet expansions.
///
/// Keyed by `"prop-result:{sha256-hex}"` of the compose body.  Populated on
/// the first expansion of a compose that uses property= + hierarchy filters
/// (EX08 pattern).  Stores the FULL property-matched concept set (no text
/// filter); subsequent requests apply the text filter in Rust, eliminating
/// `spawn_blocking` and r2d2 pool contention under high concurrency.
pub(crate) type PropertyResultCache = Arc<concept_index_cache::ConceptIndexCache>;

/// Shared in-memory corpus index for plain multi-system text-filter expansions.
///
/// Keyed by `"plain-fts:{sha256-hex}"` of the compose body.  Populated on the
/// first filtered expansion where every include is a plain full-system include
/// (no compose filters, no explicit concept list, no nested valueSets) — the
/// EX07 pattern.  Stores ALL concepts from the included systems (no text
/// filter); subsequent requests for the same compose (any filter term) apply
/// the text filter in Rust via the trigram index, eliminating `spawn_blocking`
/// and r2d2 pool contention under high concurrency.
pub(crate) type PlainFtsCache = Arc<concept_index_cache::ConceptIndexCache>;

/// SQLite-backed terminology service backend.
///
/// Wraps an r2d2 connection pool. Schema migrations are applied automatically
/// at construction time via [`schema::apply`].
///
/// All [`TerminologyBackend`] operations are implemented on this type, enabling
/// it to be placed directly in [`AppState`].
///
/// [`TerminologyBackend`]: crate::traits::TerminologyBackend
/// [`AppState`]: crate::state::AppState
#[derive(Clone)]
pub struct SqliteTerminologyBackend {
    pool: Pool<SqliteConnectionManager>,
    /// Most rows one evaluation of a ValueSet `compose` may read.
    pub(crate) max_compose_rows: usize,
    /// Advanced by every `invalidate_caches`. Part of the key under which a
    /// request keeps the expansion of a stored value set, so that a write made
    /// meanwhile is seen.
    pub(crate) store_generation: Arc<AtomicU64>,
    /// Most `concept_closure` rows an import may give a code system; see
    /// [`Self::with_max_closure_rows`].
    max_closure_rows: usize,
    /// In-process concept index for text-filtered implicit ValueSet expansions.
    ///
    /// Keyed by the implicit ValueSet URL; values are pre-sorted slices of
    /// all concepts for that URL loaded from `implicit_expansion_cache`.
    /// Filtering is done with pure-Rust `contains()` instead of SQLite FTS5,
    /// eliminating pool contention at high concurrency (EX03 optimisation).
    pub(crate) implicit_index: ImplicitIndex,

    /// Deduplication guard for background index-population threads.
    ///
    /// When the BFS fast path serves an EX03 request it queues one fill per
    /// URL on `implicit_fill_queue`.  This set prevents multiple concurrent
    /// VUs from each queueing the same URL.
    pub(crate) bg_index_pending: Arc<Mutex<HashSet<String>>>,

    /// Queue feeding the single background worker that fills
    /// `implicit_expansion_cache` and warms `implicit_index` for URLs first
    /// seen on the paged fast path. The worker starts on first use and stops
    /// when the last clone of this backend is dropped. The queue is bounded:
    /// when it is full the fill is skipped and a later request retries.
    pub(crate) implicit_fill_queue: value_set::ImplicitFillQueue,

    /// In-process concept index for inline-compose ValueSet expansions.
    ///
    /// Keyed by `"inline-compose:{sha256-hex}"` — the same key used by the
    /// DB-level `implicit_expansion_cache` table.  Populated during the first
    /// expansion for each unique compose body and pre-warmed at startup from any
    /// existing cache rows, so that repeated requests (e.g. k6 benchmark VUs)
    /// bypass `spawn_blocking` entirely once the index is warm.
    pub(crate) inline_compose_index: InlineComposeIndex,

    /// In-process concept index for property-filtered inline ValueSet expansions.
    ///
    /// Keyed by `"prop-result:{sha256-hex}"` of the compose body.  Populated on
    /// the first expansion that has property= + hierarchy compose filters (e.g.
    /// EX08: SNOMED finding-site + is-a + text).  The cached set contains ALL
    /// property-matched concepts (no text filter); subsequent requests with the
    /// same compose but a different text filter apply the filter in Rust,
    /// bypassing `spawn_blocking` and r2d2 pool contention entirely.
    pub(crate) property_result_cache: PropertyResultCache,

    /// In-process corpus index for plain multi-system text-filter expansions.
    ///
    /// Keyed by `"plain-fts:{sha256-hex}"` of the compose body.  Populated on
    /// the first filtered expansion where every include is a plain full-system
    /// include (EX07 pattern: multi-system text filter, no compose filters).
    /// The cached set contains ALL concepts from the included systems; any
    /// subsequent request for the same compose body (regardless of text filter)
    /// is served entirely from process memory via the trigram index, bypassing
    /// `spawn_blocking` and r2d2 pool contention.
    pub(crate) plain_fts_cache: PlainFtsCache,

    // ── Per-instance perf caches (iter3) ─────────────────────────────────────
    //
    // These were originally global `OnceLock<RwLock<HashMap<...>>>` statics,
    // but cargo runs tests in parallel across threads in the same binary;
    // distinct in-memory backends sharing the globals leaked entries across
    // tests (e.g. `is_concept_abstract` for `(http://example.org/cs, A)`
    // returning a stale `true` from another test). Per-instance caches make
    // every backend self-contained.
    /// CodeSystem URL → local property codes mapping for `notSelectable`.
    pub(crate) cs_abstract_prop_cache: Arc<RwLock<PropCodesMap>>,
    /// CodeSystem URL → local property codes mapping for `inactive`.
    pub(crate) cs_inactive_prop_cache: Arc<RwLock<PropCodesMap>>,
    /// `(system_url, code) → bool` result of `is_concept_abstract`.
    pub(crate) cs_concept_abstract_cache: Arc<RwLock<ConceptFlagMap>>,
    /// `(system_url, code) → bool` result of `is_concept_inactive`.
    pub(crate) cs_concept_inactive_cache: Arc<RwLock<ConceptFlagMap>>,
    /// CodeSystem URL → highest stored version (used in error messages).
    pub(crate) cs_version_for_msg_cache: Arc<RwLock<StringOptionMap>>,
    /// CodeSystem URL → `content` column value (e.g. `Some("fragment")`).
    pub(crate) cs_content_cache: Arc<RwLock<StringOptionMap>>,
    /// `code_systems.id` → `CodeSystem.hierarchyMeaning`, read by `$subsumes`
    /// on every request.
    pub(crate) cs_hierarchy_meaning_cache: Arc<RwLock<StringOptionMap>>,
    /// ValueSet URL → highest stored version (used in error messages).
    pub(crate) vs_version_for_msg_cache: Arc<RwLock<StringOptionMap>>,
    /// `(url, version) → resolved meta` for `resolve_code_system`.
    pub(crate) cs_resolved_meta_cache: Arc<RwLock<ResolvedMetaMap>>,
    /// Cache key → assembled `LookupResponse` for `$lookup`.
    pub(crate) lookup_response_cache: ResponseCache<LookupResponse>,
    /// Cache key → assembled `ValidateCodeResponse` for `ValueSet/$validate-code`.
    ///
    /// Same shape and motivation as `lookup_response_cache`: VC01-03 hammer the
    /// same `(url, system, code)` tuples across 50 VUs and the entire validate
    /// pipeline (resolve VS, expand, search expansion, version-mismatch checks,
    /// finish_validate_code_response) is pure-functional in the request → so a
    /// per-instance memo skips spawn_blocking, pool acquisition, and the
    /// resolve+expand SQL roundtrips. Invalidated by
    /// [`TerminologyCaches::invalidate_caches`] on bundle import and on every
    /// CRUD write.
    ///
    /// It previously carried the justification "no explicit invalidation
    /// required because hot-path bench loops reuse one backend, and tests
    /// instantiate fresh ones per case". That reasoning holds for the benchmark
    /// and for tests, and fails for a server: a `PUT` that adds or retires a
    /// code left this memo answering `$validate-code` from the superseded
    /// content indefinitely (issue #304).
    pub(crate) validate_code_response_cache: Arc<RwLock<ValidateCodeResponseMap>>,
    /// CodeSystem URL → highest stored version, used by `$validate-code` for
    /// `x-unknown-system` detection (`build_validate_response_async`). Same
    /// shape as `cs_language_cache` but per-instance to keep tests isolated.
    /// Invalidated alongside the in-memory implicit/inline indexes when
    /// `import_bundle` succeeds.
    pub(crate) cs_version_for_url_cache: Arc<RwLock<StringOptionMap>>,
    /// CodeSystem URL → existence flag, used by the per-coding existence checks
    /// in `process_vs_validate_code_inner` (VC03 hot path).  Replaces a
    /// `search(url=Some(sys), count=Some(1))` round-trip that loaded
    /// `resource_json` only to discard everything except `is_empty()`.
    /// Invalidated alongside the other per-instance caches on `import_bundle`.
    pub(crate) cs_exists_cache: Arc<RwLock<BoolMap>>,

    /// The stored resources operations refuse to use (unknown modifier
    /// extensions or implicit rules), read from the `use_refusal` columns.
    /// See [`crate::modifiers`].
    pub(crate) refused_index: Arc<crate::modifiers::RefusedIndexCache>,
    /// The stored global CodeSystem supplements
    /// (`CodeSystemOperations::global_supplements`). `$lookup`, `$expand` and
    /// `$validate-code` all ask for the list on every request, and it only
    /// changes when a CodeSystem is written.
    pub(crate) global_supplements_cache: Arc<RwLock<Option<GlobalSupplements>>>,
    /// The stored CodeSystem supplements that declare properties: the ones
    /// whose values a compose filter may have to read. See
    /// [`crate::backends::supplement_filters`].
    pub(crate) property_supplements_cache:
        Arc<RwLock<Option<crate::backends::supplement_filters::SharedPropertySupplements>>>,
    /// The reserved code spaces of the stored code systems
    /// (`CodeSystemOperations::reserved_code_spaces`), per version.
    pub(crate) reserved_code_spaces_cache:
        Arc<crate::backends::reserved_code_spaces::ReservedCodeSpaceCache>,
}

impl SqliteTerminologyBackend {
    /// Open (or create) the SQLite database at `db_path` and apply the schema.
    ///
    /// - Enables WAL journal mode for improved write concurrency.
    /// - Enables foreign key enforcement.
    /// - Creates all HTS tables if they do not yet exist.
    ///
    /// # Errors
    ///
    /// Returns [`HtsError::StorageError`] if the pool cannot be created or the
    /// schema migration fails.
    pub fn new(db_path: &str) -> Result<Self, HtsError> {
        Self::new_inner(db_path, true)
    }

    /// Like [`Self::new`] but defers the expensive `concepts_fts` prebuild and
    /// in-memory index pre-warm.
    ///
    /// The server startup path uses this so that bootstrap re-imports run
    /// *before* the FTS index is materialized: building FTS in `new` would
    /// (a) pay the 10–25 s prebuild on data that bootstrap is about to change,
    /// and (b) leave the index stale for any re-imported system. Callers MUST
    /// invoke [`Self::finalize_after_bootstrap`] before serving requests.
    pub fn new_without_fts_prebuild(db_path: &str) -> Result<Self, HtsError> {
        Self::new_inner(db_path, false)
    }

    fn new_inner(db_path: &str, prebuild_fts: bool) -> Result<Self, HtsError> {
        // Apply per-connection pragmas on every new connection from the pool.
        // journal_mode is file-level (WAL persists); the rest are per-connection.
        // `synchronous=NORMAL` is crash-safe under WAL (the journal mode set
        // at bootstrap below) and avoids an fsync on every commit — a
        // meaningful speed-up for bulk imports that commit one transaction
        // per batch of ~500 concepts.
        // PRAGMAs tuned for the benchmark sequence (EX01-03 populate large
        // implicit-cache rows that thrash the page cache; EX04/EX07/EX08 then
        // suffer from cold reads and WAL traversal).
        //   cache_size=-200000        — 200 MB per connection (was 32 MB)
        //   mmap_size=2 GiB           — read paths bypass syscalls (was 256 MB)
        //   wal_autocheckpoint=5000   — let WAL grow before checkpoint, reducing
        //                               reader/writer contention during bg writes
        let manager = SqliteConnectionManager::file(db_path).with_init(|conn| {
            conn.execute_batch(
                "PRAGMA foreign_keys=ON;
                 PRAGMA cache_size=-200000;
                 PRAGMA temp_store=MEMORY;
                 PRAGMA busy_timeout=30000;
                 PRAGMA synchronous=NORMAL;
                 PRAGMA mmap_size=2147483648;
                 PRAGMA wal_autocheckpoint=5000;",
            )?;
            request_scope::install(conn)
        });

        // Create and WAL-initialize the database file with a single connection
        // before building the pool. `Pool::build()` eagerly opens `max_size`
        // connections at once; against a not-yet-existent file that is a
        // concurrent-create race which logs spurious SQLITE_IOERR ("disk I/O
        // error") from r2d2's connection-retry path. Once the file exists in
        // WAL mode, the concurrent opens below are safe.
        helios_persistence::backends::sqlite::create_private_db_file(std::path::Path::new(db_path))
            .map_err(|e| {
                HtsError::StorageError(format!("Failed to create SQLite database file: {e}"))
            })?;
        helios_persistence::backends::sqlite::warn_wide_db_files(std::path::Path::new(db_path));
        rusqlite::Connection::open(db_path)
            .and_then(|c| c.execute_batch("PRAGMA journal_mode=WAL;"))
            .map_err(|e| {
                HtsError::StorageError(format!("Failed to initialize SQLite database: {e}"))
            })?;

        // Pool size sized for the benchmark's 50-VU sustained load plus
        // background implicit-cache populate threads (uncapped fan-out across
        // ~100 distinct `?fhir_vs=isa/<X>` URLs in EX01). At max_size=20,
        // tokio request tasks block on `pool.get()` once the bg writers are
        // active, which dominates EX04/EX07/EX08 latency in sequential
        // benchmarks. WAL handles concurrent readers fine; only one writer
        // at a time is enforced by SQLite, so adding read slack is safe.
        let pool = Pool::builder()
            .max_size(64)
            .build(manager)
            .map_err(|e| HtsError::StorageError(format!("Failed to create SQLite pool: {e}")))?;

        // Declare early so the init block can pre-warm the in-memory indexes.
        let implicit_index: ImplicitIndex = Arc::default();
        let inline_compose_index: InlineComposeIndex = Arc::default();
        let property_result_cache: PropertyResultCache = Arc::default();
        let plain_fts_cache: PlainFtsCache = Arc::default();
        // Bootstrap: apply WAL + schema on a single connection.
        {
            let mut conn = pool.get().map_err(|e| {
                HtsError::StorageError(format!("Failed to acquire connection for init: {e}"))
            })?;

            conn.execute_batch("PRAGMA journal_mode=WAL;")
                .map_err(|e| {
                    HtsError::StorageError(format!("Failed to configure SQLite pragmas: {e}"))
                })?;

            schema::apply(&conn)
                .map_err(|e| HtsError::StorageError(format!("Failed to apply HTS schema: {e}")))?;
            schema::migrate_search_columns(&conn).map_err(|e| {
                HtsError::StorageError(format!("Failed to apply search column migration: {e}"))
            })?;
            // Before the closure migration, which rebuilds the closures of the
            // code systems this gives new edges.
            schema::migrate_property_hierarchy(&mut conn).map_err(|e| {
                HtsError::StorageError(format!("Failed to apply property hierarchy migration: {e}"))
            })?;
            schema::migrate_concept_closure(&conn).map_err(|e| {
                HtsError::StorageError(format!("Failed to apply concept closure migration: {e}"))
            })?;
            schema::ensure_code_case_index(&conn).map_err(|e| {
                HtsError::StorageError(format!("Failed to create the code case index: {e}"))
            })?;
            // Drop legacy column-level UNIQUE on code_systems.url so multi-version
            // CodeSystems can share a canonical URL. Idempotent — no-op when the
            // table was already created without that constraint.
            schema::migrate_code_systems_drop_url_unique(&mut conn).map_err(|e| {
                HtsError::StorageError(format!(
                    "Failed to drop legacy code_systems.url UNIQUE: {e}"
                ))
            })?;
            schema::migrate_value_sets_drop_url_unique(&mut conn).map_err(|e| {
                HtsError::StorageError(format!("Failed to drop legacy value_sets.url UNIQUE: {e}"))
            })?;
            schema::migrate_bootstrap_imports_columns(&conn).map_err(|e| {
                HtsError::StorageError(format!(
                    "Failed to apply bootstrap_imports column migration: {e}"
                ))
            })?;
            // MUST run after the drop_url_unique rebuilds above: those recreate
            // code_systems / value_sets from a fixed column list and would drop
            // `authority_rank` if it had been added first.
            schema::migrate_authority_rank(&conn).map_err(|e| {
                HtsError::StorageError(format!("Failed to apply authority_rank migration: {e}"))
            })?;
            // See crates/hts/src/backends/sqlite/schema.rs::migrate_icd9cm_reimport
            // (issue #802): clears the ICD-9-CM ledger row exactly once so an
            // already-bootstrapped database re-imports it with the fixed parser.
            resource_identity::migrate(&mut conn)?;
            schema::migrate_icd9cm_reimport(&conn).map_err(|e| {
                HtsError::StorageError(format!("Failed to apply icd9cm reimport migration: {e}"))
            })?;
            schema::migrate_native_authority_rank(&conn).map_err(|e| {
                HtsError::StorageError(format!(
                    "Failed to apply native authority_rank backfill: {e}"
                ))
            })?;
            schema::migrate_native_concept_map_authority_rank(&conn).map_err(|e| {
                HtsError::StorageError(format!(
                    "Failed to apply native ConceptMap authority_rank backfill: {e}"
                ))
            })?;
            schema::migrate_snomed_edition_versions(&conn).map_err(|e| {
                HtsError::StorageError(format!(
                    "Failed to apply SNOMED CT edition version migration: {e}"
                ))
            })?;
            // After every migration that rebuilds a resource table.
            use_refusal::migrate(&conn)?;
            translate_store::migrate(&conn)?;

            // FTS prebuild + index pre-warm. Skipped when `prebuild_fts` is
            // false (server startup path): bootstrap re-imports run first and
            // [`Self::finalize_after_bootstrap`] performs these steps once on
            // the final data. The implicit_expansion_cache is intentionally kept
            // across restarts: populate_implicit_cache runs inside a BEGIN
            // EXCLUSIVE transaction, so SQLite rolls back any partial write on
            // crash — the entries are always fully committed or fully absent.
            // Persisting the cache means repeated server restarts (e.g. benchmark
            // reruns) start warm rather than cold. Cache entries are invalidated
            // per-code-system when new data is imported (see
            // fhir_bundle::write_code_system).
            if prebuild_fts {
                // Incrementally build the concepts_fts trigram index for any
                // system not already tracked in concepts_fts_built (issue #295).
                // No blanket wipe: per-system invalidation on (re)import keeps
                // the tracker authoritative, so this only builds what is
                // genuinely missing and is a no-op on a warm reopen. For a first
                // load of large systems (SNOMED 638K, LOINC 181K) it still
                // tokenises the full corpus once. Runs synchronously before the
                // server accepts requests.
                let built = value_set::prebuild_concepts_fts(&conn);
                if built > 0 {
                    // Update query-planner statistics only when a build ran;
                    // stats persist on disk across reopens.
                    let _ = conn.execute_batch(
                        "ANALYZE concept_hierarchy; ANALYZE concepts; ANALYZE concept_closure; \
                         ANALYZE concept_properties; ANALYZE concept_designations; \
                         ANALYZE code_systems; ANALYZE value_sets; ANALYZE concept_maps;",
                    );
                }

                // Pre-warm the in-memory concept index from any implicit-expansion
                // entries that are already persisted in implicit_expansion_cache.
                // On a warm restart (e.g. repeated benchmark runs) this lets the
                // async hot path in expand() fire immediately without waiting for
                // a background build thread.  No-op on first run (empty cache).
                value_set::reconcile_implicit_cache_at_startup(&conn);
                value_set::prebuild_implicit_index(&conn, &implicit_index);

                // Pre-warm the inline-compose in-memory index from any persisted
                // "inline-compose:*" entries.  Eliminates spawn_blocking contention
                // for repeated inline ValueSet $expand calls (e.g. EX06 benchmark).
                value_set::prebuild_inline_compose_index(&conn, &inline_compose_index);
            }
        }

        info!(db_path, "SQLite terminology backend initialized");

        Ok(Self {
            pool,
            max_compose_rows: crate::config::DEFAULT_MAX_COMPOSE_ROWS,
            store_generation: Arc::default(),
            max_closure_rows: MAX_CLOSURE_ROWS,
            implicit_index,
            bg_index_pending: Arc::new(Mutex::new(HashSet::new())),
            implicit_fill_queue: Arc::default(),
            inline_compose_index,
            property_result_cache,
            plain_fts_cache,
            cs_abstract_prop_cache: Arc::new(RwLock::new(HashMap::new())),
            cs_inactive_prop_cache: Arc::new(RwLock::new(HashMap::new())),
            cs_concept_abstract_cache: Arc::new(RwLock::new(HashMap::new())),
            cs_concept_inactive_cache: Arc::new(RwLock::new(HashMap::new())),
            cs_version_for_msg_cache: Arc::new(RwLock::new(HashMap::new())),
            cs_content_cache: Arc::new(RwLock::new(HashMap::new())),
            cs_hierarchy_meaning_cache: Arc::new(RwLock::new(HashMap::new())),
            vs_version_for_msg_cache: Arc::new(RwLock::new(HashMap::new())),
            cs_resolved_meta_cache: Arc::new(RwLock::new(HashMap::new())),
            lookup_response_cache: response_cache(code_system::LOOKUP_RESPONSE_CACHE_MAX),
            validate_code_response_cache: Arc::new(RwLock::new(HashMap::new())),
            cs_version_for_url_cache: Arc::new(RwLock::new(HashMap::new())),
            cs_exists_cache: Arc::new(RwLock::new(HashMap::new())),
            refused_index: Arc::default(),
            global_supplements_cache: Arc::new(RwLock::new(None)),
            property_supplements_cache: Arc::new(RwLock::new(None)),
            reserved_code_spaces_cache: Arc::default(),
        })
    }

    /// Report the CodeSystem, ValueSet and ConceptMap rows that still have no
    /// `authority_rank` (see [`crate::backends::UnrankedContent`]).
    pub fn unranked_content(&self) -> Result<crate::backends::UnrankedContent, HtsError> {
        let conn = self
            .pool
            .get()
            .map_err(|e| HtsError::StorageError(format!("Failed to acquire connection: {e}")))?;
        schema::unranked_content(&conn)
            .map_err(|e| HtsError::StorageError(format!("Failed to count unranked content: {e}")))
    }

    /// Perform the post-bootstrap preparation that [`Self::new`] would normally
    /// do inline, but on the final post-import data.
    ///
    /// Intended to be called once after [`Self::new_without_fts_prebuild`] and
    /// the bootstrap directory sync, before the server begins accepting
    /// requests. It:
    ///
    /// 1. Rebuilds any concept closures that bootstrap re-imports invalidated.
    ///    `migrate_concept_closure` only touches systems that have concepts
    ///    but no closure rows, so unchanged systems cost nothing while a
    ///    re-imported SNOMED/LOINC system is rebuilt.
    /// 2. Incrementally builds the `concepts_fts` index for any system not yet
    ///    recorded in `concepts_fts_built` (missing or invalidated by a
    ///    bootstrap re-import), and refreshes the in-memory
    ///    implicit/inline-compose indexes — plus planner statistics only when a
    ///    build actually ran. Unchanged systems cost nothing, so a warm restart
    ///    does no FTS work before the server binds (issue #295).
    ///
    /// # Errors
    ///
    /// Returns [`HtsError::StorageError`] if a pooled connection cannot be
    /// acquired or the closure rebuild fails. A code system left without a
    /// closure for its size is in the result: the server can start, an import
    /// must report it. FTS/index pre-warm failures are
    /// non-fatal (logged via the underlying helpers) and do not error.
    pub fn finalize_after_bootstrap(&self) -> Result<ClosureRebuild, HtsError> {
        let conn = self
            .pool
            .get()
            .map_err(|e| HtsError::StorageError(format!("Failed to acquire connection: {e}")))?;

        // Rebuild closures wiped by bootstrap re-import (idempotent — only
        // systems missing closure rows are recomputed).
        let closures = schema::migrate_concept_closure_within(&conn, self.max_closure_rows)
            .map_err(|e| {
                HtsError::StorageError(format!("Failed to rebuild concept closure: {e}"))
            })?;

        // Incrementally (re)build FTS for exactly the systems whose index is
        // missing or was invalidated by a bootstrap re-import — NOT a blanket
        // wipe + full rebuild on every boot (issue #295). When nothing changed
        // (a warm restart, or an `hts import`-prepared DB) this is a near-instant
        // no-op, so the server binds without re-tokenising the whole corpus.
        // Only refresh planner statistics when we actually built something:
        // ANALYZE stats persist on disk across restarts, so a no-op boot needs
        // none.
        let built = value_set::prebuild_concepts_fts(&conn);
        if built > 0 {
            let _ = conn.execute_batch(
                "ANALYZE concept_hierarchy; ANALYZE concepts; ANALYZE concept_closure; \
                 ANALYZE concept_properties; ANALYZE concept_designations; \
                 ANALYZE code_systems; ANALYZE value_sets; ANALYZE concept_maps;",
            );
        }
        value_set::reconcile_implicit_cache_at_startup(&conn);
        value_set::prebuild_implicit_index(&conn, &self.implicit_index);
        value_set::prebuild_inline_compose_index(&conn, &self.inline_compose_index);
        Ok(closures)
    }

    /// Open an **in-memory** SQLite database (useful for tests).
    ///
    /// Each call creates a fresh, isolated database.
    #[allow(dead_code)]
    pub fn in_memory() -> Result<Self, HtsError> {
        // Use a shared-cache URI so all pool connections share the same in-memory DB.
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let uri = format!("file:hts_mem_{id}?mode=memory&cache=shared");

        let manager = SqliteConnectionManager::file(&uri).with_init(request_scope::install);
        let pool = Pool::builder()
            .max_size(4)
            .build(manager)
            .map_err(|e| HtsError::StorageError(format!("Failed to create in-memory pool: {e}")))?;

        {
            let mut conn = pool.get().map_err(|e| {
                HtsError::StorageError(format!("Failed to acquire in-memory connection: {e}"))
            })?;
            conn.execute_batch("PRAGMA foreign_keys=ON; PRAGMA synchronous=NORMAL;")
                .map_err(|e| {
                    HtsError::StorageError(format!("Failed to configure in-memory pragmas: {e}"))
                })?;
            schema::apply(&conn).map_err(|e| {
                HtsError::StorageError(format!("Failed to apply in-memory schema: {e}"))
            })?;
            schema::migrate_search_columns(&conn).map_err(|e| {
                HtsError::StorageError(format!(
                    "Failed to apply in-memory search column migration: {e}"
                ))
            })?;
            schema::ensure_code_case_index(&conn).map_err(|e| {
                HtsError::StorageError(format!("Failed to create the code case index: {e}"))
            })?;
            schema::migrate_code_systems_drop_url_unique(&mut conn).map_err(|e| {
                HtsError::StorageError(format!(
                    "Failed to drop legacy code_systems.url UNIQUE: {e}"
                ))
            })?;
            schema::migrate_value_sets_drop_url_unique(&mut conn).map_err(|e| {
                HtsError::StorageError(format!("Failed to drop legacy value_sets.url UNIQUE: {e}"))
            })?;
            // See the on-disk path: must follow the drop_url_unique rebuilds.
            schema::migrate_authority_rank(&conn).map_err(|e| {
                HtsError::StorageError(format!("Failed to apply authority_rank migration: {e}"))
            })?;
            // See crates/hts/src/backends/sqlite/schema.rs::migrate_icd9cm_reimport
            // (issue #802): clears the ICD-9-CM ledger row exactly once so an
            // already-bootstrapped database re-imports it with the fixed parser.
            resource_identity::migrate(&mut conn)?;
            schema::migrate_icd9cm_reimport(&conn).map_err(|e| {
                HtsError::StorageError(format!("Failed to apply icd9cm reimport migration: {e}"))
            })?;
            schema::migrate_native_authority_rank(&conn).map_err(|e| {
                HtsError::StorageError(format!(
                    "Failed to apply native authority_rank backfill: {e}"
                ))
            })?;
            schema::migrate_native_concept_map_authority_rank(&conn).map_err(|e| {
                HtsError::StorageError(format!(
                    "Failed to apply native ConceptMap authority_rank backfill: {e}"
                ))
            })?;
            schema::migrate_snomed_edition_versions(&conn).map_err(|e| {
                HtsError::StorageError(format!(
                    "Failed to apply SNOMED CT edition version migration: {e}"
                ))
            })?;
            // After every migration that rebuilds a resource table.
            use_refusal::migrate(&conn)?;
            translate_store::migrate(&conn)?;
        }

        Ok(Self {
            pool,
            max_compose_rows: crate::config::DEFAULT_MAX_COMPOSE_ROWS,
            store_generation: Arc::default(),
            max_closure_rows: MAX_CLOSURE_ROWS,
            implicit_index: Arc::default(),
            bg_index_pending: Arc::new(Mutex::new(HashSet::new())),
            implicit_fill_queue: Arc::default(),
            inline_compose_index: Arc::default(),
            property_result_cache: Arc::default(),
            plain_fts_cache: Arc::default(),
            cs_abstract_prop_cache: Arc::new(RwLock::new(HashMap::new())),
            cs_inactive_prop_cache: Arc::new(RwLock::new(HashMap::new())),
            cs_concept_abstract_cache: Arc::new(RwLock::new(HashMap::new())),
            cs_concept_inactive_cache: Arc::new(RwLock::new(HashMap::new())),
            cs_version_for_msg_cache: Arc::new(RwLock::new(HashMap::new())),
            cs_content_cache: Arc::new(RwLock::new(HashMap::new())),
            cs_hierarchy_meaning_cache: Arc::new(RwLock::new(HashMap::new())),
            vs_version_for_msg_cache: Arc::new(RwLock::new(HashMap::new())),
            cs_resolved_meta_cache: Arc::new(RwLock::new(HashMap::new())),
            lookup_response_cache: response_cache(code_system::LOOKUP_RESPONSE_CACHE_MAX),
            validate_code_response_cache: Arc::new(RwLock::new(HashMap::new())),
            cs_version_for_url_cache: Arc::new(RwLock::new(HashMap::new())),
            cs_exists_cache: Arc::new(RwLock::new(HashMap::new())),
            refused_index: Arc::default(),
            global_supplements_cache: Arc::new(RwLock::new(None)),
            property_supplements_cache: Arc::new(RwLock::new(None)),
            reserved_code_spaces_cache: Arc::default(),
        })
    }

    /// Sets how many rows one evaluation of a ValueSet `compose` may read
    /// (`HTS_MAX_COMPOSE_ROWS`). The default is
    /// [`DEFAULT_MAX_COMPOSE_ROWS`](crate::config::DEFAULT_MAX_COMPOSE_ROWS).
    pub fn with_max_compose_rows(mut self, rows: usize) -> Self {
        self.max_compose_rows = rows;
        self
    }

    /// Replaces how many `concept_closure` rows an import, the finalization of
    /// one, or a REST write may give a code system before it is refused with
    /// [`HtsError::TooCostly`]. The default is 200,000,000. A REST write never
    /// gets more than 1,000,000.
    pub fn with_max_closure_rows(mut self, rows: usize) -> Self {
        self.max_closure_rows = rows;
        self
    }

    /// Borrow the underlying r2d2 connection pool.
    pub fn pool(&self) -> &Pool<SqliteConnectionManager> {
        &self.pool
    }

    /// Whether every resource in `refused` is still held by a REST resource,
    /// so that importing its file again would leave the same resources out.
    pub fn import_refusals_stand(
        &self,
        refused: &[crate::import::RefusedResource],
    ) -> Result<bool, HtsError> {
        let conn = self
            .pool
            .get()
            .map_err(|error| HtsError::StorageError(error.to_string()))?;
        let has_resources: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table'                  AND name = 'resources')",
                [],
                |row| row.get(0),
            )
            .map_err(|error| HtsError::StorageError(error.to_string()))?;
        if !has_resources {
            return Ok(refused.is_empty());
        }
        for resource in refused {
            let Some(kind) = crate::backends::resource_identity::ResourceKind::from_resource_type(
                &resource.resource_type,
            ) else {
                return Ok(false);
            };
            match resource_identity::check_import_owner(
                &conn,
                kind,
                &resource.id,
                &resource.url,
                resource.version.as_deref(),
            ) {
                Err(HtsError::Conflict(_)) => {}
                Ok(()) => return Ok(false),
                Err(error) => return Err(error),
            }
        }
        Ok(true)
    }
}

// ── TerminologyMetadata ────────────────────────────────────────────────────────

impl TerminologyMetadata for SqliteTerminologyBackend {
    fn resource_identity_by_id(
        &self,
        resource_type: &str,
        id: &str,
    ) -> Result<Option<crate::types::ResourceIdentity>, HtsError> {
        let Some(kind) =
            crate::backends::resource_identity::ResourceKind::from_resource_type(resource_type)
        else {
            return Ok(None);
        };
        use rusqlite::OptionalExtension;
        let conn = self
            .pool
            .get()
            .map_err(|error| HtsError::StorageError(error.to_string()))?;
        conn.query_row(
            &format!(
                "SELECT url, version, json_extract(resource_json, '$.language') FROM {} \
                 WHERE {} = ?1",
                kind.table(),
                kind.sqlite_identity_expression()
            ),
            [id],
            |row| {
                Ok(crate::types::ResourceIdentity {
                    id: id.to_owned(),
                    url: row.get(0)?,
                    version: row.get(1)?,
                    language: row.get(2)?,
                })
            },
        )
        .optional()
        .map_err(|error| HtsError::StorageError(error.to_string()))
    }

    fn resource_by_id(
        &self,
        resource_type: &str,
        id: &str,
    ) -> Result<Option<serde_json::Value>, HtsError> {
        let Some(kind) =
            crate::backends::resource_identity::ResourceKind::from_resource_type(resource_type)
        else {
            return Ok(None);
        };
        let conn = self
            .pool
            .get()
            .map_err(|error| HtsError::StorageError(error.to_string()))?;
        resource_identity::read(&conn, kind, id)
    }

    fn backend_name(&self) -> &'static str {
        "sqlite"
    }

    /// Query the `code_systems` table and return all stored canonical URLs.
    fn supported_systems(&self) -> Vec<String> {
        let conn = match self.pool.get() {
            Ok(c) => c,
            Err(_) => return vec![],
        };

        let mut stmt = match conn.prepare("SELECT url FROM code_systems ORDER BY url") {
            Ok(s) => s,
            Err(_) => return vec![],
        };

        stmt.query_map([], |row| row.get::<_, String>(0))
            .map(|rows| rows.filter_map(|r| r.ok()).collect())
            .unwrap_or_default()
    }

    /// The SQLite backend pre-materialises `concept_hierarchy` at import time,
    /// so `$subsumes` lookups are O(1) — subsumption is fully supported.
    fn supports_subsumption(&self) -> bool {
        true
    }

    /// Look up the canonical URL through the unique public resource ID.
    /// Returns `None` when the ID is unknown.
    fn resource_url_by_id(&self, resource_type: &str, id: &str) -> Option<String> {
        let kind =
            crate::backends::resource_identity::ResourceKind::from_resource_type(resource_type)?;
        let conn = self.pool.get().ok()?;
        resource_identity::url(&conn, kind, id).ok().flatten()
    }
}

// ── Multi-version helpers (shared by code_system.rs + value_set.rs) ───────────

/// `true` for versions like `"1"` or `"2"` that should match any version
/// starting with that segment.
pub(super) fn code_system_version_is_short(ver: &str) -> bool {
    !ver.contains('.') && ver.chars().all(|c| c.is_ascii_digit())
}

/// Pick the highest-version row that matches `pattern`.
///
/// Each `x` segment in the pattern is a wildcard.  Bare numeric prefixes
/// (e.g. `"1"`) match any version starting with that segment.  Returns
/// `None` when no candidate matches.
pub(super) fn code_system_select_version_match(
    candidates: &[(String, Option<String>)],
    pattern: &str,
) -> Option<(String, Option<String>)> {
    let segments: Vec<&str> = pattern.split('.').collect();
    candidates
        .iter()
        .filter(|(_, v)| match v {
            Some(actual) => code_system_version_matches(actual, &segments),
            None => false,
        })
        .max_by(|a, b| a.1.cmp(&b.1))
        .cloned()
}

fn code_system_version_matches(actual: &str, pattern_segments: &[&str]) -> bool {
    let actual_segments: Vec<&str> = actual.split('.').collect();
    if pattern_segments.len() > actual_segments.len() {
        return false;
    }
    pattern_segments
        .iter()
        .zip(actual_segments.iter())
        .all(|(p, a)| *p == "x" || *p == *a)
}

// ── BundleImportBackend ────────────────────────────────────────────────────────

impl TerminologyCaches for SqliteTerminologyBackend {
    /// Evict every in-memory index and response memo so the next read re-derives
    /// from SQLite.
    ///
    /// Called after a bundle import *and* after every CRUD write (issue #304).
    /// Previously this cleared only the four concept indexes plus two CS
    /// metadata caches, on the argument that the response memos needed no
    /// invalidation because "hot-path bench loops reuse one backend, and tests
    /// instantiate fresh ones per case". That is true of the benchmark and
    /// false of a server: a `PUT /CodeSystem/{id}` that changes a display, or
    /// adds a code, left `lookup_response_cache` and
    /// `validate_code_response_cache` answering from the superseded content
    /// indefinitely.
    ///
    /// # Totality is enforced by the compiler
    ///
    /// The destructuring below names every field with no `..` rest pattern, so
    /// adding a seventeenth cache to [`SqliteTerminologyBackend`] fails to
    /// compile (E0027) until the author names it here and decides whether it
    /// needs clearing. The previous drift — six of sixteen caches cleared, the
    /// gap invisible — is not reachable from this shape.
    fn invalidate_caches(&self) {
        // Exhaustive by construction: no `..`. See the doc comment above.
        let Self {
            // Not a cache: the connection pool itself.
            pool: _,
            // Not a cache: a configured limit.
            max_compose_rows: _,
            // Not a cache: advanced below.
            store_generation,
            // Not a cache: a limit.
            max_closure_rows: _,
            // Not a cache: a dedup guard for in-flight background index builds.
            // Clearing it would permit duplicate populate threads, not fresher
            // data — the threads it guards write to caches that this method is
            // about to empty anyway.
            bg_index_pending: _,
            // Not a cache: the queue of pending background fills. A queued
            // fill re-reads the tables when it runs, so it cannot write
            // anything staler than this method leaves behind.
            implicit_fill_queue: _,
            implicit_index,
            inline_compose_index,
            property_result_cache,
            plain_fts_cache,
            cs_abstract_prop_cache,
            cs_inactive_prop_cache,
            cs_concept_abstract_cache,
            cs_concept_inactive_cache,
            cs_version_for_msg_cache,
            cs_content_cache,
            cs_hierarchy_meaning_cache,
            vs_version_for_msg_cache,
            cs_resolved_meta_cache,
            lookup_response_cache,
            validate_code_response_cache,
            cs_version_for_url_cache,
            cs_exists_cache,
            refused_index,
            global_supplements_cache,
            property_supplements_cache,
            reserved_code_spaces_cache,
        } = self;
        store_generation.fetch_add(1, Ordering::SeqCst);

        // Clear one `RwLock`-guarded map, ignoring a poisoned lock: a poisoned
        // cache is already unusable, and failing a write because some unrelated
        // reader panicked would be worse than leaving it be.
        macro_rules! clear {
            ($($cache:expr),* $(,)?) => {
                $(if let Ok(mut guard) = $cache.write() { guard.clear(); })*
            };
        }

        // The bounded concept-index caches clear themselves.
        implicit_index.clear();
        inline_compose_index.clear();
        property_result_cache.clear();
        plain_fts_cache.clear();
        refused_index.clear();

        clear!(
            cs_abstract_prop_cache,
            cs_inactive_prop_cache,
            cs_concept_abstract_cache,
            cs_concept_inactive_cache,
            cs_version_for_msg_cache,
            cs_content_cache,
            cs_hierarchy_meaning_cache,
            vs_version_for_msg_cache,
            cs_resolved_meta_cache,
            lookup_response_cache,
            validate_code_response_cache,
            cs_version_for_url_cache,
            cs_exists_cache,
        );

        if let Ok(mut guard) = global_supplements_cache.write() {
            *guard = None;
        }
        if let Ok(mut guard) = property_supplements_cache.write() {
            *guard = None;
        }
        reserved_code_spaces_cache.clear();

        // Process-global caches shared by every backend instance in this
        // process. CodeSystem writes and deletes already drop these on the
        // paths they cover; doing it here too makes the hook total
        // regardless of which resource type was written, and both are cheap.
        invalidate_cs_id_cache();
        invalidate_cs_language_cache();
        code_case::invalidate_case_cache();
    }
}

#[async_trait]
impl BundleImportBackend for SqliteTerminologyBackend {
    fn max_closure_rows(&self) -> usize {
        self.max_closure_rows
    }

    /// Parse a FHIR Bundle from raw JSON bytes and insert all contained
    /// terminology resources into SQLite.
    ///
    /// Delegates to `crate::import::fhir_bundle::import_bundle_sync` on a
    /// blocking thread to avoid holding the async executor while performing
    /// synchronous SQLite I/O.
    async fn import_bundle(
        &self,
        _ctx: &TenantContext,
        data: &[u8],
    ) -> Result<ImportStats, HtsError> {
        let pool = self.pool.clone();
        let max_closure_rows = self.max_closure_rows;
        let data_vec = data.to_vec();

        let result = tokio::task::spawn_blocking(move || {
            crate::import::fhir_bundle::import_bundle_sync(&pool, &data_vec, max_closure_rows)
        })
        .await
        .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))?;

        if result.is_ok() {
            self.invalidate_caches();
        }

        result
    }

    /// Insert an already-parsed bundle, skipping the JSON parse step.
    async fn import_parsed(
        &self,
        _ctx: &TenantContext,
        parsed: crate::import::bundle_parser::ParsedBundle,
    ) -> Result<ImportStats, HtsError> {
        let pool = self.pool.clone();
        let max_closure_rows = self.max_closure_rows;

        let result = tokio::task::spawn_blocking(move || {
            crate::import::fhir_bundle::import_parsed_sync(&pool, &parsed, max_closure_rows)
        })
        .await
        .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))?;

        if result.is_ok() {
            self.invalidate_caches();
        }

        result
    }

    /// Rebuild closures for systems left with hierarchy but none, on a blocking
    /// thread — the build is a recursive SQL walk that can take tens of seconds
    /// for a large system.
    async fn rebuild_closures(&self) -> Result<ClosureRebuild, HtsError> {
        let pool = self.pool.clone();
        let max_closure_rows = self.max_closure_rows;
        let outcome = tokio::task::spawn_blocking(move || -> Result<ClosureRebuild, HtsError> {
            let conn = pool.get().map_err(|e| {
                HtsError::StorageError(format!("Failed to acquire connection: {e}"))
            })?;
            schema::migrate_concept_closure_within(&conn, max_closure_rows).map_err(|e| {
                HtsError::StorageError(format!("Failed to rebuild concept closure: {e}"))
            })
        })
        .await
        .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))??;

        // An answer from the closure-less state, or one that must now be
        // refused, may be sitting in the caches.
        if outcome.changed_answers() {
            self.invalidate_caches();
        }
        Ok(outcome)
    }

    async fn code_system_has_concepts(
        &self,
        _ctx: &TenantContext,
        url: &str,
    ) -> Result<bool, HtsError> {
        let pool = self.pool.clone();
        let url = url.to_string();
        request_blocking(move || -> Result<bool, HtsError> {
            let conn = pool
                .get()
                .map_err(|e| HtsError::StorageError(format!("Pool error: {e}")))?;
            conn.query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM concepts c
                     JOIN code_systems s ON c.system_id = s.id
                     WHERE s.url = ?1
                 )",
                rusqlite::params![url],
                |r| r.get(0),
            )
            .map_err(|e| HtsError::StorageError(e.to_string()))
        })
        .await
        .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))?
    }

    async fn code_system_version_has_concepts(
        &self,
        _ctx: &TenantContext,
        url: &str,
        version: &str,
    ) -> Result<bool, HtsError> {
        let pool = self.pool.clone();
        let url = url.to_string();
        let version = version.to_string();
        request_blocking(move || -> Result<bool, HtsError> {
            let conn = pool
                .get()
                .map_err(|e| HtsError::StorageError(format!("Pool error: {e}")))?;
            conn.query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM concepts c
                     JOIN code_systems s ON c.system_id = s.id
                     WHERE s.url = ?1 AND s.version = ?2
                 )",
                rusqlite::params![url, version],
                |r| r.get(0),
            )
            .map_err(|e| HtsError::StorageError(e.to_string()))
        })
        .await
        .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))?
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traits::TerminologyMetadata;

    fn backend() -> SqliteTerminologyBackend {
        SqliteTerminologyBackend::in_memory().expect("in-memory backend should initialise")
    }

    #[test]
    fn backend_name_is_sqlite() {
        assert_eq!(backend().backend_name(), "sqlite");
    }

    #[test]
    fn string_search_rolls_back_after_query_error() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        let query = ResourceSearchQuery::default();
        let search = ResourceStringSearch::new(&query);

        let error = search_resources(
            &mut conn,
            "missing_search_table",
            "CodeSystem",
            query,
            search,
            false,
        )
        .unwrap_err();

        assert!(matches!(error, HtsError::StorageError(_)));
        assert!(
            conn.is_autocommit(),
            "failed search must close its transaction"
        );
    }

    #[test]
    fn supported_systems_empty_initially() {
        let b = backend();
        assert!(
            b.supported_systems().is_empty(),
            "no systems should exist in a fresh DB"
        );
    }

    #[test]
    fn supported_systems_after_insert() {
        let b = backend();

        let conn = b.pool().get().unwrap();
        conn.execute(
            "INSERT INTO code_systems (id, url, status, content, created_at, updated_at)
             VALUES ('cs1', 'http://example.org/cs', 'active', 'complete', '2024-01-01', '2024-01-01')",
            [],
        )
        .unwrap();
        drop(conn);

        let systems = b.supported_systems();
        assert_eq!(systems, vec!["http://example.org/cs".to_string()]);
    }

    #[test]
    fn supports_subsumption_is_true() {
        assert!(backend().supports_subsumption());
    }

    #[test]
    fn bounded_cache_insert_evicts_instead_of_freezing() {
        // The pre-fix policy froze the cache once full: keys beyond `max` were
        // never admitted. With eviction, the map stays at `max` but always
        // admits the newest key (the regression we are guarding against).
        let mut map: HashMap<i32, i32> = HashMap::new();
        let max = 3;
        for i in 0..100 {
            bounded_cache_insert(&mut map, i, i * 10, max);
            assert!(map.len() <= max, "cache must never exceed its bound");
            // The just-inserted key is always present (random replacement only
            // evicts a *different*, pre-existing entry to make room).
            assert_eq!(map.get(&i), Some(&(i * 10)), "newest key must be admitted");
        }
        assert_eq!(map.len(), max, "a saturated cache stays at its bound");
    }

    #[test]
    fn bounded_cache_insert_overwrite_does_not_evict() {
        // Re-inserting an existing key updates in place without evicting, so a
        // full cache of distinct keys is preserved on a refresh.
        let mut map: HashMap<&str, i32> = HashMap::new();
        let max = 2;
        bounded_cache_insert(&mut map, "a", 1, max);
        bounded_cache_insert(&mut map, "b", 2, max);
        bounded_cache_insert(&mut map, "a", 99, max); // overwrite, not grow
        assert_eq!(map.len(), 2);
        assert_eq!(map.get("a"), Some(&99));
        assert_eq!(map.get("b"), Some(&2));
    }

    #[test]
    fn bounded_cache_insert_refuses_an_oversized_key() {
        let limit = crate::backends::BACKEND_CACHE_MAX_KEY_BYTES;
        let mut map: HashMap<String, i32> = HashMap::new();
        bounded_cache_insert(&mut map, "k".repeat(limit), 1, 8);
        assert_eq!(map.len(), 1, "a key at the limit is stored");
        bounded_cache_insert(&mut map, "k".repeat(limit + 1), 2, 8);
        assert_eq!(map.len(), 1, "a key above the limit is not stored");

        let mut pairs: HashMap<(String, String), bool> = HashMap::new();
        bounded_cache_insert(
            &mut pairs,
            ("s".repeat(limit / 2), "c".repeat(limit / 2 + 1)),
            true,
            8,
        );
        assert!(pairs.is_empty(), "a pair is measured as a whole");
    }

    #[test]
    fn bounded_cache_insert_stores_nothing_for_an_abandoned_request() {
        let mut map: HashMap<i32, i32> = HashMap::new();
        {
            let _abandoned = request_scope::abandoned_for_test();
            bounded_cache_insert(&mut map, 1, 1, 8);
            assert!(map.is_empty(), "an abandoned request must not fill a cache");
        }
        bounded_cache_insert(&mut map, 1, 1, 8);
        assert_eq!(map.get(&1), Some(&1));
    }

    #[test]
    fn bounded_cache_insert_zero_max_is_noop() {
        let mut map: HashMap<i32, i32> = HashMap::new();
        bounded_cache_insert(&mut map, 1, 1, 0);
        assert!(map.is_empty(), "max=0 must never store anything");
    }

    #[test]
    fn new_with_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("hts_test.db");
        let b = SqliteTerminologyBackend::new(db_path.to_str().unwrap())
            .expect("file-based backend should initialise");
        assert_eq!(b.backend_name(), "sqlite");
        assert!(b.supported_systems().is_empty());
    }

    /// #3526: a database file the backend creates is owner-only.
    #[cfg(unix)]
    #[test]
    fn a_created_database_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("hts_private.db");
        let _backend = SqliteTerminologyBackend::new(db_path.to_str().unwrap())
            .expect("file-based backend should initialise");

        let mode_of =
            |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode_of(&db_path), 0o600);
        let wal = dir.path().join("hts_private.db-wal");
        if wal.exists() {
            assert_eq!(mode_of(&wal), 0o600);
        }
    }

    /// #3746: an existing database that other accounts can read is reported
    /// for the startup warning and keeps its mode.
    #[cfg(unix)]
    #[test]
    fn an_existing_wide_database_file_is_reported_and_keeps_its_mode() {
        use helios_persistence::backends::sqlite::wide_db_files;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("hts_wide.db");
        std::fs::File::create(&db_path).unwrap();
        std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(wide_db_files(&db_path).len(), 1);

        let _backend = SqliteTerminologyBackend::new(db_path.to_str().unwrap())
            .expect("file-based backend should initialise");

        let mode = std::fs::metadata(&db_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
        let wide = wide_db_files(&db_path);
        assert!(
            wide.iter().any(|f| f.path == db_path && f.mode == 0o644),
            "{wide:?}"
        );
    }
}
