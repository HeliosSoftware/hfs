//! PostgreSQL-backed terminology service backend.
//!
//! Gated by the `postgres` feature flag. Uses `deadpool-postgres` for async
//! connection pooling and `tokio-postgres` for query execution.

pub mod schema;

mod closure_table;
pub(crate) mod code_case;
mod code_system;
mod compact_expansion;
mod concept_map;
mod expansion_cache;
pub(crate) mod resource_identity;
mod supplement_filters;
pub(crate) mod translate_store;
pub(crate) mod use_refusal;
mod value_set;

use async_trait::async_trait;
use deadpool_postgres::{Config, GenericClient, Pool, Runtime};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tracing::info;

use crate::backends::concept_closure::{
    ClosureRebuild, MAX_CLOSURE_ROWS, MAX_REST_CLOSURE_ROWS, refusal_of, rest_refusal_of,
};
use crate::backends::response_cache::{ResponseCache, response_cache};
use crate::error::HtsError;
use crate::import::bundle_parser::{self, ParsedCodeSystem, ParsedConceptMap, ParsedValueSet};
use crate::import::{BundleImportBackend, ImportStats};
use crate::slots::{RequestSlots, SLOT_WAIT};
use crate::string_search::{ResourceSearchRow, ResourceStringSearch, filter_rows};
use crate::traits::{TerminologyCaches, TerminologyMetadata};
use crate::types::{LookupResponse, ResourceSearchQuery, SubsumesResponse, TranslateResponse};
use helios_persistence::backends::postgres::tls::{
    self, PostgresChannelBinding, PostgresSslMode, PostgresSslNegotiation, PostgresTlsSettings,
};
use helios_persistence::core::database_url::redact_database_url;
use helios_persistence::tenant::TenantContext;

use self::expansion_cache::ExpansionCache;

/// `(url, version) → (system_id, name, version)` resolver cache. Mirrors
/// SQLite's `cs_resolved_meta_cache` (backends/sqlite/code_system.rs:1686+).
/// Populated on the `date.is_none()` fast path; bypassed when a point-in-time
/// `date` filter is active.
pub type ResolvedMetaCache =
    Arc<RwLock<HashMap<(String, Option<String>), (String, String, Option<String>)>>>;

/// Most entries of each response memo. Sized to hold all the keys of the
/// benchmark's lookup, validation and subsumption pools at once (~10K).
const RESPONSE_CACHE_MAX: usize = 16384;

/// Count the resources in `table` matching `query`, ignoring `_count` and
/// `_offset`, so a searchset Bundle can report the full match count.
///
/// Uses the same predicates as the search paths: exact `url`/`version`/
/// `status` in SQL and, when present, FHIR string matching of `name`/`title`
/// over the metadata rows.
async fn count_resources<C>(
    client: &C,
    table: &str,
    query: &ResourceSearchQuery,
) -> Result<u64, HtsError>
where
    C: GenericClient + Sync,
{
    let search = ResourceStringSearch::new(query);
    let filter = "WHERE ($1::text IS NULL OR url = $1)
           AND ($2::text IS NULL OR version = $2)
           AND ($3::text IS NULL OR status = $3)";
    let params: [&(dyn tokio_postgres::types::ToSql + Sync); 3] =
        [&query.url, &query.version, &query.status];

    if search.is_empty() {
        let count: i64 = client
            .query_one(&format!("SELECT COUNT(*) FROM {table} {filter}"), &params)
            .await
            .map_err(|error| HtsError::StorageError(error_chain(&error)))?
            .get(0);
        return Ok(count.max(0) as u64);
    }

    let rows = client
        .query(
            &format!("SELECT name, title FROM {table} {filter}"),
            &params,
        )
        .await
        .map_err(|error| HtsError::StorageError(error_chain(&error)))?;
    Ok(rows
        .iter()
        .filter(|row| search.matches(row.get::<_, Option<&str>>(0), row.get::<_, Option<&str>>(1)))
        .count() as u64)
}

impl PostgresTerminologyBackend {
    /// The cache of the refused-resource index ([`crate::modifiers`]), for
    /// reading its statement counters.
    pub fn refused_index_cache(&self) -> Arc<crate::modifiers::RefusedIndexCache> {
        self.refused_index.clone()
    }

    /// Pooled wrapper around [`count_resources`] for the per-type search traits.
    pub(super) async fn count_search_matches(
        &self,
        table: &str,
        query: ResourceSearchQuery,
    ) -> Result<u64, HtsError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;
        count_resources(&client, table, &query).await
    }
}

/// Search metadata using backend-neutral FHIR string matching, then hydrate
/// only the selected page. PostgreSQL search historically returns full
/// resources even for `_summary=true`, which this path preserves.
async fn search_resources(
    client: &mut deadpool_postgres::Object,
    table: &str,
    resource_type: &str,
    query: ResourceSearchQuery,
    search: ResourceStringSearch,
) -> Result<Vec<serde_json::Value>, HtsError> {
    // PostgreSQL's default READ COMMITTED level takes a fresh snapshot per
    // statement, so use REPEATABLE READ to keep metadata selection and JSON
    // hydration on one read snapshot without taking write locks.
    let transaction = client
        .build_transaction()
        .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
        .start()
        .await
        .map_err(|error| HtsError::StorageError(error_chain(&error)))?;
    let result =
        search_resources_in_transaction(&transaction, table, resource_type, query, search).await;
    match result {
        Ok(resources) => {
            transaction
                .commit()
                .await
                .map_err(|error| HtsError::StorageError(error_chain(&error)))?;
            Ok(resources)
        }
        Err(search_error) => match transaction.rollback().await {
            Ok(()) => Err(search_error),
            Err(rollback_error) => Err(HtsError::StorageError(format!(
                "{search_error}; failed to roll back search snapshot: {rollback_error}"
            ))),
        },
    }
}

async fn search_resources_in_transaction<C>(
    client: &C,
    table: &str,
    resource_type: &str,
    query: ResourceSearchQuery,
    search: ResourceStringSearch,
) -> Result<Vec<serde_json::Value>, HtsError>
where
    C: GenericClient + Sync,
{
    // Read large JSON bodies only after string filtering and pagination.
    let metadata_sql = format!(
        "SELECT id, url, version, name, title, status
         FROM {table}
         WHERE ($1::text IS NULL OR url = $1)
           AND ($2::text IS NULL OR version = $2)
           AND ($3::text IS NULL OR status = $3)
         ORDER BY created_at"
    );
    let rows = client
        .query(&metadata_sql, &[&query.url, &query.version, &query.status])
        .await
        .map_err(|error| HtsError::StorageError(error_chain(&error)))?
        .into_iter()
        .map(|row| ResourceSearchRow {
            id: row.get(0),
            #[cfg(feature = "sqlite")]
            public_id: None,
            url: row.get(1),
            version: row.get(2),
            name: row.get(3),
            title: row.get(4),
            status: row.get(5),
        })
        .collect::<Vec<_>>();
    let selected = filter_rows(rows, &query, &search);

    let stored_resources = if selected.is_empty() {
        HashMap::new()
    } else {
        let ids = selected
            .iter()
            .map(|row| row.id.clone())
            .collect::<Vec<_>>();
        let resource_sql = format!("SELECT id, resource_json FROM {table} WHERE id = ANY($1)");
        client
            .query(&resource_sql, &[&ids])
            .await
            .map_err(|error| HtsError::StorageError(error_chain(&error)))?
            .into_iter()
            .map(|row| {
                (
                    row.get::<_, String>(0),
                    row.get::<_, Option<serde_json::Value>>(1),
                )
            })
            .collect::<HashMap<_, _>>()
    };

    let mut results = Vec::with_capacity(selected.len());
    for row in selected {
        let mut resource = stored_resources
            .get(&row.id)
            .cloned()
            .flatten()
            .unwrap_or_else(|| {
                code_system::build_synthetic_resource(
                    resource_type,
                    &row.id,
                    &row.url,
                    row.version.as_deref(),
                    row.name.as_deref(),
                    row.title.as_deref(),
                    &row.status,
                )
            });
        // CodeSystem and ValueSet JSON already contains the assigned public ID.
        // ConceptMap continues to use its unchanged table identity.
        if table == "concept_maps"
            && let Some(object) = resource.as_object_mut()
        {
            object.insert("id".to_owned(), serde_json::Value::String(row.id));
        }
        results.push(resource);
    }
    Ok(results)
}

/// PostgreSQL-backed terminology service backend.
///
/// Wraps a `deadpool-postgres` connection pool. The schema is applied
/// automatically at construction time via [`schema::apply`].
///
/// All [`TerminologyBackend`] operations are implemented on this type,
/// enabling it to be placed directly in [`AppState`].
///
/// [`TerminologyBackend`]: crate::traits::TerminologyBackend
/// [`AppState`]: crate::state::AppState
#[derive(Clone)]
pub struct PostgresTerminologyBackend {
    pub(super) pool: Pool,
    /// Most rows one evaluation of a ValueSet `compose` may read.
    pub(super) max_compose_rows: usize,
    /// Advanced by every `invalidate_caches`. Part of the key under which a
    /// request keeps the expansion of a stored value set, so that a write made
    /// meanwhile is seen.
    pub(super) store_generation: Arc<AtomicU64>,
    /// How many [`MaintenanceGuard`]s are alive. While any is, imports and
    /// closure rebuilds run without the statement timeout.
    maintenance: Arc<AtomicUsize>,
    /// Bounds how many pooled connections uncached ValueSet expansions hold.
    pub(super) expansion_slots: RequestSlots,
    /// Bounds how many text filters over large expansions run at once.
    pub(super) filter_slots: RequestSlots,
    /// Least number of concepts one expansion may load; see
    /// [`Self::with_expansion_load_limit`].
    pub(super) expansion_load_limit: usize,
    /// Most `concept_closure` rows an import may give a code system; see
    /// [`Self::with_max_closure_rows`].
    max_closure_rows: usize,
    /// Process-local inline-compose expansion cache. Hot path for repeated
    /// POST $expand requests with identical compose bodies — k6 EX02/04/05/06
    /// pool entries hit the same compose hundreds of times during a 30s run.
    pub(super) inline_compose_cache: ExpansionCache,
    /// `$lookup` response memo — LK01-04 hit the same `(system, code,
    /// version, lang)` tuples per pool entry across 50 VUs.
    pub(super) lookup_response_cache: ResponseCache<LookupResponse>,
    /// `resolve_code_system` memo, keyed by `(url, version)`. Drives LK*,
    /// VC*, and SS01 — every CS-touching op begins by resolving the URL to
    /// an internal `(system_id, name, version)` triple.
    pub(super) cs_resolved_meta_cache: ResolvedMetaCache,
    /// `code_systems.id` → `CodeSystem.hierarchyMeaning`, which `$subsumes`
    /// asks for on every request it has no remembered answer for.
    pub(super) cs_hierarchy_meaning_cache: Arc<RwLock<HashMap<String, Option<String>>>>,
    /// `$subsumes` response memo — SS01 hot path was at 17% of SQLite
    /// after iter 2 because find_concept + check_ancestor (recursive CTE)
    /// ran on every request.
    pub(super) subsumes_response_cache: ResponseCache<SubsumesResponse>,
    /// `$translate` response memo — CM01/CM02 hot paths repeat the same
    /// (system, code, target) tuples across pool entries.
    pub(super) translate_response_cache: ResponseCache<TranslateResponse>,
    /// The stored resources operations refuse to use (unknown modifier
    /// extensions or implicit rules), read from the `use_refusal` columns.
    /// See [`crate::modifiers`].
    pub(super) refused_index: Arc<crate::modifiers::RefusedIndexCache>,
    /// The stored global CodeSystem supplements
    /// (`CodeSystemOperations::global_supplements`), asked for on every
    /// `$lookup`, `$expand` and `$validate-code`.
    pub(super) global_supplements_cache: Arc<RwLock<Option<crate::traits::GlobalSupplements>>>,
    /// The stored CodeSystem supplements that declare properties: the ones
    /// whose values a compose filter may have to read. See
    /// [`crate::backends::supplement_filters`].
    pub(super) property_supplements_cache:
        Arc<RwLock<Option<crate::backends::supplement_filters::SharedPropertySupplements>>>,
    /// The reserved code spaces of the stored code systems
    /// (`CodeSystemOperations::reserved_code_spaces`), per version.
    pub(super) reserved_code_spaces_cache:
        Arc<crate::backends::reserved_code_spaces::ReservedCodeSpaceCache>,
    /// Which stored code systems are not case sensitive, see
    /// [`code_case::CaseFlags`]. Cleared by `invalidate_caches`.
    pub(super) code_case_flags: Arc<code_case::CaseFlags>,
}

