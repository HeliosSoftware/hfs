//! SQLite backend implementation.

use std::fmt::Debug;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use async_trait::async_trait;
use parking_lot::RwLock;
use r2d2::{Pool, PooledConnection};
use r2d2_sqlite::SqliteConnectionManager;
use serde::{Deserialize, Serialize};

use helios_fhir::FhirVersion;

use crate::core::{Backend, BackendCapability, BackendKind};
use crate::error::{BackendError, StorageResult};
use crate::search::{
    SearchParameterDefinition, SearchParameterExtractor, SearchParameterLoader,
    SearchParameterRegistry, TenantSearchRegistries,
};

use crate::sof::sqlite::WatchedConnection;

use super::schema;

/// The query shared by both stored-SearchParameter loader variants below.
const STORED_SEARCH_PARAMS_QUERY: &str = "SELECT data FROM resources \
    WHERE resource_type = 'SearchParameter' AND tenant_id = ?1 AND is_deleted = 0";

/// Parses each row's raw JSON into an active, stored SearchParameter
/// definition. A row that fails to decode or parse is skipped individually —
/// that is not a load failure, unlike a connection/query error in the two
/// loader variants below (which return `None`/`Err` instead of an empty
/// result, so callers never mistake "could not even ask" for "asked, and
/// there is genuinely nothing").
///
/// An error SQLite reports while stepping (an interrupt, a lock conflict) ends
/// the iteration early, so it is returned: the definitions read so far are not
/// the tenant's whole overlay and must not be cached as if they were.
fn parse_stored_search_params(
    rows: impl Iterator<Item = rusqlite::Result<Vec<u8>>>,
    fhir_version: FhirVersion,
) -> rusqlite::Result<Vec<SearchParameterDefinition>> {
    use crate::search::registry::{SearchParameterSource, SearchParameterStatus};

    let loader = SearchParameterLoader::new(fhir_version);
    let mut defs = Vec::new();
    for row in rows {
        let data = match row {
            Ok(data) => data,
            Err(e) if e.sqlite_error_code().is_some() => return Err(e),
            Err(_) => continue,
        };
        let Ok(json) = serde_json::from_slice::<serde_json::Value>(&data) else {
            continue;
        };
        if let Ok(mut def) = loader.parse_resource(&json) {
            if def.status == SearchParameterStatus::Active {
                def.source = SearchParameterSource::Stored;
                defs.push(def);
            }
        }
    }
    Ok(defs)
}

/// Reads a tenant's stored (POSTed) active SearchParameter definitions from the
/// database via a fresh connection from the pool. Used as the
/// [`TenantSearchRegistries`] loader closure — it captures only the pool + FHIR
/// version, never the backend, so an Elasticsearch backend sharing the
/// container resolves per-tenant params through this same query.
///
/// Returns `None` on a genuine connection/query failure — e.g. a pooled
/// connection whose in-memory database turned out empty because `cache=shared`
/// was silently inert on the SQLite build in use (#787) — so
/// `TenantSearchRegistries::for_tenant` does not cache a false "tenant has no
/// stored params" result and permanently poison the tenant.
///
/// Not used by `begin_transaction` — see
/// [`load_tenant_stored_params_with_conn`], which reuses the transaction's own
/// connection instead of asking the pool for a second, simultaneous one (the
/// actual trigger of #787: a second connection can see a *different*,
/// potentially empty, in-memory database on a build where `cache=shared` is
/// inert).
fn load_tenant_stored_params(
    pool: &Pool<SqliteConnectionManager>,
    fhir_version: FhirVersion,
    tenant_id: &str,
) -> Option<Vec<SearchParameterDefinition>> {
    let Ok(conn) = pool.get() else {
        tracing::warn!("SearchParameter loader: could not get connection");
        return None;
    };
    let Ok(mut stmt) = conn.prepare(STORED_SEARCH_PARAMS_QUERY) else {
        tracing::warn!("SearchParameter loader: prepare failed");
        return None;
    };
    let rows = match stmt.query_map([tenant_id], |row| row.get::<_, Vec<u8>>(0)) {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!("SearchParameter loader: query failed: {e}");
            return None;
        }
    };
    match parse_stored_search_params(rows, fhir_version) {
        Ok(defs) => Some(defs),
        Err(e) => {
            tracing::warn!("SearchParameter loader: read failed: {e}");
            None
        }
    }
}

/// Reads a tenant's stored (POSTed) active SearchParameter definitions using
/// an already-held connection, instead of requesting a separate one from the
/// pool. `begin_transaction` (`transaction.rs`) uses this — on a cache miss,
/// building the transaction's search-parameter extractor from a *different*
/// pooled connection than the one the transaction itself holds meant two
/// connections were needed at the same instant; on a build where
/// `cache=shared` is silently inert, that second connection could see an
/// empty database, and the resulting (previously silently-swallowed) empty
/// overlay got baked into every resource the transaction indexed — no later
/// cache heal fixes an already-written index row (#787). Reusing the
/// transaction's own connection removes the two-connections requirement
/// entirely; propagating a real error here (rather than defaulting to an
/// empty overlay) means `begin_transaction` fails loudly instead of silently
/// mis-indexing.
pub(crate) fn load_tenant_stored_params_with_conn(
    conn: &rusqlite::Connection,
    fhir_version: FhirVersion,
    tenant_id: &str,
) -> rusqlite::Result<Vec<SearchParameterDefinition>> {
    let mut stmt = conn.prepare(STORED_SEARCH_PARAMS_QUERY)?;
    let rows = stmt.query_map([tenant_id], |row| row.get::<_, Vec<u8>>(0))?;
    parse_stored_search_params(rows, fhir_version)
}

/// The outcome of work whose caller stopped waiting before it started. Nobody
/// is left to read it.
fn abandoned_error() -> crate::error::StorageError {
    crate::error::StorageError::Backend(BackendError::Timeout {
        backend_name: "sqlite".to_string(),
        message: "the caller stopped waiting before the work started".to_string(),
    })
}

/// How long a background loop waits for a pooled connection before it skips
/// its tick (#3775). See [`SqliteBackend::run_background`].
pub(super) const BACKGROUND_ACQUIRE_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(1);

/// What happens to blocking SQLite work when the future awaiting it is
/// dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OnDrop {
    /// Its statements are interrupted. For closures that only read.
    Interrupt,
    /// It runs to its end. For closures that write.
    Finish,
}

/// Counter for generating unique in-memory database names.
static MEMORY_DB_COUNTER: AtomicU64 = AtomicU64::new(0);

/// The page cache every pooled connection gets, in KiB (the negative form
/// of `PRAGMA cache_size`): 64 MiB, or `HFS_EXPERIMENT_CACHE_KB`. The bulk
/// index rebuild's `CREATE INDEX` tail raises it on its own connection and
/// resets it to this value afterwards.
pub(crate) fn connection_cache_kb() -> i64 {
    std::env::var("HFS_EXPERIMENT_CACHE_KB")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(65536)
}

/// `HFS_SQLITE_MEMORY_MAX_MB`: the most an in-memory database may hold, in
/// MiB. Unset, empty, zero or not a number leaves SQLite's limit of 1 GiB.
fn memory_max_mb_from_env() -> Option<u64> {
    parse_memory_max_mb(std::env::var("HFS_SQLITE_MEMORY_MAX_MB").ok().as_deref())
}

fn parse_memory_max_mb(value: Option<&str>) -> Option<u64> {
    value?.trim().parse::<u64>().ok().filter(|mb| *mb > 0)
}

/// Sets the size limit of the in-memory database `conn` is connected to and
/// returns the limit now in force, in bytes. The limit belongs to the
/// database, not the connection: every pooled connection sees it. SQLite does
/// not lower it below what the database already holds.
fn set_memory_size_limit(conn: &rusqlite::Connection, max_mb: u64) -> rusqlite::Result<i64> {
    let mut limit = i64::try_from(max_mb.saturating_mul(1024 * 1024)).unwrap_or(i64::MAX);
    conn.file_control(
        Some(rusqlite::MAIN_DB),
        rusqlite::FileControl::SizeLimit(&mut limit),
    )?;
    Ok(limit)
}

/// SQLite backend for FHIR resource storage.
///
/// Cloning is cheap — the pool and the registries are shared handles — and
/// lets a [`SqliteTransaction`](super::transaction::SqliteTransaction) carry
/// its parent backend so both write paths index identically.
#[derive(Clone)]
pub struct SqliteBackend {
    pool: Pool<SqliteConnectionManager>,
    config: SqliteBackendConfig,
    is_memory: bool,
    /// The `-wal` file next to a file database, watched by WAL maintenance
    /// without taking a pooled connection (#2025). `None` in memory.
    wal_path: Option<std::path::PathBuf>,
    /// Set while a tenant purge has committed and no checkpoint has truncated
    /// the `-wal` file since, so the purged rows may still be readable there
    /// (#3667). Shared by every clone of the backend.
    purge_truncate_owed: Arc<AtomicBool>,
    /// Per-tenant search parameter registries: a shared base (embedded + spec +
    /// custom) plus each tenant's stored (POSTed) overlay, built lazily.
    registries: Arc<TenantSearchRegistries>,
}

impl Debug for SqliteBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteBackend")
            .field("config", &self.config)
            .field("is_memory", &self.is_memory)
            .field("base_registry_len", &self.registries.base().read().len())
            .finish_non_exhaustive()
    }
}

/// Configuration for the SQLite backend.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SqliteBackendConfig {
    /// Maximum number of connections in the pool.
    #[serde(default = "default_max_connections")]
    pub max_connections: u32,

    /// Minimum number of idle connections.
    #[serde(default = "default_min_connections")]
    pub min_connections: u32,

    /// Connection timeout in milliseconds.
    #[serde(default = "default_connection_timeout_ms")]
    pub connection_timeout_ms: u64,

    /// SQLite busy timeout in milliseconds.
    #[serde(default = "default_busy_timeout_ms")]
    pub busy_timeout_ms: u32,

    /// Enable WAL mode for better concurrency.
    #[serde(default = "default_true")]
    pub enable_wal: bool,

    /// Enable foreign key constraints.
    #[serde(default = "default_true")]
    pub enable_foreign_keys: bool,

    /// FHIR version for this backend instance.
    /// Used to load the appropriate SearchParameter definitions.
    #[serde(default = "crate::default_fhir_version")]
    pub fhir_version: FhirVersion,

    /// Directory containing FHIR SearchParameter spec files.
    /// If None, defaults to "./data" or the directory containing the executable.
    #[serde(default)]
    pub data_dir: Option<PathBuf>,

    /// When true, search indexing is offloaded to a secondary backend (e.g., Elasticsearch).
    /// The SQLite search_index and resource_fts tables will not be populated.
    #[serde(default)]
    pub search_offloaded: bool,

    /// The most an in-memory database may hold, in MiB. `None` reads
    /// `HFS_SQLITE_MEMORY_MAX_MB`, and without that keeps SQLite's own limit
    /// of 1 GiB. A write that would grow the database past the limit fails
    /// with `SQLITE_FULL`. Ignored for a file database.
    #[serde(default)]
    pub memory_max_mb: Option<u64>,

    /// Opt-in flag (`HFS_SOF_MULTITABLE_PREFILTER`, default `false`) enabling
    /// extended multi-table / `IN` / `OR` clinical code `search_index`
    /// prefiltering with a 20,000-row candidate cap.
    #[serde(default = "default_sof_multitable_prefilter")]
    pub sof_multitable_prefilter: bool,
}

fn default_max_connections() -> u32 {
    10
}

fn default_min_connections() -> u32 {
    1
}

fn default_connection_timeout_ms() -> u64 {
    30000
}

fn default_busy_timeout_ms() -> u32 {
    // SQLite serialises writers, so under concurrent write load a connection can
    // wait behind several in-flight write transactions. 5s was too short for the
    // FHIR benchmark's 20-VU bulk import (writers gave up with "database is
    // locked" instead of queueing); 30s lets them wait out the backlog. This only
    // affects how long a *contended* write blocks before erroring — it never slows
    // uncontended reads or writes, so it's safe for read-heavy workloads (e.g. the
    // terminology server) too.
    30_000
}

fn default_true() -> bool {
    true
}

fn default_sof_multitable_prefilter() -> bool {
    crate::sof::DEFAULT_SOF_MULTITABLE_PREFILTER
}

impl Default for SqliteBackendConfig {
    fn default() -> Self {
        Self {
            max_connections: default_max_connections(),
            min_connections: default_min_connections(),
            connection_timeout_ms: default_connection_timeout_ms(),
            busy_timeout_ms: default_busy_timeout_ms(),
            enable_wal: true,
            enable_foreign_keys: true,
            fhir_version: FhirVersion::default_enabled(),
            data_dir: None,
            search_offloaded: false,
            memory_max_mb: None,
            sof_multitable_prefilter: default_sof_multitable_prefilter(),
        }
    }
}

impl SqliteBackend {
    /// The capabilities this backend declares.
    ///
    /// Invariant across every valid configuration, so it is exposed as a
    /// constructor-free associated function. Both [`Backend::supports`] and
    /// [`Backend::capabilities`] delegate here so the two answers cannot drift
    /// apart.
    ///
    /// # Tenancy
    ///
    /// `SharedSchema` only: one `resources` table keyed by
    /// `(tenant_id, resource_type, id)` with a `tenant_id` discriminator. There
    /// is no per-tenant database file or `ATTACH` logic anywhere in this
    /// backend, so it declares neither `SchemaPerTenant` nor
    /// `DatabasePerTenant`.
    pub fn declared_capabilities() -> Vec<BackendCapability> {
        vec![
            BackendCapability::Crud,
            BackendCapability::Versioning,
            BackendCapability::InstanceHistory,
            BackendCapability::TypeHistory,
            BackendCapability::SystemHistory,
            BackendCapability::BasicSearch,
            BackendCapability::DateSearch,
            BackendCapability::QuantitySearch,
            BackendCapability::ReferenceSearch,
            BackendCapability::ChainedSearch,
            BackendCapability::ReverseChaining,
            BackendCapability::FullTextSearch,
            BackendCapability::Sorting,
            BackendCapability::OffsetPagination,
            BackendCapability::CursorPagination,
            BackendCapability::Transactions,
            BackendCapability::OptimisticLocking,
            BackendCapability::BulkExport,
            BackendCapability::BulkSubmitIngest,
            BackendCapability::BulkSubmitRestWorker,
            BackendCapability::Include,
            BackendCapability::Revinclude,
            BackendCapability::InDbSofRunner,
            BackendCapability::ConditionalCreate,
            BackendCapability::ConditionalUpdate,
            BackendCapability::ConditionalDelete,
            BackendCapability::ConditionalPatch,
            BackendCapability::SharedSchema,
        ]
    }

    /// Creates a new in-memory SQLite backend.
    pub fn in_memory() -> StorageResult<Self> {
        Self::with_config(":memory:", SqliteBackendConfig::default())
    }

    /// Opens or creates a file-based SQLite database.
    pub fn open<P: AsRef<Path>>(path: P) -> StorageResult<Self> {
        Self::with_config(path, SqliteBackendConfig::default())
    }