impl PostgresTerminologyBackend {
    /// Connect to PostgreSQL at `database_url` and apply the HTS schema.
    ///
    /// # Errors
    ///
    /// Returns [`HtsError::StorageError`] if the pool cannot be created or the
    /// schema migration fails.
    pub async fn new(database_url: &str) -> Result<Self, HtsError> {
        let (pool, target, tls_settings) = build_pool(database_url)?;

        {
            // Startup work is not a request: it may wait for another instance's
            // migration, or build an index over a large table.
            let mut client = MaintenanceConnection::unbounded(pool.get().await.map_err(|e| {
                HtsError::StorageError(format!(
                    "Failed to acquire PG connection: {}",
                    tls_settings.explain_connection_error(error_chain(&e))
                ))
            })?)
            .await?;

            // Say once whether the link is encrypted, read from the server (#2746).
            tls::log_connection_security(&client, "hts", &target, &tls_settings).await;

            schema::apply(&client).await.map_err(|e| {
                HtsError::StorageError(format!("Failed to apply HTS schema: {}", error_chain(&e)))
            })?;

            resource_identity::migrate(&mut client).await?;
            use_refusal::migrate(&client).await?;
            schema::ensure_code_case_index(&client).await.map_err(|e| {
                HtsError::StorageError(format!(
                    "Failed to create the code case index: {}",
                    error_chain(&e)
                ))
            })?;
            translate_store::migrate(&mut client).await?;

            // Backfill `concept_closure` for any system that has hierarchy edges
            // but no closure rows yet. Idempotent and per-system, so existing
            // closures aren't rebuilt. For a fresh CI database, this is a no-op
            // because `hts import` already triggered the build via
            // `migrate_concept_closure_pg` at the end of the import phase.
            // First the edges stored code systems state in properties an
            // earlier release did not read: the closure backfill then
            // rebuilds the closures of the code systems that gain one.
            schema::migrate_property_hierarchy_pg(&mut client)
                .await
                .map_err(|e| {
                    HtsError::StorageError(format!(
                        "Failed to apply property hierarchy migration: {}",
                        error_chain(&e)
                    ))
                })?;
            schema::migrate_concept_closure_pg(&mut client)
                .await
                .map_err(|e| {
                    HtsError::StorageError(format!(
                        "Failed to build concept_closure: {}",
                        error_chain(&e)
                    ))
                })?;
            client.release().await;
        }

        info!(
            database_url = %redact_database_url(database_url, "postgres"),
            "PostgreSQL terminology backend initialized"
        );

        Ok(Self {
            pool,
            max_compose_rows: crate::config::DEFAULT_MAX_COMPOSE_ROWS,
            store_generation: Arc::default(),
            maintenance: Arc::new(AtomicUsize::new(0)),
            expansion_slots: RequestSlots::new(
                EXPANSION_SLOTS,
                SLOT_WAIT,
                "Too many ValueSet expansions are being computed; retry shortly",
            ),
            filter_slots: RequestSlots::new(FILTER_SLOTS, SLOT_WAIT, FILTERS_BUSY),
            expansion_load_limit: crate::backends::expansion_budget::MAX_EXPANSION_WORK,
            max_closure_rows: MAX_CLOSURE_ROWS,
            inline_compose_cache: ExpansionCache::new(),
            lookup_response_cache: response_cache(RESPONSE_CACHE_MAX),
            cs_resolved_meta_cache: Arc::new(RwLock::new(HashMap::new())),
            cs_hierarchy_meaning_cache: Arc::new(RwLock::new(HashMap::new())),
            subsumes_response_cache: response_cache(RESPONSE_CACHE_MAX),
            translate_response_cache: response_cache(RESPONSE_CACHE_MAX),
            refused_index: Arc::default(),
            global_supplements_cache: Arc::new(RwLock::new(None)),
            property_supplements_cache: Arc::new(RwLock::new(None)),
            reserved_code_spaces_cache: Arc::default(),
            code_case_flags: Arc::default(),
        })
    }

    /// Sets how many rows one evaluation of a ValueSet `compose` may read
    /// (`HTS_MAX_COMPOSE_ROWS`). The default is
    /// [`DEFAULT_MAX_COMPOSE_ROWS`](crate::config::DEFAULT_MAX_COMPOSE_ROWS).
    pub fn with_max_compose_rows(mut self, rows: usize) -> Self {
        self.max_compose_rows = rows;
        self
    }

    /// Borrow the underlying `deadpool-postgres` connection pool.
    pub fn pool(&self) -> &Pool {
        &self.pool
    }

    /// Whether every resource in `refused` is still held by a REST resource,
    /// so that importing its file again would leave the same resources out.
    pub async fn import_refusals_stand(
        &self,
        refused: &[crate::import::RefusedResource],
    ) -> Result<bool, HtsError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|error| HtsError::StorageError(error_chain(&error)))?;
        let has_resources: bool = client
            .query_one("SELECT to_regclass('resources') IS NOT NULL", &[])
            .await
            .map_err(|error| HtsError::StorageError(error_chain(&error)))?
            .get(0);
        if !has_resources {
            return Ok(refused.is_empty());
        }
        for resource in refused {
            let Some(kind) = crate::backends::resource_identity::ResourceKind::from_resource_type(
                &resource.resource_type,
            ) else {
                return Ok(false);
            };
            if !resource_identity::import_owner_refuses(
                &client,
                kind,
                &resource.id,
                &resource.url,
                resource.version.as_deref(),
            )
            .await?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Replaces the slots uncached ValueSet expansions run in: `slots` of
    /// them at once, each waiting up to `wait` for one before it is refused
    /// with [`HtsError::Busy`]. The default is a quarter of the pool and 5 s.
    pub fn with_expansion_slots(mut self, slots: usize, wait: Duration) -> Self {
        self.expansion_slots = self.expansion_slots.resized(slots, wait);
        self
    }

    /// Replaces the slots text filters over large expansions run in: `slots`
    /// of them at once, each waiting up to `wait` for one before it is refused
    /// with [`HtsError::Busy`]. The default is 8 and 5 s.
    pub fn with_filter_slots(mut self, slots: usize, wait: Duration) -> Self {
        self.filter_slots = self.filter_slots.resized(slots, wait);
        self
    }

    /// Replaces how many concepts one ValueSet expansion may load while it is
    /// computed, over all its includes, excludes and referenced ValueSets,
    /// before it is refused as too costly. A server configured for larger
    /// expansions allows 100 times their size instead, whatever limit a
    /// request asks for. The default is 3,000,000.
    pub fn with_expansion_load_limit(mut self, concepts: usize) -> Self {
        self.expansion_load_limit = concepts;
        self
    }

    /// Replaces how many bytes of computed ValueSet expansions are kept in
    /// memory. One expansion may take half of them. The default is 1 GiB.
    pub fn with_expansion_cache_bytes(mut self, bytes: usize) -> Self {
        self.inline_compose_cache = ExpansionCache::with_budget(bytes);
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

    /// Report the CodeSystem, ValueSet and ConceptMap rows that still have no
    /// `authority_rank` (see [`crate::backends::UnrankedContent`]).
    pub async fn unranked_content(&self) -> Result<crate::backends::UnrankedContent, HtsError> {
        use crate::backends::{UNRANKED_COUNTS_SQL, UNRANKED_SAMPLE_SQL, UnrankedContent};

        let client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;
        let counts = client
            .query_one(UNRANKED_COUNTS_SQL, &[])
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
        let mut unranked = UnrankedContent {
            code_systems: counts.get(0),
            value_sets: counts.get(1),
            concept_maps: counts.get(2),
            sample_urls: Vec::new(),
        };
        if !unranked.is_empty() {
            let rows = client
                .query(UNRANKED_SAMPLE_SQL, &[])
                .await
                .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
            unranked.sample_urls = rows.iter().map(|row| row.get(0)).collect();
        }
        Ok(unranked)
    }

    /// Lifts the statement timeout from imports and closure rebuilds for as
    /// long as the returned guard lives.
    ///
    /// For work that no HTTP request is waiting on: the bootstrap import
    /// before the server starts listening, and the `hts import` CLI. Such an
    /// import may wait on another import's lock or replace a large code
    /// system, and nothing is gained by stopping it after 30 s. Imports sent
    /// over HTTP are not maintenance and keep the timeout.
    pub fn begin_maintenance(&self) -> MaintenanceGuard {
        self.maintenance.fetch_add(1, Ordering::SeqCst);
        MaintenanceGuard(Arc::clone(&self.maintenance))
    }

    /// A connection for an import or closure rebuild: without the statement
    /// timeout during maintenance, an ordinary pooled connection otherwise.
    async fn import_connection(&self) -> Result<MaintenanceConnection, HtsError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;
        if self.maintenance.load(Ordering::SeqCst) > 0 {
            MaintenanceConnection::unbounded(client).await
        } else {
            Ok(MaintenanceConnection::bounded(client))
        }
    }
}

/// Keeps imports and closure rebuilds free of the statement timeout; see
/// [`PostgresTerminologyBackend::begin_maintenance`].
#[must_use = "maintenance ends when the guard is dropped"]
pub struct MaintenanceGuard(Arc<AtomicUsize>);

impl Drop for MaintenanceGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A pooled connection that may have had its statement timeout lifted.
///
/// The timeout is a session setting, so a lifted connection must not go back
/// to the pool as it is: a later request would run on it unbounded.
/// [`release`](Self::release) restores the timeout first. A connection dropped
/// without it (an early return, a cancelled future) is closed instead.
struct MaintenanceConnection {
    client: Option<deadpool_postgres::Object>,
    lifted: bool,
}

impl MaintenanceConnection {
    /// The connection as the pool gave it, statement timeout in place.
    fn bounded(client: deadpool_postgres::Object) -> Self {
        Self {
            client: Some(client),
            lifted: false,
        }
    }

    /// The connection with its statement timeout lifted.
    async fn unbounded(client: deadpool_postgres::Object) -> Result<Self, HtsError> {
        // Marked lifted before the SET, so a SET that is cancelled part-way
        // also ends with the connection closed.
        let this = Self {
            client: Some(client),
            lifted: true,
        };
        this.batch_execute("SET statement_timeout = 0")
            .await
            .map_err(|e| {
                HtsError::StorageError(format!(
                    "Failed to lift the statement timeout: {}",
                    error_chain(&e)
                ))
            })?;
        Ok(this)
    }

    /// Returns the connection to the pool, with the session's statement
    /// timeout back at what the pool's connection options set.
    async fn release(mut self) {
        let Some(client) = self.client.take() else {
            return;
        };
        if self.lifted
            && client
                .batch_execute("RESET statement_timeout")
                .await
                .is_err()
        {
            drop(deadpool_postgres::Object::take(client));
        }
    }
}

impl std::ops::Deref for MaintenanceConnection {
    type Target = deadpool_postgres::Object;

    fn deref(&self) -> &Self::Target {
        self.client.as_ref().expect("connection already released")
    }
}

impl std::ops::DerefMut for MaintenanceConnection {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.client.as_mut().expect("connection already released")
    }
}

impl Drop for MaintenanceConnection {
    fn drop(&mut self) {
        if let Some(client) = self.client.take()
            && self.lifted
        {
            drop(deadpool_postgres::Object::take(client));
        }
    }
}

impl TerminologyCaches for PostgresTerminologyBackend {
    /// Drop every per-instance response cache plus the two process-global
    /// closure memos, so stale `$lookup` / `$translate` / `resolve_code_system`
    /// answers cannot shadow content that has just changed.
    ///
    /// Invoked after a successful `import_bundle` / `import_parsed`, from
    /// `delete_normalized`, and — since issue #304 — from the generic CRUD
    /// write seam. The CRUD create/update path reaches this twice (once through
    /// the importer, once through the seam); the method is idempotent, and a
    /// second clear of already-empty maps is not worth branching to avoid.
    ///
    /// # Totality is enforced by the compiler
    ///
    /// The destructuring below names every field with no `..` rest pattern, so
    /// adding a sixth cache to [`PostgresTerminologyBackend`] fails to compile
    /// (E0027) until the author names it here. This mirrors the SQLite backend,
    /// where the same shape closes a real six-of-sixteen eviction gap.
    fn invalidate_caches(&self) {
        // Exhaustive by construction: no `..`. See the doc comment above.
        let Self {
            // Not a cache: the connection pool itself.
            pool: _,
            // Not a cache: a configured limit.
            max_compose_rows: _,
            // Not a cache: advanced below.
            store_generation,
            // Not a cache: the slots uncached expansions run in.
            expansion_slots: _,
            // Not a cache: a limit.
            filter_slots: _,
            // Not a cache: a limit.
            expansion_load_limit: _,
            // Not a cache: a limit.
            max_closure_rows: _,
            // Not a cache: the count of live maintenance guards.
            maintenance: _,
            inline_compose_cache,
            lookup_response_cache,
            cs_resolved_meta_cache,
            cs_hierarchy_meaning_cache,
            subsumes_response_cache,
            translate_response_cache,
            refused_index,
            global_supplements_cache,
            property_supplements_cache,
            reserved_code_spaces_cache,
            code_case_flags,
        } = self;
        store_generation.fetch_add(1, Ordering::SeqCst);
        refused_index.clear();
        code_case_flags.clear();

        if let Ok(mut guard) = global_supplements_cache.write() {
            *guard = None;
        }
        if let Ok(mut guard) = property_supplements_cache.write() {
            *guard = None;
        }
        reserved_code_spaces_cache.clear();

        // Clear one `RwLock`-guarded map, ignoring a poisoned lock: a poisoned
        // cache is already unusable, and failing a write because some unrelated
        // reader panicked would be worse than leaving it be.
        macro_rules! clear {
            ($($cache:expr),* $(,)?) => {
                $(if let Ok(mut guard) = $cache.write() { guard.clear(); })*
            };
        }

        inline_compose_cache.clear();
        clear!(
            lookup_response_cache,
            cs_resolved_meta_cache,
            cs_hierarchy_meaning_cache,
            subsumes_response_cache,
            translate_response_cache,
            // Iter 7k+: process-global closure COUNT(*) memo (see
            // backends/postgres/value_set.rs::CLOSURE_COUNT_CACHE).
            self::value_set::closure_count_cache(),
            // Iter 7n: process-global `?fhir_vs=isa/X` per-root prefix cache.
            self::value_set::root_prefix_cache(),
        );
    }
}

/// Render an error together with its full `source()` chain.
///
/// `tokio_postgres::Error`'s `Display` impl only prints the error *kind* —
/// for a server-side failure that is the bare string `"db error"`. The actual
/// SQLSTATE and `ERROR: …` message live in `source()`, so formatting such an
/// error with `{e}` discards the one piece of information needed to diagnose
/// it. Walking the chain preserves messages like
/// `db error: ERROR: could not resize shared memory segment …`.
pub(super) fn error_chain(e: &dyn std::error::Error) -> String {
    let mut out = e.to_string();
    let mut src = e.source();
    while let Some(s) = src {
        out.push_str(": ");
        out.push_str(&s.to_string());
        src = s.source();
    }
    out
}

/// How long one terminology statement may run, the same as the HTTP request
/// timeout. Dropping a request does not cancel its statement, so without
/// this the statement would keep its pooled connection after the 408.
pub(crate) const STATEMENT_TIMEOUT_MS: u64 = 30_000;

/// The connection `options` for the pool: the URL's own, plus
/// `statement_timeout` unless they set one already. Setting `options` on the
/// pool replaces the URL's, so they are carried over.
fn with_statement_timeout(url_options: Option<&str>) -> Option<String> {
    let url_options = url_options.unwrap_or("").trim();
    if url_options.contains("statement_timeout") {
        return Some(url_options.to_string());
    }
    let timeout = format!("-c statement_timeout={STATEMENT_TIMEOUT_MS}");
    Some(if url_options.is_empty() {
        timeout
    } else {
        format!("{url_options} {timeout}")
    })
}

#[cfg(test)]
mod statement_timeout_tests {
    use super::*;

    #[test]
    fn the_pool_adds_a_statement_timeout_and_keeps_the_urls_options() {
        assert_eq!(
            with_statement_timeout(None).as_deref(),
            Some("-c statement_timeout=30000")
        );
        assert_eq!(
            with_statement_timeout(Some("-c search_path=hts")).as_deref(),
            Some("-c search_path=hts -c statement_timeout=30000")
        );
        assert_eq!(
            with_statement_timeout(Some("-c statement_timeout=5000")).as_deref(),
            Some("-c statement_timeout=5000")
        );
    }
}

/// How many connections the pool holds.
const POOL_SIZE: usize = 32;

/// How many uncached ValueSet expansions may hold a pooled connection at once.
///
/// An expansion that is not served from a cache can scan a whole code system
/// for as long as the statement timeout allows, and a statement can outlive
/// the request that started it by up to that timeout again. A quarter of the
/// pool keeps at least half of it free for every other request even then.
pub(crate) const EXPANSION_SLOTS: usize = POOL_SIZE / 4;

const _: () = assert!(EXPANSION_SLOTS >= 1 && EXPANSION_SLOTS * 2 <= POOL_SIZE);

/// How many text filters over large expansions run at once, each on a blocking
/// thread. They need a processor and no connection, so they have slots of their
/// own: a filter over a cached set does not wait for slow expansions.
///
/// Wait for one of these with no [`EXPANSION_SLOTS`] slot in hand, or waiting
/// filters would keep other expansions out.
const FILTER_SLOTS: usize = 8;

/// What a text filter that finds no slot in time is refused with.
const FILTERS_BUSY: &str =
    "Too many text filters over large ValueSet expansions are running; retry shortly";
/// Builds the pool, with the TLS connector the URL's `sslmode`, `sslrootcert`,
/// `sslcert` and `sslkey` ask for (#2746), its `channel_binding` and its other
/// TLS parameters (see [`tls`]). They are read here and taken off the URL,
/// since the driver knows neither the verify modes nor the certificate
/// parameters. Returns the pool, the `host:port` it connects to (for the
/// startup log) and the TLS settings.
fn build_pool(database_url: &str) -> Result<(Pool, String, PostgresTlsSettings), HtsError> {
    let config_error = |message: String| {
        HtsError::StorageError(format!("Invalid PostgreSQL configuration: {message}"))
    };
    let (url, params) =
        tls::split_tls_params(database_url, "HTS_DATABASE_URL").map_err(config_error)?;
    let pg_config: tokio_postgres::Config = url
        .parse()
        .map_err(|e| config_error(format!("HTS_DATABASE_URL: {}", error_chain(&e))))?;
    // A `key=value` string keeps its `sslmode` (disable / prefer / require)
    // with the driver; read it back so the connector and the log agree.
    let mode = params.mode.unwrap_or(match pg_config.get_ssl_mode() {
        tokio_postgres::config::SslMode::Disable => PostgresSslMode::Disable,
        tokio_postgres::config::SslMode::Require => PostgresSslMode::Require,
        _ => PostgresSslMode::Prefer,
    });
    let channel_binding = params
        .channel_binding
        .unwrap_or(match pg_config.get_channel_binding() {
            tokio_postgres::config::ChannelBinding::Disable => PostgresChannelBinding::Disable,
            tokio_postgres::config::ChannelBinding::Require => PostgresChannelBinding::Require,
            _ => PostgresChannelBinding::Prefer,
        });
    let negotiation = params
        .negotiation
        .unwrap_or(match pg_config.get_ssl_negotiation() {
            tokio_postgres::config::SslNegotiation::Direct => PostgresSslNegotiation::Direct,
            _ => PostgresSslNegotiation::Postgres,
        });
    let tls_settings = PostgresTlsSettings {
        mode,
        root_cert: params.root_cert,
        cert: params.cert,
        key: params.key,
        channel_binding,
        crl: params.crl,
        negotiation,
        min_protocol_version: params.min_protocol_version,
        max_protocol_version: params.max_protocol_version,
    };
    let host = match pg_config.get_hosts().first() {
        Some(tokio_postgres::config::Host::Tcp(host)) => host.clone(),
        #[cfg(unix)]
        Some(tokio_postgres::config::Host::Unix(path)) => path.display().to_string(),
        None => "localhost".to_string(),
    };
    let port = pg_config.get_ports().first().copied().unwrap_or(5432);
    let target = format!("{host}:{port}");
    let connector = tls_settings.connector().map_err(|message| {
        config_error(format!(
            "TLS for {target} (sslmode={}): {message}",
            mode.as_str()
        ))
    })?;

    let mut cfg = Config::new();
    cfg.url = Some(url);
    cfg.ssl_mode = Some(mode.driver_mode());
    cfg.options = with_statement_timeout(pg_config.get_options());
    // 32 connections, well under PG's `max_connections=100`. Warm requests
    // bypass the pool entirely (see the closure-page / inline-compose
    // warm-hit fast paths in value_set.rs); cold expansions share
    // `EXPANSION_SLOTS` of them.
    cfg.pool = Some(deadpool_postgres::PoolConfig::new(POOL_SIZE));
    let pool = tls_settings
        .pool_builder(&cfg, connector)
        .map_err(|e| {
            HtsError::StorageError(format!("Failed to create PG pool: {}", error_chain(&e)))
        })?
        .runtime(Runtime::Tokio1)
        .build()
        .map_err(|e| {
            HtsError::StorageError(format!("Failed to create PG pool: {}", error_chain(&e)))
        })?;
    Ok((pool, target, tls_settings))
}