    /// Creates a backend with custom configuration.
    pub fn with_config<P: AsRef<Path>>(
        path: P,
        config: SqliteBackendConfig,
    ) -> StorageResult<Self> {
        let path_str = path.as_ref().to_string_lossy();
        let is_memory = path_str == ":memory:";

        // An in-memory database is opened by name on the `memdb` VFS so every
        // pooled connection reaches the same database; a plain `:memory:` gives
        // each connection its own. `memdb` locks the database as a file does, so
        // a conflicting statement waits `busy_timeout`. A shared-cache URI
        // (`cache=shared`) locks per table and fails such a statement at once
        // with `SQLITE_LOCKED`, which `busy_timeout` never retries (#3516,
        // #3224). The name starts with `/`, which is what makes `memdb` share
        // it, and is unique per backend instance.
        //
        // `memdb` refuses to grow a database past 1 GiB unless the limit is
        // raised, which `memory_max_mb` / `HFS_SQLITE_MEMORY_MAX_MB` do.
        let manager = if is_memory {
            let db_id = MEMORY_DB_COUNTER.fetch_add(1, Ordering::Relaxed);
            let uri = format!("file:/hfs_mem_{}?vfs=memdb", db_id);
            SqliteConnectionManager::file(uri)
        } else {
            // The path and the OS error go to the log, like the pool-build
            // failure below: a `ConnectionFailed` message is client text.
            super::private_fs::create_private_db_file(path.as_ref()).map_err(|e| {
                crate::error::StorageError::Backend(crate::error::connection_failed(
                    "sqlite",
                    &format_args!("create database file {}: {e}", path.as_ref().display()),
                ))
            })?;
            super::private_fs::warn_wide_db_files(path.as_ref());
            SqliteConnectionManager::file(path.as_ref())
        };
        // Per-connection initialiser. `busy_timeout` and `foreign_keys` are
        // PER-CONNECTION settings, so they must be applied to every connection the
        // pool creates — not just once. Previously they were set on a single
        // connection in `configure_connection()`, leaving the rest of the pool with
        // the SQLite default `busy_timeout = 0`; under concurrent writes those
        // connections failed immediately with "database is locked" instead of
        // waiting for the lock. (WAL is a persistent DB-level setting and stays in
        // `configure_connection()` — setting journal_mode concurrently as the pool
        // warms up can itself contend on the DB lock.)
        //
        // This closure also registers the in-DB SOF runner's helper UDFs
        // (`fhir_last_segment`) so SQL emitted by the FHIRPath compiler can call
        // them directly without dialect-specific shimming.
        let busy_timeout_ms = config.busy_timeout_ms;
        let enable_foreign_keys = config.enable_foreign_keys;
        let enable_wal = config.enable_wal;
        let memory_max_mb = if is_memory {
            config.memory_max_mb.or_else(memory_max_mb_from_env)
        } else {
            None
        };
        let manager = manager.with_init(move |conn| {
            if let Some(max_mb) = memory_max_mb {
                set_memory_size_limit(conn, max_mb)?;
            }
            conn.busy_timeout(std::time::Duration::from_millis(busy_timeout_ms as u64))?;
            // The write path runs its statements through `prepare_cached`, so
            // a bulk import compiles each one once per connection instead of
            // once per row. rusqlite's default cache holds 16 statements; the
            // ingest path alone uses about a dozen and the read/search paths
            // share the same pooled connections, so a too-small cache would
            // evict the hot inserts and quietly restore the per-row compile.
            conn.set_prepared_statement_cache_capacity(64);
            if enable_foreign_keys {
                conn.execute_batch("PRAGMA foreign_keys = ON;")?;
            }
            // 64 MiB page cache (negative = KiB). SQLite's 2 MiB default
            // thrashes once the search_index B-trees outgrow it: during a
            // bulk import every index INSERT and batch commit evicts and
            // rewrites hot pages. Measured on a real 31 GB import, raising it
            // took ingest from 232/s to 289/s (+25%), cutting index-row
            // INSERT cost 1.71→1.24 ms and commit cost 1.95→1.72 ms per
            // entry. The limit is per pooled connection (pool of 10), but
            // only connections that touch that many pages grow their cache.
            conn.execute_batch(&format!("PRAGMA cache_size = -{};", connection_cache_kb()))?;
            // Checkpoint every ~50,000 WAL pages (~200 MiB) instead of every
            // 1,000 (~4 MiB). A bulk-ingest batch writes far more than 4 MiB
            // of WAL, so with the default every batch commit also ran a
            // checkpoint and paid the WAL->database copy inline; fewer,
            // larger checkpoints move the same bytes sequentially. Measured
            // stepwise on the same real-manifest window: 10,000 pages took
            // 289/s -> 382/s (commit 1.72 -> 0.96 ms per entry) and 50,000
            // took 417/s -> 501/s on the multi-row branch (commit -> 0.55 ms).
            // Cost: the -wal file grows to ~200 MiB under sustained writes.
            conn.execute_batch("PRAGMA wal_autocheckpoint = 50000;")?;
            // synchronous=NORMAL is SQLite's recommended durability level for
            // WAL: it fsyncs the WAL only at checkpoint instead of on every
            // commit, which is where the bulk-ingest write path spent ~45% of
            // its wall (#947). It stays corruption-safe in WAL — a crash can
            // lose only transactions committed since the last checkpoint, never
            // the database itself. Applied only when WAL is on: NORMAL under a
            // rollback journal is not crash-safe, and an in-memory database
            // never fsyncs anyway.
            if enable_wal && !is_memory {
                conn.execute_batch("PRAGMA synchronous = NORMAL;")?;
                // Without a limit the -wal file keeps its high-water size
                // after every reset: once concurrent writes had grown it to
                // 36 GB it stayed there, and every start rebuilt its index
                // (#2025). With it, SQLite truncates the file at each reset.
                conn.execute_batch("PRAGMA journal_size_limit = 268435456;")?;
            }
            crate::sof::sqlite_udfs::register(conn).map_err(|e| {
                rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
                    Some(format!("failed to register SOF SQLite UDFs: {e}")),
                )
            })
        });

        let pool = Pool::builder()
            .max_size(config.max_connections)
            .min_idle(Some(config.min_connections))
            .connection_timeout(std::time::Duration::from_millis(
                config.connection_timeout_ms,
            ))
            .build(manager)
            .map_err(|e| {
                crate::error::StorageError::Backend(crate::error::connection_failed("sqlite", &e))
            })?;