#[cfg(test)]
mod url_tls_tests {
    use super::*;

    fn settings(url: &str) -> Result<PostgresTlsSettings, String> {
        build_pool(url)
            .map(|(_, _, settings)| settings)
            .map_err(|e| e.to_string())
    }

    #[test]
    fn channel_binding_is_read_from_the_url_and_defaults_to_prefer() {
        let default = settings("postgres://u:p@db/hts?sslmode=require").unwrap();
        assert_eq!(default.channel_binding, PostgresChannelBinding::Prefer);

        let require =
            settings("postgres://u:p@db/hts?sslmode=require&channel_binding=require").unwrap();
        assert_eq!(require.mode, PostgresSslMode::Require);
        assert_eq!(require.channel_binding, PostgresChannelBinding::Require);

        let disable = settings("postgresql://u:p@db/hts?channel_binding=disable").unwrap();
        assert_eq!(disable.channel_binding, PostgresChannelBinding::Disable);

        let dsn =
            settings("host=db user=u dbname=hts sslmode=require channel_binding=require").unwrap();
        assert_eq!(dsn.channel_binding, PostgresChannelBinding::Require);
    }

    #[test]
    fn an_unknown_channel_binding_is_refused() {
        let err = settings("postgres://u:p@db/hts?channel_binding=required").unwrap_err();
        assert!(
            err.contains("HTS_DATABASE_URL: channel_binding \"required\""),
            "{err}"
        );
        assert!(err.contains("disable, prefer, require"), "{err}");
    }

    #[test]
    fn channel_binding_require_is_refused_with_sslmode_disable() {
        let err =
            settings("postgres://u:p@db/hts?sslmode=disable&channel_binding=require").unwrap_err();
        assert!(err.contains("channel_binding=require needs TLS"), "{err}");
        assert!(err.contains("sslmode=disable"), "{err}");
    }

    #[test]
    fn ssl_negotiation_is_read_from_both_forms_and_needs_tls() {
        let default = settings("postgres://u:p@db/hts?sslmode=require").unwrap();
        assert_eq!(default.negotiation, PostgresSslNegotiation::Postgres);
        for url in [
            "postgres://u:p@db/hts?sslmode=require&sslnegotiation=direct",
            "host=db user=u dbname=hts sslmode=require sslnegotiation=direct",
        ] {
            let direct = settings(url).unwrap();
            assert_eq!(direct.negotiation, PostgresSslNegotiation::Direct, "{url}");
        }
        let err = settings("postgres://u:p@db/hts?sslnegotiation=direct").unwrap_err();
        assert!(err.contains("sslnegotiation=direct needs"), "{err}");
    }

    #[test]
    fn protocol_versions_are_read_from_the_url() {
        let bounded = settings(
            "postgres://u:p@db/hts?sslmode=require&ssl_min_protocol_version=TLSv1.3\
             &ssl_max_protocol_version=TLSv1.3",
        )
        .unwrap();
        let tls13 = Some(tls::PostgresTlsVersion::Tls13);
        assert_eq!(bounded.min_protocol_version, tls13);
        assert_eq!(bounded.max_protocol_version, tls13);
    }

    #[test]
    fn unsupported_and_unusable_ssl_parameters_are_refused() {
        let err = settings("postgres://u:p@db/hts?sslpassword=s3cret").unwrap_err();
        assert!(
            err.contains("HTS_DATABASE_URL: sslpassword is not supported"),
            "{err}"
        );
        assert!(!err.contains("s3cret"), "{err}");
        let err = settings("postgres://u:p@db/hts?sslcompression=1").unwrap_err();
        assert!(
            err.contains("HTS_DATABASE_URL: TLS parameter \"sslcompression\""),
            "{err}"
        );
        let err = settings("postgres://u:p@db/hts?sslmode=require&sslcrl=/crl.pem").unwrap_err();
        assert!(err.contains("sslcrl is set, but sslmode=require"), "{err}");
    }
}

// ── TerminologyMetadata ────────────────────────────────────────────────────────

impl TerminologyMetadata for PostgresTerminologyBackend {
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
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async {
                let client = self
                    .pool
                    .get()
                    .await
                    .map_err(|error| HtsError::StorageError(error_chain(&error)))?;
                let row = client
                    .query_opt(
                        &format!(
                            "SELECT url, version, resource_json->>'language' FROM {} WHERE {} = $1",
                            kind.table(),
                            kind.postgres_identity_expression()
                        ),
                        &[&id],
                    )
                    .await
                    .map_err(|error| HtsError::StorageError(error_chain(&error)))?;
                Ok(row.map(|row| crate::types::ResourceIdentity {
                    id: id.to_owned(),
                    url: row.get(0),
                    version: row.get(1),
                    language: row.get(2),
                }))
            })
        })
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
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async {
                let client = self
                    .pool
                    .get()
                    .await
                    .map_err(|error| HtsError::StorageError(error_chain(&error)))?;
                resource_identity::read(&client, kind, id).await
            })
        })
    }

    fn backend_name(&self) -> &'static str {
        "postgres"
    }

    fn supported_systems(&self) -> Vec<String> {
        let pool = self.pool.clone();
        // Use block_in_place so we can safely block_on within a multi-threaded
        // tokio runtime (avoids "cannot start a runtime from within a runtime").
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async move {
                let client = match pool.get().await {
                    Ok(c) => c,
                    Err(_) => return vec![],
                };
                match client
                    .query("SELECT url FROM code_systems ORDER BY url", &[])
                    .await
                {
                    Ok(rows) => rows.into_iter().map(|r| r.get::<_, String>(0)).collect(),
                    Err(_) => vec![],
                }
            })
        })
    }

    fn supports_subsumption(&self) -> bool {
        true
    }

    fn resource_url_by_id(&self, resource_type: &str, id: &str) -> Option<String> {
        let kind =
            crate::backends::resource_identity::ResourceKind::from_resource_type(resource_type)?;
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async {
                let client = self.pool.get().await.ok()?;
                resource_identity::url(&client, kind, id)
                    .await
                    .ok()
                    .flatten()
            })
        })
    }
}

// ── BundleImportBackend ────────────────────────────────────────────────────────

#[async_trait]
impl BundleImportBackend for PostgresTerminologyBackend {
    fn max_closure_rows(&self) -> usize {
        self.max_closure_rows
    }

    /// Parse a FHIR Bundle via the shared [`bundle_parser`] and write all
    /// contained resources into the PostgreSQL normalized tables.
    async fn import_bundle(
        &self,
        ctx: &TenantContext,
        data: &[u8],
    ) -> Result<ImportStats, HtsError> {
        let parsed = bundle_parser::parse_bundle(data)?;
        self.import_parsed(ctx, parsed).await
    }

    /// For SNOMED CT (~20M closure pairs) this takes ~30–60 s.
    async fn rebuild_closures(&self) -> Result<ClosureRebuild, HtsError> {
        let mut client = self.import_connection().await?;
        let outcome = schema::migrate_concept_closure_within(&mut client, self.max_closure_rows)
            .await
            .map_err(|e| {
                HtsError::StorageError(format!("concept_closure migration: {}", error_chain(&e)))
            })?;
        client.release().await;
        // An answer from the closure-less state, or one that must now be
        // refused, may be sitting in the caches.
        if outcome.changed_answers() {
            self.invalidate_caches();
        }
        Ok(outcome)
    }

    /// Write an already-parsed bundle, skipping the JSON parse step.
    async fn import_parsed(
        &self,
        _ctx: &TenantContext,
        parsed: bundle_parser::ParsedBundle,
    ) -> Result<ImportStats, HtsError> {
        let mut client = self.import_connection().await?;

        // Before the transaction: decide which CodeSystems get their closure
        // rebuilt once the bundle commits. `write_code_system` deletes a
        // system's closure on every write, so a system left out of this list
        // answers `$subsumes` / `is-a` from an empty closure until the next
        // `migrate_concept_closure_pg` (issue #2128).
        //
        // A plain import rebuilds every system it writes. A batch of a chunked
        // bulk load (`defer_closure`, e.g. SNOMED RF2 chunks) only rebuilds
        // systems that had no concepts before it: rebuilding per chunk is
        // O(n²), so the full closure is built once via the end-of-CLI /
        // post-bootstrap `rebuild_missing_closures` call. Mirrors the SQLite
        // import_parsed_sync pattern.
        // Probed with EXISTS rather than COUNT(*): the answer only
        // distinguishes empty from non-empty, and a COUNT over an
        // ever-growing concept set would make each batch of a chunked bulk
        // load scan all previously imported rows.
        //
        // The closure is measured before the bundle commits: a system whose
        // closure is refused would answer hierarchy requests wrongly, so the
        // bundle is refused with it and stores nothing.
        let mut systems_needing_closure: Vec<(String, Option<String>)> = Vec::new();
        for cs in &parsed.code_systems {
            if parsed.defer_closure {
                let row = client
                    .query_opt(
                        "SELECT EXISTS(
                             SELECT 1 FROM concepts c
                             JOIN code_systems s ON c.system_id = s.id
                             WHERE s.url = $1
                         )",
                        &[&cs.url],
                    )
                    .await
                    .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
                let has_concepts: bool = row.map(|r| r.get(0)).unwrap_or(false);
                if has_concepts {
                    continue;
                }
            }
            systems_needing_closure.push((cs.url.clone(), cs.version.clone()));
        }