        // Initialize the per-tenant search parameter registries. The loader
        // reads a tenant's stored params from this pool; base params (embedded +
        // spec + custom) are registered into the shared base below.
        let loader_pool = pool.clone();
        let loader_version = config.fhir_version;
        let registries = Arc::new(TenantSearchRegistries::new(Arc::new(
            move |tenant_id: &str| {
                load_tenant_stored_params(&loader_pool, loader_version, tenant_id)
            },
        )));
        {
            let loader = SearchParameterLoader::new(config.fhir_version);
            let mut registry = registries.base().write();

            // Track counts and sources for summary
            let mut fallback_count = 0;
            let mut spec_count = 0;
            let mut spec_file: Option<PathBuf> = None;
            let mut custom_count = 0;
            let mut custom_files: Vec<String> = Vec::new();

            // 1. Load minimal embedded fallback params (always available)
            match loader.load_embedded() {
                Ok(params) => {
                    for param in params {
                        if registry.register(param).is_ok() {
                            fallback_count += 1;
                        }
                    }
                }
                Err(e) => {
                    tracing::error!("Failed to load embedded SearchParameters: {}", e);
                }
            }

            // 2. Load spec file params (may fail if file missing)
            let data_dir = config
                .data_dir
                .clone()
                .unwrap_or_else(|| PathBuf::from("./data"));
            let spec_filename = loader.spec_filename();
            let spec_path = data_dir.join(spec_filename);
            match loader.load_from_spec_file(&data_dir) {
                Ok(params) => {
                    for param in params {
                        if registry.register(param).is_ok() {
                            spec_count += 1;
                        }
                    }
                    if spec_count > 0 {
                        spec_file = Some(spec_path);
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        "Could not load spec SearchParameters from {}: {}. Using minimal fallback.",
                        spec_path.display(),
                        e
                    );
                }
            }

            // 3. Load custom SearchParameters from data directory (optional)
            match loader.load_custom_from_directory_with_files(&data_dir) {
                Ok((params, files)) => {
                    for param in params {
                        if registry.register(param).is_ok() {
                            custom_count += 1;
                        }
                    }
                    custom_files = files;
                }
                Err(e) => {
                    tracing::warn!(
                        "Error loading custom SearchParameters from {}: {}",
                        data_dir.display(),
                        e
                    );
                }
            }

            // Log summary
            let resource_type_count = registry.resource_types().len();
            let spec_info = spec_file
                .map(|p| format!(" from {}", p.display()))
                .unwrap_or_default();
            let custom_info = if custom_files.is_empty() {
                String::new()
            } else {
                format!(" [{}]", custom_files.join(", "))
            };
            tracing::info!(
                "SearchParameter registry initialized: {} total ({} spec{}, {} fallback, {} custom{}) covering {} resource types",
                registry.len(),
                spec_count,
                spec_info,
                fallback_count,
                custom_count,
                custom_info,
                resource_type_count
            );
        }

        let wal_path = (!is_memory).then(|| {
            let mut wal = path.as_ref().as_os_str().to_owned();
            wal.push("-wal");
            std::path::PathBuf::from(wal)
        });
        let backend = Self {
            pool,
            config,
            is_memory,
            wal_path,
            purge_truncate_owed: Arc::new(AtomicBool::new(false)),
            registries,
        };

        // Configure the connection
        backend.configure_connection()?;

        Ok(backend)
    }

    /// Initialize the database schema.
    ///
    /// This also loads any stored SearchParameter resources from the database
    /// into the registry.
    pub fn init_schema(&self) -> StorageResult<()> {
        let conn = self.get_connection()?;
        schema::initialize_schema(&conn)?;
        // Per-tenant registries build lazily on first access (each tenant's
        // stored params are read from storage then), so nothing to eagerly load.
        Ok(())
    }

    /// Drops every cached per-tenant registry so each tenant's stored-param
    /// overlay is re-read from storage on next access.
    ///
    /// This is the TTL-cache refresh (#235): storage is the source of truth, so
    /// a SearchParameter POSTed to a cluster-mate becomes visible on the next
    /// pass. Returns the number of cached tenant registries that were dropped.
    pub fn refresh_stored_search_parameters(&self) -> StorageResult<usize> {
        let n = self.registries.cached_tenant_count();
        self.registries.invalidate_all();
        Ok(n)
    }

    /// Returns a clone of the connection pool (cheap — pool is `Arc`-backed internally).
    pub(crate) fn pool(&self) -> Pool<SqliteConnectionManager> {
        self.pool.clone()
    }

    /// Get a connection from the pool.
    ///
    /// This is a **blocking** acquire: r2d2 parks the calling thread until a
    /// connection frees up or the pool's connection timeout expires. An
    /// `async fn` should therefore reach for [`Self::run_blocking`] rather than
    /// calling this directly — see that method's docs for why (#959).
    pub(crate) fn get_connection(
        &self,
    ) -> StorageResult<PooledConnection<SqliteConnectionManager>> {
        self.pool.get().map_err(|e| {
            crate::error::StorageError::Backend(crate::error::connection_failed("sqlite", &e))
        })
    }

    /// Runs a closure that only reads from a pooled SQLite connection on a
    /// blocking thread, off the async runtime. A closure that writes belongs
    /// in [`Self::run_blocking_to_completion`].
    ///
    /// # Why this exists (#959)
    ///
    /// `rusqlite` is a synchronous C library and r2d2's `pool.get()` is a
    /// *blocking* acquire. Every `async fn` in this backend that calls
    /// [`Self::get_connection`] and then queries therefore does both on a tokio
    /// worker thread. With the default pool (10 connections) and a large
    /// database, a handful of multi-second aggregate scans is enough to occupy
    /// every worker: the runtime then has no thread left to poll unrelated
    /// futures, so requests that touch no SQLite at all — the `/ui` dashboard
    /// being the case that surfaced this — are simply never polled and appear
    /// to hang.
    ///
    /// Both halves of the work must live inside the blocking task, and that is
    /// the whole point of this helper:
    ///
    /// * the **acquire**, because when the pool is exhausted `pool.get()` parks
    ///   the calling thread for up to r2d2's connection timeout (30s by
    ///   default). Parking a `spawn_blocking` thread is exactly what that pool
    ///   is for; parking a tokio worker starves the runtime.
    /// * the **query**, for the more obvious reason that a full-table
    ///   `COUNT(*)` over millions of rows is many seconds of uninterrupted
    ///   CPU/IO with no await point in it.
    ///
    /// Acquiring on the runtime and only then handing the connection to a
    /// blocking task would fix just half the problem, which is why the closure
    /// receives a `&rusqlite::Connection` instead of the caller passing one in.
    ///
    /// # Cancellation
    ///
    /// Dropping the returned future (client disconnect,
    /// `tokio::time::timeout`, an axum request timeout) interrupts the
    /// statement in progress, and the connection goes back to the pool once
    /// the closure has returned. The check is a progress handler on the
    /// connection, installed for the length of the closure and removed before
    /// the connection is returned: it runs on the blocking thread, so it can
    /// only ever stop this closure's statements, never those of the request
    /// that takes the connection next.
    ///
    /// It runs every few thousand virtual-machine steps. It does not stop Rust
    /// code between two statements, or a statement waiting for a lock, which
    /// `busy_timeout` bounds.
    ///
    /// A future dropped before its closure starts never runs it. A task parked
    /// in `pool.get()` goes on waiting, but hands the connection back as soon
    /// as it gets it.
    ///
    /// # Diagnostics
    ///
    /// The pool acquire is timed and logged at `debug` as `acquire_ms`. #959
    /// had to tell three superficially identical "it took 30 seconds" apart —
    /// an r2d2 acquire timeout, SQLite's `busy_timeout`, and the HTTP request
    /// timeout — and only the first of the three shows up in this number. One
    /// `Instant::now()` plus one `debug!` per call is negligible next to the
    /// query that follows it.
    pub(crate) async fn run_blocking<T, F>(&self, f: F) -> StorageResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&rusqlite::Connection) -> StorageResult<T> + Send + 'static,
    {
        self.run_blocking_with(OnDrop::Interrupt, f).await
    }

    /// [`Self::run_blocking`] for a closure that writes: dropping the returned
    /// future does not stop it.
    ///
    /// `spawn_blocking` work cannot be aborted, so the SQL keeps running to
    /// completion on the blocking thread and keeps holding its pooled
    /// connection until it does. The same holds for a future dropped while its
    /// task is still waiting in `pool.get()`: when a connection frees up the
    /// task acquires it and runs the closure with nobody left to read the
    /// result (#1827).
    pub(crate) async fn run_blocking_to_completion<T, F>(&self, f: F) -> StorageResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&rusqlite::Connection) -> StorageResult<T> + Send + 'static,
    {
        self.run_blocking_with(OnDrop::Finish, f).await
    }

    pub(super) async fn run_blocking_with<T, F>(&self, on_drop: OnDrop, f: F) -> StorageResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&rusqlite::Connection) -> StorageResult<T> + Send + 'static,
    {
        // `_caller` lives as long as this future, so dropping the future
        // closes `watch`.
        let (watch, _caller) = tokio::sync::oneshot::channel::<()>();
        let abandoned = move || on_drop == OnDrop::Interrupt && watch.is_closed();

        // Clone the pool handle (an `Arc` internally, so this is cheap) and let
        // the task own it: a spawned task must be `'static`, so capturing
        // `&self` is not an option.
        let pool = self.pool();

        let join = tokio::task::spawn_blocking(move || {
            if abandoned() {
                return Err(abandoned_error());
            }
            let started = std::time::Instant::now();
            // Deliberately the same error shape as `get_connection`: this
            // helper changes where the work runs, never what a failure looks
            // like to callers.
            let conn = pool.get().map_err(|e| {
                crate::error::StorageError::Backend(crate::error::connection_failed("sqlite", &e))
            });
            tracing::debug!(
                acquire_ms = started.elapsed().as_millis() as u64,
                acquired = conn.is_ok(),
                "sqlite pool acquire (blocking task)"
            );
            // Bind before borrowing: `&conn?` would make the `?` target type
            // ambiguous, so the deref coercion from `PooledConnection` to
            // `&rusqlite::Connection` never gets a chance to apply.
            let conn = conn?;
            if abandoned() {
                return Err(abandoned_error());
            }
            let conn = WatchedConnection::new(conn, abandoned, None);
            f(&conn)
        })
        .await;

        // A `JoinError` means the blocking closure panicked or the runtime is
        // shutting down. Neither is a SQLite failure, so it maps to `Internal`
        // rather than to `ConnectionFailed`, matching how the other
        // "should not happen" paths in this file are reported.
        join.map_err(|e| {
            crate::error::StorageError::Backend(BackendError::Internal {
                backend_name: "sqlite".to_string(),
                message: format!("Blocking SQLite task failed to complete: {}", e),
                source: None,
            })
        })?
    }

    /// Runs a background loop's closure on a blocking thread and gives up the
    /// tick when the pool stays busy: `Ok(None)` when every pooled connection
    /// is still checked out after [`BACKGROUND_ACQUIRE_TIMEOUT`] (#3775).
    ///
    /// A loop that polls on a timer has nothing to gain from the pool's full
    /// connection timeout: its next tick asks again. The skipped tick is
    /// logged at `debug`. A pool that cannot open a connection is still an
    /// error, in the shape of [`Self::get_connection`]'s.
    ///
    /// `on_drop` is as in [`Self::run_blocking`] and
    /// [`Self::run_blocking_to_completion`]. The in-memory database stays on
    /// the calling thread with the pool's own timeout, as in
    /// [`Self::run_read`].
    pub(super) async fn run_background<T, F>(
        &self,
        on_drop: OnDrop,
        f: F,
    ) -> StorageResult<Option<T>>
    where
        T: Send + 'static,
        F: FnOnce(&rusqlite::Connection) -> StorageResult<T> + Send + 'static,
    {
        if self.is_memory {
            let conn = self.get_connection()?;
            return f(&conn).map(Some);
        }

        let (watch, _caller) = tokio::sync::oneshot::channel::<()>();
        let abandoned = move || on_drop == OnDrop::Interrupt && watch.is_closed();
        let pool = self.pool();

        let join = tokio::task::spawn_blocking(move || {
            if abandoned() {
                return Err(abandoned_error());
            }
            let conn = match pool.get_timeout(BACKGROUND_ACQUIRE_TIMEOUT) {
                Ok(conn) => conn,
                // A full pool with nothing idle is busy. One below its size
                // failed to open a connection.
                Err(e) if pool.state().connections >= pool.max_size() => {
                    tracing::debug!(
                        error = %e,
                        waited_ms = BACKGROUND_ACQUIRE_TIMEOUT.as_millis() as u64,
                        "sqlite pool busy; background work skips this tick"
                    );
                    return Ok(None);
                }
                Err(e) => {
                    return Err(crate::error::StorageError::Backend(
                        crate::error::connection_failed("sqlite", &e),
                    ));
                }
            };
            if abandoned() {
                return Err(abandoned_error());
            }
            let conn = WatchedConnection::new(conn, abandoned, None);
            f(&conn).map(Some)
        })
        .await;

        join.map_err(|e| {
            crate::error::StorageError::Backend(BackendError::Internal {
                backend_name: "sqlite".to_string(),
                message: format!("Blocking SQLite task failed to complete: {}", e),
                source: None,
            })
        })?
    }

    /// Runs a point read: on a blocking thread through [`Self::run_blocking`],
    /// except on the in-memory database, where it stays on the calling thread.
    ///
    /// The in-memory database is opened with a shared cache, which locks per
    /// table and answers a conflicting statement at once with
    /// `SQLITE_LOCKED_SHAREDCACHE`; `busy_timeout` does not apply to that code.
    /// Awaiting a blocking task between a request's read and its write lets
    /// another task's read start and overlap that write, which then fails, so
    /// these reads do not yield there (#3129).
    pub(crate) async fn run_read<T, F>(&self, f: F) -> StorageResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&rusqlite::Connection) -> StorageResult<T> + Send + 'static,
    {
        if self.is_memory {
            let conn = self.get_connection()?;
            return f(&conn);
        }
        self.run_blocking(f).await
    }

    /// The per-tenant registry container (shared with a co-located ES backend).
    pub fn tenant_registries(&self) -> &Arc<TenantSearchRegistries> {
        &self.registries
    }

    /// The shared base registry (embedded + spec + custom), tenant-independent.
    pub(crate) fn base_registry(&self) -> &Arc<RwLock<SearchParameterRegistry>> {
        self.registries.base()
    }

    /// The registry for a tenant (base + that tenant's stored overlay).
    pub(crate) fn tenant_registry(&self, tenant_id: &str) -> Arc<RwLock<SearchParameterRegistry>> {
        self.registries.for_tenant(tenant_id)
    }

    /// A value extractor over a tenant's registry, for indexing that tenant's
    /// resources.
    pub(crate) fn tenant_extractor(&self, tenant_id: &str) -> SearchParameterExtractor {
        SearchParameterExtractor::new(self.tenant_registry(tenant_id), self.config.fhir_version)
    }

    /// Configure connection settings.
    fn configure_connection(&self) -> StorageResult<()> {
        let conn = self.get_connection()?;

        conn.busy_timeout(std::time::Duration::from_millis(
            self.config.busy_timeout_ms as u64,
        ))
        .map_err(|e| {
            crate::error::StorageError::Backend(BackendError::Internal {
                backend_name: "sqlite".to_string(),
                message: format!("Failed to set busy timeout: {}", e),
                source: None,
            })
        })?;

        if self.config.enable_foreign_keys {
            conn.execute("PRAGMA foreign_keys = ON", []).map_err(|e| {
                crate::error::StorageError::Backend(BackendError::Internal {
                    backend_name: "sqlite".to_string(),
                    message: format!("Failed to enable foreign keys: {}", e),
                    source: None,
                })
            })?;
        }

        if self.config.enable_wal && !self.is_memory {
            // PRAGMA journal_mode returns a result, so we use query_row instead of execute
            conn.query_row("PRAGMA journal_mode = WAL", [], |_row| Ok(()))
                .map_err(|e| {
                    crate::error::StorageError::Backend(BackendError::Internal {
                        backend_name: "sqlite".to_string(),
                        message: format!("Failed to enable WAL mode: {}", e),
                        source: None,
                    })
                })?;
        }

        Ok(())
    }

    /// The `-wal` file of a file database, `None` in memory.
    pub(super) fn wal_path(&self) -> Option<&std::path::Path> {
        self.wal_path.as_deref()
    }

    /// Whether a tenant purge still waits for a checkpoint to truncate the
    /// `-wal` file (#3667).
    pub(super) fn purge_truncate_owed(&self) -> &Arc<AtomicBool> {
        &self.purge_truncate_owed
    }

    /// Returns whether this is an in-memory database.
    pub fn is_memory(&self) -> bool {
        self.is_memory
    }

    /// Returns the backend configuration.
    pub fn config(&self) -> &SqliteBackendConfig {
        &self.config
    }

    /// Returns whether search indexing is offloaded to a secondary backend.
    pub fn is_search_offloaded(&self) -> bool {
        self.config.search_offloaded
    }

    /// Sets the search offloaded flag.
    ///
    /// When set to true, the SQLite backend will skip populating the
    /// `search_index` and `resource_fts` tables, as search is handled
    /// by a secondary backend (e.g., Elasticsearch).
    pub fn set_search_offloaded(&mut self, offloaded: bool) {
        self.config.search_offloaded = offloaded;
    }
}