        // Ownership reads after an advisory-lock wait must see its previous
        // holder's commit even when the server defaults to REPEATABLE READ.
        let tx = client
            .build_transaction()
            .isolation_level(tokio_postgres::IsolationLevel::ReadCommitted)
            .start()
            .await
            .map_err(|e| {
                HtsError::StorageError(format!("Begin transaction: {}", error_chain(&e)))
            })?;

        resource_identity::lock_import(&tx, &parsed).await?;
        let has_resources: bool = tx
            .query_one("SELECT to_regclass('resources') IS NOT NULL", &[])
            .await
            .map_err(|error| HtsError::StorageError(error_chain(&error)))?
            .get(0);
        let mut identities =
            resource_identity::ImportIdentities::load(&tx, &parsed, has_resources).await?;

        let mut stats = ImportStats::default();
        stats.errors.extend(parsed.parse_errors.iter().cloned());

        for cs in &parsed.code_systems {
            if has_resources {
                if let Err(error) = identities.check_import_owner(
                    crate::backends::resource_identity::ResourceKind::CodeSystem,
                    &cs.id,
                    &cs.url,
                    cs.version.as_deref(),
                ) {
                    stats.record_failure("CodeSystem", &cs.url, &error);
                    stats.count_owner_refusal(
                        &error,
                        "CodeSystem",
                        &cs.id,
                        &cs.url,
                        cs.version.as_deref(),
                    );
                    systems_needing_closure
                        .retain(|(url, version)| url != &cs.url || version != &cs.version);
                    continue;
                }
            }
            if let Err(e) = write_code_system(
                &tx,
                cs,
                &mut identities,
                &mut stats,
                parsed.fresh_load,
                parsed.defer_closure,
                false,
            )
            .await
            {
                stats.record_failure("CodeSystem", &cs.url, &e);
            } else if systems_needing_closure
                .iter()
                .any(|(url, version)| url == &cs.url && version == &cs.version)
                && let Some(sid) =
                    system_with_concepts(&*tx, &cs.url, cs.version.as_deref()).await?
            {
                schema::ensure_closure_within(&*tx, &sid, self.max_closure_rows)
                    .await
                    .map_err(|e| refusal_of(&cs.url, e))?;
            }
        }
        for vs in &parsed.value_sets {
            if has_resources {
                if let Err(error) = identities.check_import_owner(
                    crate::backends::resource_identity::ResourceKind::ValueSet,
                    &vs.id,
                    &vs.url,
                    vs.version.as_deref(),
                ) {
                    stats.record_failure("ValueSet", &vs.url, &error);
                    stats.count_owner_refusal(
                        &error,
                        "ValueSet",
                        &vs.id,
                        &vs.url,
                        vs.version.as_deref(),
                    );
                    continue;
                }
            }
            if let Err(e) = write_value_set(&tx, vs, &mut identities, &mut stats).await {
                stats.record_failure("ValueSet", &vs.url, &e);
            }
        }
        for cm in &parsed.concept_maps {
            if has_resources {
                if let Err(error) = identities.check_import_owner(
                    crate::backends::resource_identity::ResourceKind::ConceptMap,
                    &cm.id,
                    &cm.url,
                    cm.version.as_deref(),
                ) {
                    stats.record_failure("ConceptMap", &cm.url, &error);
                    stats.count_owner_refusal(
                        &error,
                        "ConceptMap",
                        &cm.id,
                        &cm.url,
                        cm.version.as_deref(),
                    );
                    continue;
                }
            }
            if let Err(e) = write_concept_map(&tx, cm, &mut stats).await {
                stats.record_failure("ConceptMap", &cm.url, &e);
            }
        }

        tx.commit().await.map_err(|e| {
            HtsError::StorageError(format!("Commit transaction: {}", error_chain(&e)))
        })?;

        // Rebuild the closure of exactly the (url, version) rows this bundle
        // wrote. A URL may map to several `code_systems` rows when versions
        // share a canonical (e.g. the hl7.terminology@7.0.1 SNOMED stub sharing
        // `http://snomed.info/sct` with an RF2 import), and re-importing the
        // small one must not rebuild the large one.
        for (url, version) in &systems_needing_closure {
            if let Some(sid) = system_with_concepts(&***client, url, version.as_deref()).await? {
                if let Err(e) = schema::build_concept_closure_pg(&mut client, &sid).await {
                    tracing::warn!(
                        system_id = %sid,
                        error = %error_chain(&e),
                        "Failed to build concept_closure after import"
                    );
                }
            }
        }

        client.release().await;

        // Invalidate per-instance response caches — they may now shadow
        // newly-imported codes.
        self.invalidate_caches();

        Ok(stats)
    }

    async fn code_system_has_concepts(
        &self,
        _ctx: &TenantContext,
        url: &str,
    ) -> Result<bool, HtsError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;
        let row = client
            .query_one(
                "SELECT EXISTS(
                     SELECT 1 FROM concepts c
                     JOIN code_systems s ON c.system_id = s.id
                     WHERE s.url = $1
                 )",
                &[&url],
            )
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
        Ok(row.get(0))
    }

    async fn code_system_version_has_concepts(
        &self,
        _ctx: &TenantContext,
        url: &str,
        version: &str,
    ) -> Result<bool, HtsError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;
        let row = client
            .query_one(
                "SELECT EXISTS(
                     SELECT 1 FROM concepts c
                     JOIN code_systems s ON c.system_id = s.id
                     WHERE s.url = $1 AND s.version = $2
                 )",
                &[&url, &version],
            )
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
        Ok(row.get(0))
    }

    async fn delete_normalized(
        &self,
        resource_type: &str,
        resource_url: &str,
    ) -> Result<(), HtsError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;

        match resource_type {
            "CodeSystem" => {
                // Invalidate any cached ValueSet expansions that include codes
                // from this system (not covered by FK cascade).
                invalidate_expansion_cache_for_system(&client, resource_url).await?;
                // Delete the system row; ON DELETE CASCADE removes concepts,
                // concept_hierarchy, concept_properties, concept_designations.
                client
                    .execute("DELETE FROM code_systems WHERE url = $1", &[&resource_url])
                    .await
                    .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
            }
            "ValueSet" => {
                // ON DELETE CASCADE removes value_set_expansions.
                client
                    .execute("DELETE FROM value_sets WHERE url = $1", &[&resource_url])
                    .await
                    .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
            }
            "ConceptMap" => {
                // ON DELETE CASCADE removes concept_map_elements.
                client
                    .execute("DELETE FROM concept_maps WHERE url = $1", &[&resource_url])
                    .await
                    .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
            }
            _ => {} // Unknown resource type — nothing to clean up.
        }

        // Invalidate per-instance response caches — they may reference the
        // now-deleted resource.
        self.invalidate_caches();

        Ok(())
    }
}

/// Strict normalized replacement inside the active persistence transaction. A
/// code system whose closure would take more than `max_closure_rows` rows, or
/// more than [`MAX_REST_CLOSURE_ROWS`], is refused with
/// [`HtsError::TooCostly`]; the caller rolls back.
pub(crate) async fn write_resource_in_transaction(
    client: &deadpool_postgres::Client,
    resource_type: &str,
    content: &serde_json::Value,
    replace_id: Option<&str>,
    max_closure_rows: usize,
) -> Result<(), HtsError> {
    let parsed = crate::import::parse_crud_resource(resource_type, content)?;
    let kind = crate::backends::resource_identity::ResourceKind::from_resource_type(resource_type)
        .ok_or_else(|| {
            HtsError::InvalidRequest(format!("Unsupported resource type: {resource_type}"))
        })?;
    let id = content["id"]
        .as_str()
        .ok_or_else(|| HtsError::InvalidRequest("Resource id is required".into()))?;
    // The CRUD adapter acquired all old/new identity locks before raw writes.
    let version_column = if matches!(
        kind,
        crate::backends::resource_identity::ResourceKind::ConceptMap
    ) {
        "''"
    } else {
        "version"
    };
    let canonical_version = if matches!(
        kind,
        crate::backends::resource_identity::ResourceKind::ConceptMap
    ) {
        None
    } else {
        content.get("version").and_then(serde_json::Value::as_str)
    };
    let owner = client
        .query_opt(
            &format!(
                "SELECT {} FROM {} WHERE url = $1 AND COALESCE({version_column}, '') = \
                 COALESCE($2, '')",
                kind.postgres_identity_expression(),
                kind.table()
            ),
            &[&content["url"].as_str(), &canonical_version],
        )
        .await
        .map_err(|error| HtsError::StorageError(error_chain(&error)))?;
    if owner.is_some_and(|row| row.get::<_, String>(0) != id) {
        return Err(HtsError::Conflict(
            "Canonical URL and version already belong to another resource id".into(),
        ));
    }
    let public_owner = client
        .query_opt(
            &format!(
                "SELECT url, version FROM {} WHERE {} = $1",
                kind.table(),
                kind.postgres_identity_expression()
            ),
            &[&id],
        )
        .await
        .map_err(|error| HtsError::StorageError(error_chain(&error)))?;
    if replace_id.is_none() && public_owner.is_some() {
        return Err(HtsError::InvalidRequest(
            "Resource id already identifies an imported resource".into(),
        ));
    }
    // Asked before the row is deleted. A write holds one resource.
    let mut replaces_same_supplement = false;
    if let Some(id) = replace_id {
        if let [cs] = parsed.code_systems.as_slice() {
            replaces_same_supplement =
                supplement_stored_as(client, cs, Some(&cs.resource_json)).await?;
        }
        delete_resource_in_transaction(client, kind, id, replaces_same_supplement).await?;
    }
    // Read after the delete: a replacement may reuse the identity it frees.
    let mut identities = resource_identity::ImportIdentities::load(client, &parsed, true).await?;
    let mut stats = ImportStats::default();
    for cs in &parsed.code_systems {
        write_code_system(
            client,
            cs,
            &mut identities,
            &mut stats,
            false,
            false,
            replaces_same_supplement,
        )
        .await?;
        let row = client
            .query_one(
                "SELECT id FROM code_systems WHERE url = $1 AND \
                 COALESCE(version, '') = COALESCE($2, '')",
                &[&cs.url, &cs.version],
            )
            .await
            .map_err(|error| HtsError::StorageError(error_chain(&error)))?;
        let sid: String = row.get(0);
        let max_rows = max_closure_rows.min(MAX_REST_CLOSURE_ROWS);
        schema::write_concept_closure(&***client, &sid, max_rows)
            .await
            .map_err(|e| rest_refusal_of(&cs.url, e))?;
    }
    for vs in &parsed.value_sets {
        write_value_set(client, vs, &mut identities, &mut stats).await?;
    }
    for cm in &parsed.concept_maps {
        write_concept_map(client, cm, &mut stats).await?;
    }
    let assigned: String = client
        .query_one(
            &format!(
                "SELECT {} FROM {} WHERE url = $1 AND COALESCE({version_column}, '') = \
                 COALESCE($2, '')",
                kind.postgres_identity_expression(),
                kind.table()
            ),
            &[&content["url"].as_str(), &canonical_version],
        )
        .await
        .map_err(|error| HtsError::StorageError(error_chain(&error)))?
        .get(0);
    if assigned != id {
        return Err(HtsError::InvalidRequest(
            "Resource id is reserved by another terminology resource".into(),
        ));
    }
    Ok(())
}