/// Connection wrapper for SQLite.
#[allow(dead_code)]
pub struct SqliteConnection(pub(crate) PooledConnection<SqliteConnectionManager>);

impl Debug for SqliteConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteConnection").finish()
    }
}

#[async_trait]
impl Backend for SqliteBackend {
    type Connection = SqliteConnection;

    fn kind(&self) -> BackendKind {
        BackendKind::Sqlite
    }

    fn name(&self) -> &'static str {
        "sqlite"
    }

    fn supports(&self, capability: BackendCapability) -> bool {
        Self::declared_capabilities().contains(&capability)
    }

    fn capabilities(&self) -> Vec<BackendCapability> {
        Self::declared_capabilities()
    }

    async fn acquire(&self) -> Result<Self::Connection, BackendError> {
        let conn = self
            .pool
            .get()
            .map_err(|e| crate::error::connection_failed("sqlite", &e))?;
        Ok(SqliteConnection(conn))
    }

    async fn release(&self, _conn: Self::Connection) {
        // Connection is automatically returned to pool when dropped
    }

    async fn health_check(&self) -> Result<(), BackendError> {
        let conn = self
            .get_connection()
            .map_err(|_| BackendError::Unavailable {
                backend_name: "sqlite".to_string(),
                message: "Failed to get connection".to_string(),
            })?;
        // A failing constant `SELECT 1` means the backend is unreachable/broken,
        // not a bad query — surface it as a retryable `Unavailable` (503) rather
        // than an `Internal` (500) so a down backend reads as "try again", and
        // so the readiness probe classifies it correctly.
        conn.query_row("SELECT 1", [], |_| Ok(()))
            .map_err(|e| crate::error::health_check_unavailable("sqlite", &e))?;
        Ok(())
    }

    async fn initialize(&self) -> Result<(), BackendError> {
        self.init_schema().map_err(|e| BackendError::Internal {
            backend_name: "sqlite".to_string(),
            message: format!("Failed to initialize schema: {}", e),
            source: None,
        })
    }

    async fn migrate(&self) -> Result<(), BackendError> {
        // Schema migrations are handled by initialize_schema
        self.init_schema().map_err(|e| BackendError::Internal {
            backend_name: "sqlite".to_string(),
            message: format!("Failed to run migrations: {}", e),
            source: None,
        })
    }
}

// ============================================================================
// SearchCapabilityProvider Implementation
// ============================================================================

use crate::core::capabilities::{
    GlobalSearchCapabilities, ResourceSearchCapabilities, SearchCapabilityProvider,
};
use crate::types::{
    IncludeCapability, PaginationCapability, ResultModeCapability, SearchParamFullCapability,
    SearchParamType, SpecialSearchParam,
};

impl SearchCapabilityProvider for SqliteBackend {
    fn resource_search_capabilities(
        &self,
        resource_type: &str,
    ) -> Option<ResourceSearchCapabilities> {
        // Get active parameters for this resource type from the registry
        let params = {
            let registry = self.base_registry().read();
            registry.get_active_params(resource_type)
        };

        if params.is_empty() {
            // Also check if there are Resource-level params
            let common_params = {
                let registry = self.base_registry().read();
                registry.get_active_params("Resource")
            };
            if common_params.is_empty() {
                return None;
            }
        }

        // Build search parameter capabilities from the registry
        let mut search_params = Vec::new();
        for param in &params {
            let mut cap = SearchParamFullCapability::new(&param.code, param.param_type)
                .with_definition(&param.url);

            // Add modifiers based on parameter type
            let modifiers = Self::modifiers_for_type(param.param_type);
            cap = cap.with_modifiers(modifiers);

            // Add target types for reference parameters
            if let Some(ref targets) = param.target {
                cap = cap.with_targets(targets.iter().map(|s| s.as_str()));
            }

            search_params.push(cap);
        }

        // Add common Resource-level parameters
        let common_params = {
            let registry = self.base_registry().read();
            registry.get_active_params("Resource")
        };
        for param in &common_params {
            if !search_params.iter().any(|p| p.name == param.code) {
                let mut cap = SearchParamFullCapability::new(&param.code, param.param_type)
                    .with_definition(&param.url);
                cap = cap.with_modifiers(Self::modifiers_for_type(param.param_type));
                search_params.push(cap);
            }
        }

        Some(
            ResourceSearchCapabilities::new(resource_type)
                .with_special_params(vec![
                    SpecialSearchParam::Id,
                    SpecialSearchParam::LastUpdated,
                    SpecialSearchParam::Tag,
                    SpecialSearchParam::Profile,
                    SpecialSearchParam::Security,
                ])
                .with_include_capabilities(vec![
                    IncludeCapability::Include,
                    IncludeCapability::Revinclude,
                ])
                .with_pagination_capabilities(vec![
                    PaginationCapability::Count,
                    PaginationCapability::Offset,
                    PaginationCapability::Cursor,
                    PaginationCapability::MaxPageSize(1000),
                    PaginationCapability::DefaultPageSize(20),
                ])
                .with_result_mode_capabilities(vec![
                    ResultModeCapability::Total,
                    ResultModeCapability::TotalNone,
                    ResultModeCapability::TotalAccurate,
                    ResultModeCapability::SummaryCount,
                ])
                .with_param_list(search_params),
        )
    }

    fn global_search_capabilities(&self) -> GlobalSearchCapabilities {
        GlobalSearchCapabilities::new()
            .with_special_params(vec![
                SpecialSearchParam::Id,
                SpecialSearchParam::LastUpdated,
                SpecialSearchParam::Tag,
                SpecialSearchParam::Profile,
                SpecialSearchParam::Security,
            ])
            .with_pagination(vec![
                PaginationCapability::Count,
                PaginationCapability::Offset,
                PaginationCapability::Cursor,
                PaginationCapability::MaxPageSize(1000),
                PaginationCapability::DefaultPageSize(20),
            ])
            .with_system_search()
    }
}