/// Exact public-ID deletion with all derived rows in the same transaction.
/// `rewrites_same_supplement` is true when the caller writes the supplement
/// again as it is stored, which leaves the stored expansions right.
pub(crate) async fn delete_resource_in_transaction(
    client: &impl GenericClient,
    kind: crate::backends::resource_identity::ResourceKind,
    id: &str,
    rewrites_same_supplement: bool,
) -> Result<(), HtsError> {
    let is_code_system = matches!(
        kind,
        crate::backends::resource_identity::ResourceKind::CodeSystem
    );
    let declared_properties = if is_code_system {
        DECLARES_PROPERTIES
    } else {
        "false"
    };
    // Delete the parent first, matching schema and import lock order.
    // RETURNING also avoids a separate read and a later lock upgrade.
    let deleted = client
        .query_opt(
            &format!(
                "DELETE FROM {} WHERE {} = $1 RETURNING url, {declared_properties}",
                kind.table(),
                kind.postgres_identity_expression()
            ),
            &[&id],
        )
        .await
        .map_err(|error| HtsError::StorageError(error_chain(&error)))?;
    if let Some(row) = deleted
        && is_code_system
    {
        let url: String = row.get(0);
        invalidate_expansion_cache_for_system(client, &url).await?;
        if row.get(1) && !rewrites_same_supplement {
            invalidate_expansions_for_property_supplement(client).await?;
        }
    }
    Ok(())
}

// ── PostgreSQL write helpers ───────────────────────────────────────────────────

/// The id of the `code_systems` row at (`url`, `version`) when it has
/// concepts, with or without hierarchy edges: without them its closure is
/// each concept as its own ancestor (#4131).
async fn system_with_concepts(
    client: &impl tokio_postgres::GenericClient,
    url: &str,
    version: Option<&str>,
) -> Result<Option<String>, HtsError> {
    let row = client
        .query_opt(
            "SELECT id FROM code_systems cs
             WHERE url = $1 AND COALESCE(version, '') = COALESCE($2, '')
               AND EXISTS(SELECT 1 FROM concepts k WHERE k.system_id = cs.id)",
            &[&url, &version],
        )
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
    Ok(row.map(|row| row.get(0)))
}

/// Invalidate complete expansions containing this CodeSystem's concepts.
/// A remaining row would otherwise mark a partial expansion as fully cached.
async fn invalidate_expansion_cache_for_system(
    client: &impl GenericClient,
    system_url: &str,
) -> Result<(), HtsError> {
    client
        .execute(
            "DELETE FROM value_set_expansions WHERE value_set_id IN (
                 SELECT value_set_id FROM value_set_expansions WHERE system_url = $1
             )",
            &[&system_url],
        )
        .await
        .map_err(|error| HtsError::StorageError(error_chain(&error)))?;
    Ok(())
}

/// True for a `code_systems` row that is a supplement that declares
/// properties; the same test as
/// [`crate::backends::supplement_filters::declares_properties`].
const DECLARES_PROPERTIES: &str = "(CASE WHEN content = 'supplement' \
     AND jsonb_typeof(resource_json->'property') = 'array' \
     THEN jsonb_array_length(resource_json->'property') > 0 ELSE false END)";

/// Drop every stored expansion, after a write or removal of a supplement that
/// declares properties.
///
/// Compose filters read the property values of the supplements in use. An
/// expansion such a filter contributed to is never stored, but one stored
/// before a supplement was written may lack the codes its values now select,
/// in a value set of the supplemented code system or in one that imports such
/// a value set, and the rows do not say which. The same goes for removing a
/// supplement, or its properties: another one that was not read before, such
/// as an older version of it, may take its place. All of them go; they are a
/// cache.
async fn invalidate_expansions_for_property_supplement(
    client: &impl GenericClient,
) -> Result<(), HtsError> {
    client
        .execute("DELETE FROM value_set_expansions", &[])
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
    Ok(())
}

fn utc_now() -> String {
    chrono::Utc::now().to_rfc3339()
}

/// True when `cs` is a supplement that declares properties and is stored as
/// `resource_json`, which is what it is written as now (a periodic re-import,
/// an identical `PUT`): the write then changes nothing a stored expansion
/// could depend on. The version id and time that a REST write is given are
/// not content. One statement, for such supplements only.
async fn supplement_stored_as(
    client: &impl GenericClient,
    cs: &ParsedCodeSystem,
    resource_json: Option<&serde_json::Value>,
) -> Result<bool, HtsError> {
    if !crate::backends::supplement_filters::declares_properties(&cs.resource_json) {
        return Ok(false);
    }
    Ok(client
        .query_opt(
            "SELECT 1 FROM code_systems
             WHERE url = $1 AND COALESCE(version, '') = COALESCE($2, '')
               AND resource_json #- '{meta,versionId}' #- '{meta,lastUpdated}'
                 = $3::jsonb #- '{meta,versionId}' #- '{meta,lastUpdated}'",
            &[&cs.url, &cs.version, &resource_json],
        )
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?
        .is_some())
}

async fn write_code_system(
    client: &impl GenericClient,
    cs: &ParsedCodeSystem,
    identities: &mut resource_identity::ImportIdentities,
    stats: &mut ImportStats,
    // When `true` the caller guarantees this code system had no concepts before
    // the import session, so the per-concept delete-before-reinsert of
    // properties/designations is skipped (fast path for first-time bulk loads).
    // See [`crate::import::bundle_parser::ParsedBundle::fresh_load`].
    skip_child_delete: bool,
    // When `true` this write is one chunk of a bulk load: a closure the system
    // already has is kept and marked stale instead of dropped. See
    // [`crate::import::bundle_parser::ParsedBundle::defer_closure`].
    defer_closure: bool,
    // `true` when the caller has just deleted the row this write replaces and
    // [`supplement_stored_as`] was true for it.
    replaces_same_supplement: bool,
) -> Result<(), HtsError> {
    let now = utc_now();

    // Synthetic storage id encodes the version so multiple versions of the
    // same canonical URL coexist even when they share the same FHIR `id`
    // (tx-ecosystem `version/codesystem-version-1.json` + `-2.json` both ship
    // `"id":"version"`). When two DISTINCT CodeSystems share both fhir-id
    // AND version (e.g. two unrelated CSes ship id="status" with no
    // version), reuse the existing row for the matching (url, version) or
    // mint a fresh UUID rather than letting the second import silently
    // disappear via ON CONFLICT DO NOTHING. Mirrors
    // sqlite/import/fhir_bundle.rs:189-215.
    // [`resource_identity::ImportIdentities::assign`] makes the choice from
    // rows read once for the whole write.
    check_stored_authority(
        client,
        "code_systems",
        "CodeSystem",
        &cs.url,
        cs.version.as_deref(),
        cs.authority_rank,
    )
    .await?;
    let (storage_id, public_id) = identities.assign(
        crate::backends::resource_identity::ResourceKind::CodeSystem,
        &cs.id,
        &cs.url,
        cs.version.as_deref(),
    )?;
    let mut stored_resource = cs.resource_json.clone();
    stored_resource["id"] = serde_json::Value::String(public_id);
    let resource_json = Some(stored_resource);
    // Asked before the row is written. A supplement that stops declaring
    // properties counts too: an older version of it may take over.
    let drops_expansions =
        if crate::backends::supplement_filters::declares_properties(&cs.resource_json) {
            !replaces_same_supplement
                && !supplement_stored_as(client, cs, resource_json.as_ref()).await?
        } else {
            client
                .query_opt(
                    &format!(
                        "SELECT 1 FROM code_systems \
                         WHERE url = $1 AND COALESCE(version, '') = COALESCE($2, '') \
                           AND {DECLARES_PROPERTIES}"
                    ),
                    &[&cs.url, &cs.version],
                )
                .await
                .map_err(|e| HtsError::StorageError(error_chain(&e)))?
                .is_some()
        };

    // Upsert keyed on (url, version). The composite UNIQUE index
    // `idx_code_systems_url_version` is the conflict arbiter; the legacy
    // `ON CONFLICT (url)` is no longer applicable now that two rows can share
    // a URL. `ON CONFLICT DO NOTHING` keeps a prior row in place; the UPDATE
    // below then refreshes its mutable columns by (url, version).
    client
        .execute(
            "INSERT INTO code_systems
             (id, url, version, name, title, status, content, resource_json, created_at, updated_at,
              authority_rank)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $9, $10)
             ON CONFLICT DO NOTHING",
            &[
                &storage_id,
                &cs.url,
                &cs.version,
                &cs.name,
                &cs.title,
                &cs.status,
                &cs.content,
                &resource_json,
                &now,
                &cs.authority_rank,
            ],
        )
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;

    // authority_rank keeps the strongest claim ever asserted for this row; the
    // COALESCE sentinel (9 — above any real rank) means a row that predates the
    // column ("never claimed") is overwritten by the first source to claim it.
    // See the SQLite twin in `import/fhir_bundle.rs::write_code_system`.
    let cs_update = format!(
        "UPDATE code_systems SET
           name           = $1,
           title          = $2,
           status         = $3,
           content        = $4,
           resource_json  = $5,
           updated_at     = $6,
           authority_rank = LEAST(COALESCE(authority_rank, {unclaimed}), $9),
           use_refusal    = $10
         WHERE url = $7 AND COALESCE(version, '') = COALESCE($8, '')
         RETURNING id",
        unclaimed = bundle_parser::AUTHORITY_UNCLAIMED
    );
    let cs_rows = client
        .query(
            &cs_update,
            &[
                &cs.name,
                &cs.title,
                &cs.status,
                &cs.content,
                &resource_json,
                &now,
                &cs.url,
                &cs.version,
                &cs.authority_rank,
                &crate::modifiers::column_value(&cs.resource_json),
            ],
        )
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;

    let system_id: String = cs_rows
        .into_iter()
        .next()
        .ok_or_else(|| {
            HtsError::StorageError("UPDATE code_systems RETURNING id got no row".into())
        })?
        .get(0);

    // Replace the edges of the concepts this write holds rather than adding
    // to them, so a re-import that moves a concept to a new parent (or
    // reverses an edge) does not leave the old edge behind, which can form a
    // cycle (#2129). Done for every concept before any edge is written: an
    // edge can be stated by its parent (a `child` property), and the parent
    // may come before the child in the bundle. Skipped on a fresh load
    // (nothing to delete). Mirrors import/fhir_bundle.rs (SQLite).
    let batch_codes = if skip_child_delete {
        None
    } else {
        Some(clear_replaced_edges(client, &system_id, cs).await?)
    };

    for concept in &cs.concepts {
        let rows = client
            .query(
                "INSERT INTO concepts (system_id, code, display, definition)
                 VALUES ($1, $2, $3, $4)
                 ON CONFLICT (system_id, code) DO UPDATE SET
                   display    = EXCLUDED.display,
                   definition = EXCLUDED.definition
                 RETURNING id",
                &[
                    &system_id,
                    &concept.code,
                    &concept.display,
                    &concept.definition,
                ],
            )
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?;

        let concept_id: i64 = rows
            .into_iter()
            .next()
            .ok_or_else(|| {
                HtsError::StorageError("INSERT concepts RETURNING id got no row".into())
            })?
            .get(0);

        stats.concepts += 1;

        // Hierarchy: nesting, `parent` properties and `child` properties.
        for (parent, child) in concept.edges() {
            insert_hierarchy(client, &system_id, parent, child).await?;
        }

        // Replace any prior child rows for this concept so a re-import fully
        // supersedes the previous set rather than duplicating rows or leaving
        // filtered-out languages behind (the concept row itself is upserted, so
        // its id is stable). A concept that now yields zero designations after a
        // narrower language filter must still lose its old ones. Stub
        // "content=not-present" imports carry an empty concepts array, so this
        // loop never runs for them. Skipped on a fresh load (nothing to
        // delete). Mirrors import/fhir_bundle.rs (SQLite).
        if !skip_child_delete {
            client
                .execute(
                    "DELETE FROM concept_properties WHERE concept_id = $1",
                    &[&concept_id],
                )
                .await
                .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
            client
                .execute(
                    "DELETE FROM concept_designations WHERE concept_id = $1",
                    &[&concept_id],
                )
                .await
                .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
        }

        for prop in &concept.properties {
            if prop.value.is_empty() {
                continue;
            }
            client
                .execute(
                    "INSERT INTO concept_properties
                     (concept_id, property, value_type, value)
                     VALUES ($1, $2, $3, $4)",
                    &[&concept_id, &prop.code, &prop.value_type, &prop.value],
                )
                .await
                .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
        }

        for desig in &concept.designations {
            client
                .execute(
                    "INSERT INTO concept_designations
                     (concept_id, language, use_system, use_code, value)
                     VALUES ($1, $2, $3, $4, $5)",
                    &[
                        &concept_id,
                        &desig.language,
                        &desig.use_system,
                        &desig.use_code,
                        &desig.value,
                    ],
                )
                .await
                .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
        }
    }

    if let Some(batch_codes) = &batch_codes {
        // The edges into these concepts that a concept stored earlier states
        // with a `child` property: removed above with the other edges into
        // them, and their parent is not part of this write. Mirrors
        // `restore_edges_stated_by_parents` in import/fhir_bundle.rs.
        client
            .execute(
                "INSERT INTO concept_hierarchy (system_id, parent_code, child_code)
                 SELECT $1, c.code, p.value
                 FROM   concept_properties p
                 JOIN   concepts c ON c.id = p.concept_id
                 WHERE  p.property = ANY($3) AND p.value = ANY($2) AND p.value_type = 'code'
                   AND  c.system_id = $1 AND c.code <> p.value AND c.code <> ALL($2)
                 ON CONFLICT DO NOTHING",
                &[
                    &system_id,
                    batch_codes,
                    &cs.hierarchy_properties.child_codes(),
                ],
            )
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
    }

    // A plain write drops the closure; the caller rebuilds it once the
    // transaction commits. A deferred (chunked) write keeps the closure the
    // system already has and marks it stale, so readers use the hierarchy
    // edges until the load's finalize or the next startup rebuilds it. Mirrors
    // sqlite/import/fhir_bundle.rs.
    if defer_closure {
        client
            .execute(
                "INSERT INTO concept_closure_stale (system_id) VALUES ($1) ON CONFLICT DO NOTHING",
                &[&system_id],
            )
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
    } else {
        client
            .execute(
                "DELETE FROM concept_closure WHERE system_id = $1",
                &[&system_id],
            )
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
        // The caller measures the hierarchy again, if any is left.
        client
            .execute(
                "DELETE FROM concept_closure_refused WHERE system_id = $1",
                &[&system_id],
            )
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
    }

    invalidate_expansion_cache_for_system(client, &cs.url).await?;
    if drops_expansions {
        invalidate_expansions_for_property_supplement(client).await?;
    }
    stats.code_systems += 1;
    Ok(())
}

/// Remove the stored edges that a write of `cs` replaces, and return the
/// codes it writes. Mirrors `clear_replaced_edges` in import/fhir_bundle.rs,
/// which says which edges those are.
async fn clear_replaced_edges<'a>(
    client: &impl GenericClient,
    system_id: &str,
    cs: &'a ParsedCodeSystem,
) -> Result<Vec<&'a str>, HtsError> {
    let db = |e: tokio_postgres::Error| HtsError::StorageError(error_chain(&e));
    let mut codes: Vec<&str> = Vec::with_capacity(cs.concepts.len());
    let mut seen: HashSet<&str> = HashSet::with_capacity(cs.concepts.len());
    for concept in &cs.concepts {
        if seen.insert(concept.code.as_str()) {
            codes.push(concept.code.as_str());
        }
    }

    // Before the incoming edges go: the edges these concepts stated with a
    // `child` property the last time they were written. One of them stays
    // when its child is not part of this write and states the edge itself.
    client
        .execute(
            "DELETE FROM concept_hierarchy h
             USING  concepts c
             JOIN   concept_properties p ON p.concept_id = c.id
             WHERE  c.system_id = $1 AND c.code = ANY($2)
               AND  p.property = ANY($3) AND p.value_type = 'code'
               AND  h.system_id = $1 AND h.parent_code = c.code AND h.child_code = p.value
               AND  p.value <> ALL($2)
               AND  NOT EXISTS (
                        SELECT 1 FROM concepts k
                        JOIN   concept_properties kp ON kp.concept_id = k.id
                        WHERE  k.system_id = $1 AND k.code = p.value
                          AND  kp.property = ANY($4) AND kp.value_type = 'code'
                          AND  kp.value = c.code)",
            &[
                &system_id,
                &codes,
                &cs.hierarchy_properties.child_codes(),
                &cs.hierarchy_properties.parent_codes(),
            ],
        )
        .await
        .map_err(db)?;

    client
        .execute(
            "DELETE FROM concept_hierarchy WHERE system_id = $1 AND child_code = ANY($2)",
            &[&system_id, &codes],
        )
        .await
        .map_err(db)?;
    Ok(codes)
}

async fn insert_hierarchy(
    client: &impl GenericClient,
    system_id: &str,
    parent_code: &str,
    child_code: &str,
) -> Result<(), HtsError> {
    client
        .execute(
            "INSERT INTO concept_hierarchy (system_id, parent_code, child_code)
             VALUES ($1, $2, $3)
             ON CONFLICT DO NOTHING",
            &[&system_id, &parent_code, &child_code],
        )
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
    Ok(())
}

/// Refuse an import that would put weaker-ranked content on a stored
/// `(url, version)` row (see [`bundle_parser::check_authority`]).
async fn check_stored_authority(
    client: &impl GenericClient,
    table: &str,
    kind: &str,
    url: &str,
    version: Option<&str>,
    incoming_rank: i32,
) -> Result<(), HtsError> {
    let query = format!(
        "SELECT authority_rank FROM {table} \
         WHERE url = $1 AND COALESCE(version, '') = COALESCE($2, '')"
    );
    let existing = client
        .query_opt(&query, &[&url, &version])
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
    if let Some(existing_rank) = existing.and_then(|row| row.get::<_, Option<i32>>(0)) {
        bundle_parser::check_authority(kind, url, version, existing_rank, incoming_rank)?;
    }
    Ok(())
}

async fn write_value_set(
    client: &impl GenericClient,
    vs: &ParsedValueSet,
    identities: &mut resource_identity::ImportIdentities,
    stats: &mut ImportStats,
) -> Result<(), HtsError> {
    let now = utc_now();

    // Invalidate expansion cache on re-import.
    let existing = client
        .query("SELECT id FROM value_sets WHERE url = $1", &[&vs.url])
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;

    if let Some(row) = existing.into_iter().next() {
        let existing_id: String = row.get(0);
        client
            .execute(
                "DELETE FROM value_set_expansions WHERE value_set_id = $1",
                &[&existing_id],
            )
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
    }

    // Synthetic storage id: `<fhir-id>|<version>` (or `<fhir-id>` when
    // version is absent). Mirrors the code_systems strategy so multiple
    // ValueSets that share a canonical URL but differ in version don't
    // collide on the primary key. When two distinct VSes share both a
    // fhir-id AND a version (e.g. tx-ecosystem ships several VSes whose
    // `id` field is reused across DIFFERENT canonical URLs like
    // `withdrawn`, `simple-import-bad`, etc.), reuse the existing row
    // for the matching (url, version) or mint a fresh UUID — otherwise
    // the second import gets silently dropped by ON CONFLICT DO NOTHING.
    // Mirrors sqlite/import/fhir_bundle.rs:443-478.
    // [`resource_identity::ImportIdentities::assign`] makes the choice from
    // rows read once for the whole write.
    check_stored_authority(
        client,
        "value_sets",
        "ValueSet",
        &vs.url,
        vs.version.as_deref(),
        vs.authority_rank,
    )
    .await?;
    let (storage_id, public_id) = identities.assign(
        crate::backends::resource_identity::ResourceKind::ValueSet,
        &vs.id,
        &vs.url,
        vs.version.as_deref(),
    )?;
    let mut stored_resource = vs.resource_json.clone();
    stored_resource["id"] = serde_json::Value::String(public_id);
    let resource_json = Some(stored_resource);

    client
        .execute(
            "INSERT INTO value_sets
             (id, url, version, name, title, status, compose_json, resource_json, created_at, updated_at,
              authority_rank)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $9, $10)
             ON CONFLICT DO NOTHING",
            &[
                &storage_id,
                &vs.url,
                &vs.version,
                &vs.name,
                &vs.title,
                &vs.status,
                &vs.compose_json,
                &resource_json,
                &now,
                &vs.authority_rank,
            ],
        )
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;

    // See `write_code_system` for the LEAST/COALESCE-sentinel rationale.
    let vs_update = format!(
        "UPDATE value_sets SET
           name           = $1,
           title          = $2,
           status         = $3,
           compose_json   = $4,
           resource_json  = $5,
           updated_at     = $6,
           authority_rank = LEAST(COALESCE(authority_rank, {unclaimed}), $9),
           use_refusal    = $10
         WHERE url = $7 AND COALESCE(version, '') = COALESCE($8, '')",
        unclaimed = bundle_parser::AUTHORITY_UNCLAIMED
    );
    client
        .execute(
            &vs_update,
            &[
                &vs.name,
                &vs.title,
                &vs.status,
                &vs.compose_json,
                &resource_json,
                &now,
                &vs.url,
                &vs.version,
                &vs.authority_rank,
                &crate::modifiers::column_value(&vs.resource_json),
            ],
        )
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;

    stats.value_sets += 1;
    Ok(())
}