impl SqliteBackend {
    /// Returns supported modifiers for a parameter type.
    pub(super) fn modifiers_for_type(param_type: SearchParamType) -> Vec<&'static str> {
        match param_type {
            SearchParamType::String => vec!["exact", "contains", "text", "missing"],
            // `not-in` is intentionally omitted: the SQLite backend returns 501
            // for it (negated value-set filtering is unimplemented), so it must
            // not be advertised. `text-advanced` is implemented by the token
            // handler and was previously under-advertised.
            SearchParamType::Token => vec![
                "not",
                "text",
                "in",
                "of-type",
                "code-text",
                "text-advanced",
                "missing",
            ],
            SearchParamType::Reference => vec![
                "identifier",
                "contains",
                "text",
                "code-text",
                "below",
                "above",
                "missing",
            ],
            SearchParamType::Date => vec!["missing"],
            SearchParamType::Number => vec!["missing"],
            SearchParamType::Quantity => vec!["missing"],
            SearchParamType::Uri => vec!["contains", "below", "above", "missing"],
            SearchParamType::Composite | SearchParamType::Special => vec![],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A read cut short yields no overlay at all, so a truncated one is never
    /// cached; a row that merely does not decode is still skipped.
    #[test]
    fn stored_search_params_cut_short_are_an_error() {
        let interrupted = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_INTERRUPT),
            None,
        );
        let rows = vec![Ok(b"{}".to_vec()), Err(interrupted)];
        let cut_short =
            parse_stored_search_params(rows.into_iter(), FhirVersion::default()).unwrap_err();
        assert_eq!(
            cut_short.sqlite_error_code(),
            Some(rusqlite::ErrorCode::OperationInterrupted)
        );

        let undecodable =
            rusqlite::Error::InvalidColumnType(0, "data".to_string(), rusqlite::types::Type::Null);
        let rows = vec![Err(undecodable), Ok(b"{}".to_vec())];
        let defs = parse_stored_search_params(rows.into_iter(), FhirVersion::default()).unwrap();
        assert!(defs.is_empty());
    }

    /// The limit in force on the database `conn` is connected to, in bytes.
    /// A negative value asks SQLite for the limit without changing it.
    fn memory_size_limit(conn: &rusqlite::Connection) -> i64 {
        let mut limit = -1;
        conn.file_control(
            Some(rusqlite::MAIN_DB),
            rusqlite::FileControl::SizeLimit(&mut limit),
        )
        .unwrap();
        limit
    }

    /// Inserts 1 MiB rows until one fails or `rows` are in.
    fn fill_mib(backend: &SqliteBackend, rows: usize) -> Result<(), rusqlite::Error> {
        let conn = backend.get_connection().unwrap();
        conn.execute_batch("CREATE TABLE IF NOT EXISTS cap_probe(x BLOB)")?;
        for _ in 0..rows {
            conn.execute("INSERT INTO cap_probe VALUES (zeroblob(1048576))", [])?;
        }
        Ok(())
    }

    /// The in-memory database is on the `memdb` VFS, which stops it at 1 GiB
    /// unless told otherwise. `memory_max_mb` moves that limit for the
    /// database, so every pooled connection has it.
    #[test]
    fn memory_max_mb_sets_the_limit_of_the_in_memory_database() {
        let default = SqliteBackend::in_memory().unwrap();
        assert_eq!(
            memory_size_limit(&default.get_connection().unwrap()),
            1024 * 1024 * 1024,
            "SQLite's own limit"
        );

        let raised = SqliteBackend::with_config(
            ":memory:",
            SqliteBackendConfig {
                memory_max_mb: Some(4096),
                ..Default::default()
            },
        )
        .unwrap();
        let first = raised.get_connection().unwrap();
        let second = raised.get_connection().unwrap();
        assert_eq!(memory_size_limit(&first), 4096 * 1024 * 1024);
        assert_eq!(memory_size_limit(&second), 4096 * 1024 * 1024);
    }

    /// A write past the limit fails with `SQLITE_FULL`; under it, it succeeds.
    #[test]
    fn a_write_past_memory_max_mb_is_refused() {
        let small = SqliteBackend::with_config(
            ":memory:",
            SqliteBackendConfig {
                memory_max_mb: Some(8),
                ..Default::default()
            },
        )
        .unwrap();
        let refused = fill_mib(&small, 16).unwrap_err();
        assert_eq!(
            refused.sqlite_error_code(),
            Some(rusqlite::ErrorCode::DiskFull),
            "{refused}"
        );

        let roomy = SqliteBackend::with_config(
            ":memory:",
            SqliteBackendConfig {
                memory_max_mb: Some(64),
                ..Default::default()
            },
        )
        .unwrap();
        fill_mib(&roomy, 16).unwrap();
    }

    #[test]
    fn memory_max_mb_env_value_parsing() {
        assert_eq!(parse_memory_max_mb(Some("4096")), Some(4096));
        assert_eq!(parse_memory_max_mb(Some(" 2048 ")), Some(2048));
        for unset in [None, Some(""), Some("0"), Some("-1"), Some("4g")] {
            assert_eq!(parse_memory_max_mb(unset), None, "{unset:?}");
        }
    }

    #[test]
    fn test_in_memory_backend() {
        let backend = SqliteBackend::in_memory().unwrap();
        assert!(backend.is_memory());
        assert_eq!(backend.name(), "sqlite");
        assert_eq!(backend.kind(), BackendKind::Sqlite);
    }

    #[test]
    fn test_backend_initialization() {
        let backend = SqliteBackend::in_memory().unwrap();
        backend.init_schema().unwrap();
        backend.init_schema().unwrap(); // Should be idempotent
    }

    #[test]
    fn file_backend_uses_synchronous_normal_under_wal() {
        // NORMAL is only crash-safe paired with WAL, so this rides on a real
        // file-backed (WAL) backend rather than the in-memory one, whose
        // connections never fsync anyway (#947).
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sync.db");
        let backend = SqliteBackend::with_config(&path, SqliteBackendConfig::default()).unwrap();
        backend.init_schema().unwrap();

        let conn = backend.get_connection().unwrap();
        let journal: String = conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            journal.to_lowercase(),
            "wal",
            "file backend should be in WAL"
        );
        // synchronous: 0=OFF, 1=NORMAL, 2=FULL, 3=EXTRA.
        let synchronous: i64 = conn
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            synchronous, 1,
            "a WAL file backend should use synchronous=NORMAL"
        );
    }

    #[cfg(unix)]
    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// #3526: a database file the backend creates is owner-only, and so is
    /// the WAL file SQLite creates next to it.
    #[cfg(unix)]
    #[test]
    fn a_created_database_file_and_its_wal_are_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("private.db");
        let backend = SqliteBackend::open(&path).unwrap();
        backend.init_schema().unwrap();

        assert_eq!(mode_of(&path), 0o600);
        let wal = dir.path().join("private.db-wal");
        assert!(wal.exists(), "a WAL file backend should have a -wal file");
        assert_eq!(mode_of(&wal), 0o600);
        let shm = dir.path().join("private.db-shm");
        if shm.exists() {
            assert_eq!(mode_of(&shm), 0o600);
        }
    }

    /// #3526: a database file that already exists keeps its mode.
    #[cfg(unix)]
    #[test]
    fn an_existing_database_file_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("existing.db");
        std::fs::File::create(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let backend = SqliteBackend::open(&path).unwrap();
        backend.init_schema().unwrap();

        assert_eq!(mode_of(&path), 0o644);
    }

    /// #2365: `init_schema`, the entry point every SQLite start goes through,
    /// refuses a database that records a newer `schema_version`, names the
    /// database, and leaves the recorded version alone.
    #[test]
    fn init_schema_refuses_a_newer_schema_version_and_names_the_database() {
        let newer = schema::SCHEMA_VERSION + 1;
        let set_newer = |backend: &SqliteBackend| {
            let conn = backend.get_connection().unwrap();
            conn.execute("UPDATE schema_version SET version = ?1", [newer])
                .unwrap();
        };
        let stored = |backend: &SqliteBackend| -> i32 {
            let conn = backend.get_connection().unwrap();
            conn.query_row("SELECT version FROM schema_version", [], |r| r.get(0))
                .unwrap()
        };

        // A database file written by a "newer" build, opened by this one. The
        // assertion is on the file name, not the full path, because
        // `sqlite3_db_filename` normalises the path on Windows.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("newer.db");
        {
            let backend =
                SqliteBackend::with_config(&path, SqliteBackendConfig::default()).unwrap();
            backend.init_schema().unwrap();
            set_newer(&backend);
        }
        let backend = SqliteBackend::with_config(&path, SqliteBackendConfig::default()).unwrap();
        let err = backend
            .init_schema()
            .expect_err("a newer database must be refused");
        let message = match err {
            crate::error::StorageError::Backend(BackendError::Internal {
                backend_name,
                message,
                ..
            }) => {
                assert_eq!(backend_name, "sqlite");
                message
            }
            other => panic!("expected BackendError::Internal, got {other:?}"),
        };
        assert!(message.contains("SQLite database '"), "{message}");
        assert!(message.contains("newer.db'"), "{message}");
        assert!(
            message.contains(&format!("has schema_version {newer}")),
            "{message}"
        );
        assert!(!message.contains(":memory:"), "{message}");
        assert_eq!(
            stored(&backend),
            newer,
            "the stored version must not change"
        );

        // An in-memory database has no file; `conn.path()` is empty for the
        // shared-cache URI, so it is labelled `:memory:`.
        let backend = SqliteBackend::in_memory().unwrap();
        backend.init_schema().unwrap();
        set_newer(&backend);
        let err = backend
            .init_schema()
            .expect_err("a newer in-memory database must be refused");
        assert!(
            err.to_string().contains("SQLite database ':memory:'"),
            "{err}"
        );
        assert_eq!(stored(&backend), newer);
    }

    #[test]
    fn test_backend_capabilities() {
        let backend = SqliteBackend::in_memory().unwrap();

        assert!(backend.supports(BackendCapability::Crud));
        assert!(backend.supports(BackendCapability::BasicSearch));
        assert!(backend.supports(BackendCapability::Transactions));
        assert!(backend.supports(BackendCapability::BulkExport));
        assert!(backend.supports(BackendCapability::BulkSubmitIngest));
        assert!(backend.supports(BackendCapability::BulkSubmitRestWorker));
        // FullTextSearch is now implemented (tenant-scoped `resource_fts`); the
        // other newly-declared capabilities are verified against the golden list
        // in `tests/backend_capability_contract.rs`.
        assert!(backend.supports(BackendCapability::FullTextSearch));
        assert!(backend.supports(BackendCapability::QuantitySearch));
        assert!(backend.supports(BackendCapability::CursorPagination));
        assert!(backend.supports(BackendCapability::InDbSofRunner));
        // Never a tenant-isolation topology beyond shared-schema (#369).
        assert!(!backend.supports(BackendCapability::SchemaPerTenant));
        assert!(!backend.supports(BackendCapability::DatabasePerTenant));
    }

    /// A pool that cannot open its first connection fails with the fixed
    /// client text; the r2d2 error, which names the database file, is logged.
    #[test]
    #[tracing_test::traced_test]
    fn test_pool_build_failure_leaves_the_path_to_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("no-such-directory").join("secret.db");
        let config = SqliteBackendConfig {
            connection_timeout_ms: 500,
            ..Default::default()
        };

        let Err(err) = SqliteBackend::with_config(&path, config) else {
            panic!("a database in a missing directory must not open");
        };
        match err {
            crate::error::StorageError::Backend(BackendError::ConnectionFailed {
                backend_name,
                message,
            }) => {
                assert_eq!(backend_name, "sqlite");
                assert_eq!(
                    message,
                    "the database could not be reached; retry the request"
                );
            }
            other => panic!("expected ConnectionFailed, got {other:?}"),
        }
        assert!(logs_contain("backend connection could not be obtained"));
        // #3526: on Unix the file is created before the pool is built, and
        // that failure names the path in the log too, not in the message.
        #[cfg(unix)]
        assert!(logs_contain("create database file"));
    }

    #[tokio::test]
    async fn test_health_check() {
        let backend = SqliteBackend::in_memory().unwrap();
        backend.init_schema().unwrap();
        assert!(backend.health_check().await.is_ok());
    }

    #[tokio::test]
    async fn test_acquire_release() {
        let backend = SqliteBackend::in_memory().unwrap();
        let conn = backend.acquire().await.unwrap();
        backend.release(conn).await;
    }

    #[test]
    fn test_search_capability_provider_patient() {
        let backend = SqliteBackend::in_memory().unwrap();

        // Get capabilities for Patient resource type
        let caps = backend.resource_search_capabilities("Patient");
        assert!(caps.is_some(), "Should have capabilities for Patient");

        let caps = caps.unwrap();
        assert_eq!(caps.resource_type, "Patient");

        // Should have common special parameters
        assert!(caps.supports_special(SpecialSearchParam::Id));
        assert!(caps.supports_special(SpecialSearchParam::LastUpdated));

        // Should support includes
        assert!(caps.supports_include(IncludeCapability::Include));
        assert!(caps.supports_include(IncludeCapability::Revinclude));

        // Should have search parameters from the registry
        // The exact set depends on what's loaded from R4 parameters
        assert!(
            !caps.search_params.is_empty(),
            "Should have search parameters"
        );
    }

    #[test]
    fn test_global_search_capabilities() {
        let backend = SqliteBackend::in_memory().unwrap();

        let global = backend.global_search_capabilities();

        // Should have common special parameters
        assert!(
            global
                .common_special_params
                .contains(&SpecialSearchParam::Id)
        );
        assert!(
            global
                .common_special_params
                .contains(&SpecialSearchParam::LastUpdated)
        );

        // Should support system search
        assert!(global.supports_system_search);

        // Should have pagination capabilities
        assert!(!global.common_pagination_capabilities.is_empty());
    }

    #[test]
    fn test_modifiers_for_type() {
        // String modifiers
        let string_mods = SqliteBackend::modifiers_for_type(SearchParamType::String);
        assert!(string_mods.contains(&"exact"));
        assert!(string_mods.contains(&"contains"));
        assert!(string_mods.contains(&"text"));
        assert!(string_mods.contains(&"missing"));

        // Token modifiers
        let token_mods = SqliteBackend::modifiers_for_type(SearchParamType::Token);
        assert!(token_mods.contains(&"not"));
        assert!(token_mods.contains(&"text"));
        assert!(token_mods.contains(&"of-type"));
        // `:code` is a non-spec modifier and must not be advertised.
        assert!(!token_mods.contains(&"code"));
        assert!(token_mods.contains(&"text-advanced"));
        // `not-in` returns 501, so it must not be advertised as supported.
        assert!(!token_mods.contains(&"not-in"));

        // Reference modifiers
        let ref_mods = SqliteBackend::modifiers_for_type(SearchParamType::Reference);
        assert!(ref_mods.contains(&"identifier"));

        // URI modifiers
        let uri_mods = SqliteBackend::modifiers_for_type(SearchParamType::Uri);
        assert!(uri_mods.contains(&"below"));
        assert!(uri_mods.contains(&"above"));

        // FHIR excludes composite/combination parameters from `:missing`.
        assert!(SqliteBackend::modifiers_for_type(SearchParamType::Composite).is_empty());
        assert!(SqliteBackend::modifiers_for_type(SearchParamType::Special).is_empty());
    }
}