/// Make `id` available to an import of rank `incoming_rank`. `true` when no
/// map holds it, or when its holder is a weaker source: that map keeps its
/// content and moves to a fresh id. `false` when the holder ranks at least as
/// high, so the import must take another id.
async fn release_concept_map_id(
    client: &impl GenericClient,
    id: &str,
    incoming_rank: i32,
) -> Result<bool, HtsError> {
    let holder = client
        .query_opt(
            "SELECT authority_rank FROM concept_maps WHERE id = $1",
            &[&id],
        )
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
    match holder {
        None => Ok(true),
        Some(row) if bundle_parser::claims_id(incoming_rank, row.get(0)) => {
            rekey_concept_map(client, id, &uuid::Uuid::new_v4().to_string()).await?;
            Ok(true)
        }
        Some(_) => Ok(false),
    }
}

/// Move a stored map, with its groups and elements, from `old_id` to the
/// unused `new_id`. Their `map_id` has no `ON UPDATE CASCADE`, so they wait on
/// a placeholder row while the map's primary key changes.
async fn rekey_concept_map(
    client: &impl GenericClient,
    old_id: &str,
    new_id: &str,
) -> Result<(), HtsError> {
    let parked = format!("urn:uuid:{}", uuid::Uuid::new_v4());
    let move_elements = "UPDATE concept_map_elements SET map_id = $1 WHERE map_id = $2";
    let move_groups = "UPDATE concept_map_groups SET map_id = $1 WHERE map_id = $2";
    let steps: [(&str, &[&(dyn tokio_postgres::types::ToSql + Sync)]); 7] = [
        (
            "INSERT INTO concept_maps (id, url, created_at) VALUES ($1, $1, '')",
            &[&parked],
        ),
        (move_elements, &[&parked, &old_id]),
        (move_groups, &[&parked, &old_id]),
        (
            "UPDATE concept_maps SET id = $1,
               resource_json = jsonb_set(resource_json, '{id}', to_jsonb($1::text))
             WHERE id = $2",
            &[&new_id, &old_id],
        ),
        (move_elements, &[&new_id, &parked]),
        (move_groups, &[&new_id, &parked]),
        ("DELETE FROM concept_maps WHERE id = $1", &[&parked]),
    ];
    for (sql, params) in steps {
        client
            .execute(sql, params)
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
    }
    Ok(())
}

/// A connection [`write_concept_map_content`] writes through: a pooled one
/// during an import ([`Pooled`]), the plain transaction of the startup
/// migration ([`InMigration`]). `deadpool_postgres::GenericClient` cannot be
/// named for both: it is not implemented for a plain `tokio_postgres`
/// transaction.
pub(super) trait MapContentSink: Sync {
    fn execute<'a>(
        &'a self,
        statement: &'a str,
        params: &'a [&'a (dyn tokio_postgres::types::ToSql + Sync)],
    ) -> impl std::future::Future<Output = Result<u64, tokio_postgres::Error>> + Send + 'a;
}

pub(super) struct Pooled<'c, C>(pub &'c C);

impl<C: GenericClient> MapContentSink for Pooled<'_, C> {
    fn execute<'a>(
        &'a self,
        statement: &'a str,
        params: &'a [&'a (dyn tokio_postgres::types::ToSql + Sync)],
    ) -> impl std::future::Future<Output = Result<u64, tokio_postgres::Error>> + Send + 'a {
        self.0.execute(statement, params)
    }
}

pub(super) struct InMigration<'c, 't>(pub &'c tokio_postgres::Transaction<'t>);

impl MapContentSink for InMigration<'_, '_> {
    fn execute<'a>(
        &'a self,
        statement: &'a str,
        params: &'a [&'a (dyn tokio_postgres::types::ToSql + Sync)],
    ) -> impl std::future::Future<Output = Result<u64, tokio_postgres::Error>> + Send + 'a {
        self.0.execute(statement, params)
    }
}

/// Rows per `INSERT` of [`write_concept_map_content`].
const MAP_ELEMENT_INSERT_BATCH: usize = 5000;

/// Replace the groups and elements stored for the map `map_id` with those of
/// `cm`, and mark the map as indexed for `$translate`
/// (`concept_maps.groups_indexed`). The elements go in
/// [`MAP_ELEMENT_INSERT_BATCH`] rows per statement, in the order the map
/// lists them.
///
/// Used by the import and by the migration that indexes the maps of a
/// database written before `concept_map_groups` existed
/// ([`translate_store`]).
pub(super) async fn write_concept_map_content(
    client: &impl MapContentSink,
    map_id: &str,
    cm: &ParsedConceptMap,
) -> Result<(), HtsError> {
    let storage = |e: tokio_postgres::Error| HtsError::StorageError(error_chain(&e));
    client
        .execute(
            "DELETE FROM concept_map_elements WHERE map_id = $1",
            &[&map_id],
        )
        .await
        .map_err(storage)?;
    client
        .execute(
            "DELETE FROM concept_map_groups WHERE map_id = $1",
            &[&map_id],
        )
        .await
        .map_err(storage)?;

    for group in &cm.groups {
        client
            .execute(
                "INSERT INTO concept_map_groups
                 (map_id, source_system, target_system, source_version, target_version, unmapped)
                 VALUES ($1, $2, $3, $4, $5, $6)
                 ON CONFLICT DO NOTHING",
                &[
                    &map_id,
                    &group.source_system,
                    &group.target_system,
                    &group.source_version,
                    &group.target_version,
                    &group.unmapped,
                ],
            )
            .await
            .map_err(storage)?;
    }

    for batch in cm.elements.chunks(MAP_ELEMENT_INSERT_BATCH) {
        let column = |value: fn(&bundle_parser::ParsedMapElement) -> &str| -> Vec<&str> {
            batch.iter().map(value).collect()
        };
        let extra: Vec<Option<&str>> = batch.iter().map(|el| el.extra.as_deref()).collect();
        client
            .execute(
                "INSERT INTO concept_map_elements
                 (map_id, source_system, source_code, target_system, target_code, equivalence, extra)
                 SELECT $1, t.source_system, t.source_code, t.target_system, t.target_code,
                        t.equivalence, t.extra
                   FROM UNNEST($2::text[], $3::text[], $4::text[], $5::text[], $6::text[], $7::text[])
                        WITH ORDINALITY AS t(source_system, source_code, target_system,
                                             target_code, equivalence, extra, position)
                  ORDER BY t.position",
                &[
                    &map_id,
                    &column(|el| &el.source_system),
                    &column(|el| &el.source_code),
                    &column(|el| &el.target_system),
                    &column(|el| &el.target_code),
                    &column(|el| &el.equivalence),
                    &extra,
                ],
            )
            .await
            .map_err(storage)?;
    }
    client
        .execute(
            "UPDATE concept_maps SET groups_indexed = 1 WHERE id = $1",
            &[&map_id],
        )
        .await
        .map_err(storage)?;
    Ok(())
}

async fn write_concept_map(
    client: &impl GenericClient,
    cm: &ParsedConceptMap,
    stats: &mut ImportStats,
) -> Result<(), HtsError> {
    let now = utc_now();

    // `concept_maps.url` is UNIQUE: one row per canonical. Mirrors the SQLite
    // twin in `import/fhir_bundle.rs::write_concept_map`: the row is found by
    // URL, its rank is checked, and an `id` held by a map under another URL
    // never makes the UPDATE below find no row.
    let existing = client
        .query_opt(
            "SELECT id, authority_rank FROM concept_maps WHERE url = $1",
            &[&cm.url],
        )
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
    if let Some(existing_rank) = existing
        .as_ref()
        .and_then(|row| row.get::<_, Option<i32>>(1))
    {
        bundle_parser::check_authority(
            "ConceptMap",
            &cm.url,
            cm.version.as_deref(),
            existing_rank,
            cm.authority_rank,
        )?;
    }
    // The stored id follows the strongest source; see the SQLite twin.
    let storage_id: String = match existing {
        Some(row) => {
            let id: String = row.get(0);
            if id == cm.id {
                id
            } else if bundle_parser::claims_id(cm.authority_rank, row.get(1))
                && release_concept_map_id(client, &cm.id, cm.authority_rank).await?
            {
                rekey_concept_map(client, &id, &cm.id).await?;
                cm.id.clone()
            } else {
                id
            }
        }
        None => {
            if release_concept_map_id(client, &cm.id, cm.authority_rank).await? {
                cm.id.clone()
            } else {
                uuid::Uuid::new_v4().to_string()
            }
        }
    };
    let mut stored_resource = cm.resource_json.clone();
    stored_resource["id"] = serde_json::Value::String(storage_id.clone());
    let resource_json = Some(stored_resource);

    // Two-step upsert — see `write_code_system` for why `ON CONFLICT (url)`
    // alone is not safe under concurrent imports that share `cm.id`.
    client
        .execute(
            "INSERT INTO concept_maps
             (id, url, version, name, title, source_uri, target_uri, status, resource_json, created_at,
              authority_rank)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
             ON CONFLICT DO NOTHING",
            &[
                &storage_id,
                &cm.url,
                &cm.version,
                &cm.name,
                &cm.title,
                &cm.source_uri,
                &cm.target_uri,
                &cm.status,
                &resource_json,
                &now,
                &cm.authority_rank,
            ],
        )
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;

    let cm_update = format!(
        "UPDATE concept_maps SET
           version        = $1,
           name           = $2,
           title          = $3,
           source_uri     = $4,
           target_uri     = $5,
           status         = $6,
           resource_json  = $7,
           authority_rank = LEAST(COALESCE(authority_rank, {unclaimed}), $9),
           use_refusal    = $10
         WHERE url = $8
         RETURNING id",
        unclaimed = bundle_parser::AUTHORITY_UNCLAIMED
    );
    let rows = client
        .query(
            &cm_update,
            &[
                &cm.version,
                &cm.name,
                &cm.title,
                &cm.source_uri,
                &cm.target_uri,
                &cm.status,
                &resource_json,
                &cm.url,
                &cm.authority_rank,
                &crate::modifiers::column_value(&cm.resource_json),
            ],
        )
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;

    let map_id: String = rows
        .into_iter()
        .next()
        .ok_or_else(|| {
            HtsError::StorageError("UPDATE concept_maps RETURNING id got no row".into())
        })?
        .get(0);

    write_concept_map_content(&Pooled(client), &map_id, cm).await?;

    stats.concept_maps += 1;
    Ok(())
}
