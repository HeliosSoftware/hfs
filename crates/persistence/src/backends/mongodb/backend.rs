//! MongoDB backend implementation.

use std::fmt::Debug;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use mongodb::{
    Client, Database,
    bson::doc,
    event::{EventHandler, sdam::SdamEvent},
    options::ClientOptions,
};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use tokio::sync::OnceCell;

use helios_fhir::FhirVersion;

use super::missing_index_builder::MissingIndexBuilder;
use super::search_index_builder::{BuildOutcome, IndexBuildMode, SearchIndexBuilder};
use crate::core::{Backend, BackendCapability, BackendKind};
use crate::error::{BackendError, StorageError, StorageResult, classify_mongodb_error};
use crate::search::{
    SearchParameterDefinition, SearchParameterExtractor, SearchParameterLoader,
    SearchParameterRegistry, TenantSearchRegistries,
};

/// Sync in-memory cache of each tenant's stored active SearchParameter
/// definitions. MongoDB queries are async but the registry loader must be sync,
/// so async paths populate this map and the loader reads it.
type StoredByTenant =
    Arc<RwLock<std::collections::HashMap<String, Vec<SearchParameterDefinition>>>>;

/// Per `(tenant, type)`: the fingerprint the last `:missing=true` probe ran
/// under and which parameters it found fresh (#1999), shared by every clone
/// of the backend.
type MissingMetaFresh = Arc<
    parking_lot::RwLock<
        std::collections::HashMap<
            (String, String),
            (String, super::missing_fingerprint::MissingFreshness),
        >,
    >,
>;

use super::schema;

/// Builds a MongoDB client from a backend configuration.
///
/// Standalone (rather than a `&self` method) so both [`MongoBackend`] and the
/// in-DB SOF runner can initialise the shared client cell from a cloned config.
///
/// `sdam_event_handler` receives the client's topology (SDAM) events. Every
/// caller that initialises a backend's shared client cell passes that backend's
/// [`MongoBackend::topology_event_handler`], so the client reports to the
/// backend's write-topology memo whichever of them builds it first (#2411).
/// `None` registers no handler.
pub(crate) async fn connect_client(
    config: &MongoBackendConfig,
    sdam_event_handler: Option<EventHandler<SdamEvent>>,
) -> StorageResult<Client> {
    connect_client_with_stats(config, sdam_event_handler, None).await
}

/// Like [`connect_client`], but also registers a CMAP handler feeding `stats`
/// and records the effective `maxPoolSize` in it (#2284). The backend's own
/// [`MongoBackend::get_client`] uses this; collaborators that clone only the
/// config call [`connect_client`] and get an uninstrumented client if they
/// win the race to initialise the shared cell.
pub(crate) async fn connect_client_with_stats(
    config: &MongoBackendConfig,
    sdam_event_handler: Option<EventHandler<SdamEvent>>,
    stats: Option<&Arc<super::pool_stats::MongoPoolStats>>,
) -> StorageResult<Client> {
    let mut client_options = ClientOptions::parse(&config.connection_string)
        .await
        .map_err(|e| {
            StorageError::Backend(BackendError::InvalidConfiguration {
                backend_name: "mongodb".to_string(),
                message: format!("the MongoDB connection string could not be parsed: {e}"),
            })
        })?;

    apply_client_option_defaults(&mut client_options, config);
    // Topology events (#2411): the backend's handler forgets its kept
    // transactional `hello` answer when a server's type changes.
    client_options.sdam_event_handler = sdam_event_handler;
    if let Some(stats) = stats {
        stats.set_max_size(
            client_options
                .max_pool_size
                .unwrap_or_else(default_max_connections),
        );
        client_options.cmap_event_handler = Some(stats.event_handler());
    }

    Client::with_options(client_options).map_err(|e| {
        StorageError::Backend(BackendError::Internal {
            backend_name: "mongodb".to_string(),
            message: format!("Failed to create MongoDB client: {}", e),
            source: None,
        })
    })
}

/// Resolves the driver options HFS manages, in precedence order: an explicit
/// `HFS_MONGODB_*` setting in `config`, then the option already parsed from the
/// connection URI, then the HFS default. `max_idle_time` has no variable, so
/// the URI wins and [`MAX_CONNECTION_IDLE_TIME`] is the fallback.
pub(crate) fn apply_client_option_defaults(
    options: &mut ClientOptions,
    config: &MongoBackendConfig,
) {
    options.max_pool_size = config
        .max_connections
        .or(options.max_pool_size)
        .or(Some(default_max_connections()));
    options.connect_timeout = config
        .connect_timeout_ms
        .map(Duration::from_millis)
        .or(options.connect_timeout)
        .or(Some(Duration::from_millis(default_connect_timeout_ms())));
    options.app_name = config
        .app_name
        .clone()
        .or_else(|| options.app_name.take())
        .or_else(|| Some(default_app_name()));
    // Fail fast when no healthy server can be selected. `connect_timeout`
    // only covers new TCP handshakes; this caps requests once server
    // monitoring has marked the server unavailable.
    options.server_selection_timeout = config
        .server_selection_timeout_ms
        .map(Duration::from_millis)
        .or(options.server_selection_timeout)
        .or(Some(Duration::from_millis(
            default_server_selection_timeout_ms(),
        )));
    // Recycle idle connections so stale ones (e.g. silently dropped by a
    // NAT/firewall on a long-lived network path) are not handed out.
    options.max_idle_time = options.max_idle_time.or(Some(MAX_CONNECTION_IDLE_TIME));
}

/// True when fewer than [`MIN_POOL_HEADROOM`] pooled connections remain for
/// everything else once `bulk_writers` concurrent bulk writers hold theirs.
pub(crate) fn bulk_pool_headroom_low(pool_size: u32, bulk_writers: usize) -> bool {
    (pool_size as usize).saturating_sub(bulk_writers) < MIN_POOL_HEADROOM
}

/// Connections that should stay free for reads, searches and transactions
/// while bulk writers run.
const MIN_POOL_HEADROOM: usize = 4;

/// Connections idle longer than this are closed rather than reused, so a
/// connection silently dropped by a NAT/firewall is never handed to a request.
const MAX_CONNECTION_IDLE_TIME: Duration = Duration::from_secs(60);

/// MongoDB backend for FHIR resource storage.
///
/// The Phase 4 implementation provides backend wiring, schema bootstrap,
/// core ResourceStorage behavior for CRUD/count + tenant isolation,
/// [`crate::core::VersionedStorage`] support, and history providers.
///
/// Basic search and conditional create/update/delete are available.
/// Composite search parameters are served via a grouped
/// `(resource_id, composite_group)` pair check (#1206); forward/reverse
/// chains remain unsupported.
/// Cheap to clone: every field is a shared handle, so clones share the
/// client, the registries, the gates and the lazily built extraction pool.
/// The bulk-submit stream driver clones it into its batch writer tasks.
#[derive(Clone)]
pub struct MongoBackend {
    /// Bounded index-row observations used only to choose query execution order.
    pub(super) probe_cache: super::probe_cache::ProbeCache,
    /// Per-tenant cache of the `tuple_code` completeness marker.
    pub(super) composite_marker_cache: Arc<super::composite_layout::MarkerCache>,
    /// The background `tuple_code` coverage checks running on this instance
    /// (#3438), shared by every clone so one tenant is checked once at a time.
    pub(super) composite_coverage_checks: Arc<super::composite_layout::CoverageChecks>,
    /// The Bulk Data Submit writes of each manifest that are running on this
    /// instance (see [`super::bulk_submit::ManifestWritesInFlight`], #2310).
    /// Shared (`Arc`) so the clones the bulk-submit stream driver hands its
    /// batch writer tasks register their writes where the lease keeper looks.
    pub(super) manifest_writes: Arc<super::bulk_submit::ManifestWritesInFlight>,
    /// Serializes `claim_next_manifest` calls within this backend instance so
    /// concurrent local workers do not race between reading busy tenants and
    /// scanning candidates.
    pub(super) submit_claim_lock: Arc<tokio::sync::Mutex<()>>,
    /// Whether this backend instance has ensured the `bulk_submit_locks`
    /// sentinel document exists, avoiding redundant `E11000` inserts on
    /// contended spins.
    pub(super) submit_claim_lock_seeded: Arc<std::sync::atomic::AtomicBool>,
    config: MongoBackendConfig,
    /// Lazily initialized MongoDB client. MongoDB clients own their connection
    /// pools, so each backend instance must reuse one client. Wrapped in an
    /// `Arc` so the in-DB SOF runner can share the same pooled client (it is
    /// constructed from `&self` but outlives the borrow).
    client: Arc<OnceCell<Client>>,
    /// Pool counters fed by the client's CMAP handler (#2284).
    pool_stats: Arc<super::pool_stats::MongoPoolStats>,
    /// Per-tenant search parameter registries (shared base + per-tenant overlay).
    registries: Arc<TenantSearchRegistries>,
    /// Sync cache of each tenant's stored params, read by the registry loader.
    stored_by_tenant: StoredByTenant,
    /// Publishes the post-boot `search_index` build's outcome once, from the
    /// task `init_schema` spawns. `None` until that task finishes.
    search_index_rx: tokio::sync::watch::Receiver<Option<BuildOutcome>>,
    /// Verified pre-generation-7 value indexes. Published independently of
    /// the new date-end build so existing query plans remain available.
    existing_search_indexes_ready: Arc<std::sync::atomic::AtomicBool>,
    /// What the last inspection found of the tuple indexes (#3438): whether
    /// `idx_search_composite_tuple_qty_v2` is present with its exact spec,
    /// visible and built (the `tuple_code` coverage check hints it), and
    /// whether it or generation 6's index is (the planner's tuple path).
    /// Set by the post-boot builder and by the background coverage check.
    composite_tuple_index_flags: super::search_index_builder::TupleIndexFlags,
    /// The sending half, taken (leaving `None`) by `init_schema` the one time
    /// it runs; `wait_for_search_index_build` reads "already taken" as
    /// "`init_schema` has run". A `Mutex` only to make `take()` safe from
    /// `&self`; never held across an `.await`.
    search_index_tx:
        Arc<tokio::sync::Mutex<Option<tokio::sync::watch::Sender<Option<BuildOutcome>>>>>,
    /// Publishes the post-boot `idx_resources_missing_params` build's outcome
    /// (#2001), from its own task so a long `resources` build never delays
    /// the `search_index` outcome. `None` until that task finishes.
    missing_index_rx: tokio::sync::watch::Receiver<Option<BuildOutcome>>,
    /// The sending half, taken by `init_schema` alongside `search_index_tx`.
    missing_index_tx:
        Arc<tokio::sync::Mutex<Option<tokio::sync::watch::Sender<Option<BuildOutcome>>>>>,
    /// Whether the one-time normalization of `search_index.value_reference`
    /// (#2394) is complete: set by the `search_index` builder at boot when the
    /// completion marker already exists, or when its backfill finishes. Starts
    /// `false`, so readers keep the legacy `_history`/absolute regex arms.
    references_normalized: Arc<std::sync::atomic::AtomicBool>,
    /// Rayon pool for `$reindex` sub-batch extraction; built lazily and only
    /// on a multi-thread runtime (#1403). `Err` remembers a failed build so
    /// the one warning fires once.
    prepare_pool: Arc<std::sync::OnceLock<Result<rayon::ThreadPool, String>>>,
    /// The one-permit admission gate for `prepare_pool` (#1403).
    prepare_gate: Arc<tokio::sync::Semaphore>,
    /// Permits for potentially broad standard searches (#1748), sized by
    /// [`MongoBackendConfig::broad_search_concurrency`]; `None` when it is
    /// unset, so no search waits.
    broad_search_gate: Option<Arc<tokio::sync::Semaphore>>,
    /// Whether `mongodb reindex writer configuration` has already been logged
    /// for this instance (#1403).
    reindex_mode_logged: Arc<std::sync::atomic::AtomicBool>,
    /// The last answer a write's topology check (`hello`) got. A transactional
    /// answer is kept, so later single-resource writes and transaction Bundles
    /// skip the check until a refused transaction, a failed transaction start, a
    /// write that finds no usable server (#2308) or the client's topology events
    /// (#2411, [`Self::topology_event_handler`]) forget it. A standalone answer
    /// is never reused: it is only logged, once per backend and again on each
    /// change (#2258). Shared with the client's SDAM handler, hence the `Arc`.
    pub(super) write_topology: Arc<super::storage::WriteTopologyMemo>,
    /// Bounds how many transaction Bundles run at once (#1776).
    transaction_bundle_gate: Arc<super::transaction_bundle_gate::TransactionBundleGate>,
    /// The resolved [`MongoBackendConfig::transaction_bundle_deferred_index_entries`]:
    /// a Bundle of at least this many entries writes its search rows after the
    /// commit; `None` never defers (#1975). Read through
    /// [`MongoBackend::deferred_search_index_min_entries`].
    deferred_index_min_entries: Option<usize>,
    /// What this instance's post-commit search-row steps have done so far,
    /// read through [`MongoBackend::deferred_index_step_totals`] (#2036).
    /// Shared (`Arc`) so a clone's steps count toward the same totals.
    pub(super) deferred_step_counters: Arc<super::deferred_step_totals::DeferredStepCounters>,
    /// `(resources, docs)` of each resource type's previous successful
    /// overlapped page, for the sub-batch planner's seed (#1403).
    reindex_docs_per_resource: Arc<std::sync::Mutex<std::collections::HashMap<String, (u64, u64)>>>,
    /// Per `(tenant, type)`: the fingerprint the last `:missing=true` probe
    /// ran under and which parameters it found fresh (#1999).
    pub(super) missing_meta_fresh: MissingMetaFresh,
    /// Fingerprints this process has recorded (or is recording) in
    /// `missing_params_fingerprints`.
    pub(super) recorded_missing_fps: Arc<parking_lot::Mutex<std::collections::HashSet<String>>>,
    /// The runtime fingerprint records are spawned on, for stamps computed
    /// off-runtime on the `$reindex` rayon pool.
    pub(super) missing_fp_runtime: Arc<std::sync::OnceLock<tokio::runtime::Handle>>,
}

impl Debug for MongoBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MongoBackend")
            .field("config", &self.config)
            .field("base_registry_len", &self.registries.base().read().len())
            .finish_non_exhaustive()
    }
}

impl MongoBackend {
    /// The rayon pool for `$reindex` sub-batch extraction, or `None` when the
    /// resolved width is below 2 or the pool failed to build (#1403). Built
    /// lazily, once per backend instance. Callers must only call this on a
    /// multi-thread Tokio runtime.
    pub(super) fn reindex_prepare_pool(&self) -> Option<&rayon::ThreadPool> {
        crate::search::reindex_prepare::prepare_pool(
            &self.prepare_pool,
            self.config.reindex_prepare_threads,
            "hfs-mongo-reindex",
            "MongoDB",
        )
    }

    /// The admission gate for transaction Bundles (#1776).
    pub(super) fn transaction_bundle_gate(
        &self,
    ) -> &super::transaction_bundle_gate::TransactionBundleGate {
        &self.transaction_bundle_gate
    }

    /// The one-permit admission gate for [`Self::reindex_prepare_pool`] (#1403).
    pub(super) fn reindex_prepare_gate(&self) -> &tokio::sync::Semaphore {
        &self.prepare_gate
    }

    /// Permits for potentially broad standard searches (#1748); `None` when
    /// no limit is configured.
    pub(super) fn broad_search_gate(&self) -> Option<&tokio::sync::Semaphore> {
        self.broad_search_gate.as_deref()
    }

    /// `(resources, docs)` of this type's previous successful overlapped
    /// page, if any (#1403).
    pub(super) fn reindex_docs_seed(&self, resource_type: &str) -> Option<(u64, u64)> {
        self.reindex_docs_per_resource
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(resource_type)
            .copied()
    }

    /// Records `(resources, docs)` for a successful single-type overlapped
    /// page (#1403).
    pub(super) fn record_reindex_docs(&self, resource_type: &str, resources: u64, docs: u64) {
        self.reindex_docs_per_resource
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(resource_type.to_string(), (resources, docs));
    }

    /// Whether `mongodb reindex writer configuration` has already been logged
    /// for this backend instance (#1403).
    pub(super) fn reindex_mode_logged(&self) -> &std::sync::atomic::AtomicBool {
        &self.reindex_mode_logged
    }
}

/// Configuration for the MongoDB backend.
///
/// `Debug` is hand-written so the connection string's credentials and options
/// never reach a log line (#2149).
#[derive(Clone, Serialize, Deserialize)]
pub struct MongoBackendConfig {
    /// Samples eligible no-total offsets and caches their execution strategy.
    /// `false` disables adaptive offset selection; other search plans are unchanged.
    #[serde(default = "default_adaptive_offset_paging")]
    pub adaptive_offset_paging: bool,

    /// Records each resource's absent search parameters in
    /// `resources.missing_params` and builds `idx_resources_missing_params`
    /// (#1984, #2006). `false` stops recording them (a write removes the
    /// field), skips the index build and sends every `:missing=true` search
    /// through the value-index route, which returns the same results.
    #[serde(default = "default_missing_metadata")]
    pub missing_metadata: bool,

    /// Lets a token+quantity composite search on a tenant that has no
    /// `tuple_code` marker start a background check that records the marker
    /// without `$reindex` when every quantity row already carries `tuple_code`
    /// (#3438). `false` leaves `$reindex` as the only way to record it.
    #[serde(default = "default_composite_tuple_auto_check")]
    pub composite_tuple_auto_check: bool,

    /// Hours after its `blocked_at` that the post-upgrade block document
    /// `*|composite_tuple_auto_blocked` stops the background check of
    /// [`Self::composite_tuple_auto_check`] (#3438); it is then ignored, by
    /// this instance's clock. `0` keeps it until an operator deletes it. A
    /// block without a `blocked_at` date never expires.
    #[serde(default = "default_composite_tuple_auto_block_hours")]
    pub composite_tuple_auto_block_hours: u64,

    /// Server execution budget for optional planning probes, in milliseconds.
    /// Does not bound network latency or resource/count execution.
    #[serde(default = "default_probe_timeout_ms")]
    pub probe_timeout_ms: u64,

    /// Soft MongoDB search budget, checked at command and matching-batch boundaries.
    /// Unset preserves unbounded backend execution. The HTTP timeout is separate.
    #[serde(default)]
    pub search_timeout_ms: Option<u64>,

    /// MongoDB connection string.
    #[serde(default = "default_connection_string")]
    pub connection_string: String,

    /// MongoDB database name used by this backend.
    #[serde(default = "default_database_name")]
    pub database_name: String,

    /// Maximum number of connections in the driver pool.
    ///
    /// `None` means no explicit setting: the URI's `maxPoolSize` applies, and
    /// failing that the driver default of 10. An explicit value overrides the
    /// URI.
    #[serde(default)]
    pub max_connections: Option<u32>,

    /// Connection timeout in milliseconds.
    ///
    /// This bounds a new TCP handshake only. It does NOT bound how long an
    /// operation waits for a usable server to be selected — see
    /// [`Self::server_selection_timeout_ms`].
    ///
    /// `None` means no explicit setting: the URI's `connectTimeoutMS` applies,
    /// and failing that 5000. An explicit value overrides the URI.
    #[serde(default)]
    pub connect_timeout_ms: Option<u64>,

    /// Upper bound, in milliseconds, for selecting a usable server before an
    /// operation gives up.
    ///
    /// This — not `connect_timeout_ms` — is what determines how long an
    /// operation against an unreachable server takes to fail, because the driver
    /// keeps re-attempting server selection while its monitor reports no healthy
    /// server. Tests that point a backend at a dead address should lower it.
    ///
    /// `None` means no explicit setting: the URI's `serverSelectionTimeoutMS`
    /// applies, and failing that 15000. An explicit value overrides the URI.
    #[serde(default)]
    pub server_selection_timeout_ms: Option<u64>,

    /// FHIR version for this backend instance.
    #[serde(default = "crate::default_fhir_version")]
    pub fhir_version: FhirVersion,

    /// Directory containing FHIR SearchParameter spec files.
    #[serde(default)]
    pub data_dir: Option<PathBuf>,

    /// When true, search indexing is offloaded to a secondary backend.
    #[serde(default)]
    pub search_offloaded: bool,

    /// Upper bound on the number of resources `_include`/`_revinclude`
    /// resolution will add to a searchset's `included`, applied per directive
    /// (`_revinclude=Observation:patient&_revinclude=Condition:patient` can
    /// therefore each independently reach this cap; forward and reverse
    /// resolution are separate passes, each subject to this bound).
    ///
    /// Reverse resolution in particular has no other bound: the referring set
    /// for a page of primary matches can be arbitrarily large regardless of
    /// `_count` (#1061). Hitting the cap on any directive appends one
    /// synthetic `OperationOutcome` warning entry (`search.mode = outcome`)
    /// to the Bundle rather than silently dropping resources. Clamped to at
    /// least 1.
    #[serde(default = "default_max_included_resources")]
    pub max_included_resources: usize,

    /// `appName` the driver sends on every connection. Visible in the server's
    /// `currentOp`/logs and usable to scope a `failCommand` failpoint to one
    /// client in tests.
    ///
    /// `None` means no explicit setting: the URI's `appName` applies, and
    /// failing that `helios-persistence`. See [`Self::app_name_or_default`].
    #[serde(default)]
    pub app_name: Option<String>,

    /// When the generation-2 `search_index` indexes are built relative to
    /// boot: `background` (default) spawns the builder and serves at once,
    /// `inline` awaits it, `off` only warns about missing indexes so an
    /// operator can build them out of band (`HFS_MONGODB_INDEX_BUILD`).
    #[serde(default)]
    pub index_build: IndexBuildMode,

    /// Clock-skew and commit-lag allowance of the `$reindex` walk's catch-up
    /// rounds, in milliseconds (#1403). A resource stamped within this much of
    /// a walk's start, or written while it runs, is re-read in `last_updated`
    /// order after the id-order pass. Default 120 000 (two minutes); values
    /// are clamped to 1 000 ..= 86 400 000. No `HFS_*` variable sets it;
    /// tests construct a shorter one directly.
    #[serde(default = "default_reindex_catch_up_margin_ms")]
    pub reindex_catch_up_margin_ms: u64,

    /// Overlaps search-parameter extraction with `search_index` inserts
    /// inside a `$reindex` page (#1403; `HFS_MONGODB_REINDEX_OVERLAP`).
    /// `false` restores the serial writer.
    #[serde(default = "default_reindex_overlap")]
    pub reindex_overlap: bool,
    /// Extraction threads for `$reindex` pages (#1403;
    /// `HFS_MONGODB_REINDEX_PREPARE_THREADS`); `0` = cores − 1 clamped to
    /// 1..=4, `1` = the page's own thread, `N` = `min(N, 64)`.
    #[serde(default)]
    pub reindex_prepare_threads: usize,
    /// Lets the reindex driver fetch the next id-phase page while it writes
    /// the current one (#1403; `HFS_MONGODB_REINDEX_PREFETCH`). Never used
    /// when search is offloaded.
    #[serde(default = "default_reindex_prefetch")]
    pub reindex_prefetch: bool,
    /// Wall-clock budget of one `$reindex` page's runs (#2290): no further
    /// run starts if, taking as long as the last one, it would end past this.
    /// Default 30 s. No `HFS_*` variable sets it; tests that count runs
    /// against a failpoint raise it so a slow runner cannot end the page early.
    #[serde(default = "default_reindex_page_budget")]
    pub reindex_page_budget: Duration,

    /// `search_index` `insert` commands in flight for one `$bulk-submit`
    /// batch indexed inline (`HFS_MONGODB_BULK_INGEST_INDEX_CONCURRENCY`,
    /// default 4, min 1). A batch's index documents are split into that many
    /// chunks and inserted concurrently, so `mongod` runs the B-tree inserts
    /// on several threads instead of one connection at a time; the pool
    /// (`HFS_MONGODB_MAX_CONNECTIONS`) bounds what is actually in flight.
    #[serde(default = "default_bulk_ingest_index_concurrency")]
    pub bulk_ingest_index_concurrency: usize,

    /// Wall-clock budget for one transaction Bundle, replays and pauses
    /// included (#1586). When the server aborts a transaction with a
    /// `TransientTransactionError` the backend runs the Bundle again, but never
    /// starts another run once the time already spent plus the pause plus
    /// another run as long as the last one would pass this budget; the request
    /// then ends as a retryable `TransactionError::Transient` instead.
    ///
    /// Default 120 s. A server that answers requests under a timeout should set
    /// this to fit inside it: a replay still running when the timeout fires is
    /// cut off and answered `408`, where the budget would have had it give up
    /// in time for a `503` with `Retry-After`. The `hfs` binary sets it to
    /// `HFS_REQUEST_TIMEOUT` less 2 s, capped at the default. It counts from
    /// admission when `bundle_transaction_deadline` is set, and from the call,
    /// time spent waiting for an admission slot
    /// (`max_concurrent_transaction_bundles`) included, when it is not. A zero
    /// budget disables replays. Not read from the environment
    /// here; the embedder decides.
    #[serde(default = "default_bundle_transaction_budget")]
    pub bundle_transaction_budget: Duration,

    /// Upper bound on one transaction Bundle call, admission wait included,
    /// measured from when the call reaches the admission gate (#1806). Time
    /// spent before the backend (middleware, auth, body parsing) is covered
    /// only by the embedder's margin, which is 2 s in `hfs`.
    ///
    /// When set, `bundle_transaction_budget` counts from admission instead, and
    /// a replay starts only if it also ends within this bound, so time spent
    /// queued does not use up the replays but no replay runs into the
    /// embedder's request timeout. `None` (default) makes the budget this bound
    /// too, counted from the call: the admission wait counts against the
    /// budget, as in #1776. It does not cut the admission wait short; the
    /// embedder's own request timeout does that. The `hfs` binary sets it to
    /// `HFS_REQUEST_TIMEOUT` less 2 s, uncapped. Not read from the environment.
    /// It also bounds the commit re-sends of a commit whose outcome is unknown
    /// (#2320).
    #[serde(default)]
    pub bundle_transaction_deadline: Option<Duration>,

    /// Upper bound on one single-resource write call, measured from when the
    /// backend's `create`, `update`, `delete`, `delete_versioned` or
    /// `restore_deleted` is entered (#2320). A `PUT` through `create_or_update`
    /// starts it at that nested call, after the read that chose the path.
    ///
    /// It bounds the commit re-sends of a commit whose outcome is unknown and,
    /// since #2267, the replays past a write's fourth attempt after a
    /// catalog-change or lock-timeout abort. A re-send starts only if a commit
    /// as slow as the slowest one so far, plus the settling read's bound
    /// (`settle_read_max_time_ms`), still ends before it; otherwise the write
    /// goes to the settling read, which answers committed if it finds the
    /// version and `CommitOutcomeUnknown` otherwise. Such a replay starts only
    /// if a run as long as the last one still ends before it. It does not cut
    /// the write's operations, its first four attempts, the first commit or the
    /// settling read. Time spent before the backend (middleware, auth, body
    /// parsing) is covered only by the embedder's margin, which is 2 s in `hfs`.
    ///
    /// `None` (default) sets no bound, as before. `Some(Duration::ZERO)`
    /// disables the re-sends and those replays. The `hfs` binary sets it to
    /// `HFS_REQUEST_TIMEOUT` less 2 s, like `bundle_transaction_deadline`. Not
    /// read from the environment.
    #[serde(default)]
    pub single_write_deadline: Option<Duration>,

    /// The most standard transaction Bundles (of
    /// `transaction_bundle_weight_entries` entries) this backend runs at once
    /// (#1776; `HFS_MONGODB_MAX_CONCURRENT_TRANSACTION_BUNDLES`).
    ///
    /// A Bundle is one multi-document transaction whose uncommitted writes
    /// WiredTiger holds in cache until commit. Past what the cache holds, the
    /// server rolls back the oldest transaction, and replaying it only adds
    /// pressure. Bundles past the limit wait first come first served before
    /// their session starts; the wait is bounded only by the request timeout.
    ///
    /// Default 4. `0` removes the limit. Applies per backend instance.
    #[serde(default = "default_max_concurrent_transaction_bundles")]
    pub max_concurrent_transaction_bundles: usize,

    /// How many potentially broad standard searches may run at once in this
    /// process (#1748; `HFS_MONGODB_BROAD_SEARCH_CONCURRENCY`). Others wait for
    /// a slot. `None` (the default) sets no limit. This does not reserve
    /// connections for other requests; it limits how much of the pool broad
    /// searches can hold at once. A value at or above `max_connections` is
    /// accepted with a warning; zero is refused.
    #[serde(default)]
    pub broad_search_concurrency: Option<usize>,

    /// The entry count of one standard transaction Bundle, the unit of
    /// `max_concurrent_transaction_bundles` (#1806;
    /// `HFS_MONGODB_TRANSACTION_BUNDLE_WEIGHT_ENTRIES`).
    ///
    /// Bundles are admitted while their entries fit in
    /// `max_concurrent_transaction_bundles` × this; each counts at least 1
    /// entry and at most the whole room, so a Bundle larger than the room is
    /// admitted alone. `0` counts every Bundle as one slot (the #1776
    /// behaviour). A Bundle that takes the whole room runs alone and is not
    /// replayed after an eviction rollback; it ends as `TooLargeForCache` like
    /// `TransactionTooLargeForCache` (388) does (#1895), with a text that does not
    /// promise a resubmit fails (#1993).
    ///
    /// Default 1000.
    #[serde(default = "default_transaction_bundle_weight_entries")]
    pub transaction_bundle_weight_entries: usize,

    /// Bundles with at least this many entries write their `search_index` /
    /// `search_index_contained` rows after the commit instead of inside the
    /// transaction (#1975;
    /// `HFS_MONGODB_TRANSACTION_BUNDLE_DEFERRED_INDEX_ENTRIES`).
    ///
    /// The rows are about 18.6 per entry and dominate what a Bundle holds in
    /// the WiredTiger cache until it commits, so writing them afterwards lifts
    /// the size at which the server rolls the Bundle back for eviction. The
    /// transaction records the affected resources in a durable ledger instead,
    /// and a repair pass finishes any Bundle whose post-commit write did not.
    ///
    /// An embedder other than `hfs` must call
    /// [`MongoBackend::repair_deferred_search_index`] periodically (`hfs` does
    /// so at startup and every interval), or set this to `Some(0)`. Otherwise
    /// the rows a crash or a deadline cut left unwritten are never written.
    ///
    /// `None` (default) follows the admission room
    /// (`max_concurrent_transaction_bundles` × `transaction_bundle_weight_entries`,
    /// 4,000 by default), or 4,000 when the gate is off or counts Bundles.
    /// `Some(0)` never defers. Ignored while search is offloaded.
    #[serde(default)]
    pub transaction_bundle_deferred_index_entries: Option<usize>,

    /// Refuses a transaction Bundle whose POST and PUT resources total more
    /// than this many bytes of BSON (as sent, once per entry), before it is
    /// admitted (#2351; `HFS_MONGODB_TRANSACTION_BUNDLE_MAX_PAYLOAD_BYTES`).
    ///
    /// Without a limit, a Bundle too large for the WiredTiger cache is found out
    /// only when MongoDB rolls it back, often after it has written most of its
    /// entries while holding the whole admission room. Above the limit the
    /// Bundle ends at once as [`crate::error::TransactionError::TooLargeForCache`] with
    /// [`crate::error::TooLargeForCacheCause::PayloadOverLimit`], with no admission, no
    /// session and no transaction: nothing ran and nothing is rolled back.
    ///
    /// PATCH entries are not counted (the document a PATCH writes is known only
    /// after reading its target inside the transaction), and a POST with
    /// `ifNoneExist` counts even when it matches and writes nothing. The unit is
    /// BSON bytes, which exceed compact JSON bytes: each number is stored as a
    /// small sub-document.
    ///
    /// `None` (default) and `Some(0)` are off and count nothing. The limit is not
    /// derived from the cache size, which HFS does not read.
    #[serde(default)]
    pub transaction_bundle_max_payload_bytes: Option<u64>,

    /// Server execution budget, in milliseconds, sent as `maxTimeMS` on the
    /// cross-tenant `count_by_tenant` aggregate and on no other command (#1828;
    /// `HFS_MONGODB_COUNT_BY_TENANT_MAX_TIME_MS`).
    ///
    /// That aggregate groups every live resource of every tenant, and none of
    /// the `resources` indexes leads with `is_deleted`, so its cost grows with
    /// the whole store. When the server spends longer than this on it, it
    /// stops the aggregate with `MaxTimeMSExpired` and the call fails with
    /// [`BackendError::Timeout`], which callers must read as "count
    /// unavailable", never as zero. Every caller is affected, and the one that
    /// observes the `Timeout` is whichever runs outside a shorter deadline:
    /// the Tenants UI (not under `HFS_REQUEST_TIMEOUT`) shows its error state,
    /// and a request-independent owner such as #1850's inventory task gets
    /// the error itself. `GET /admin/tenants`, the existence probe of `DELETE
    /// /admin/tenants/{id}` and the console tenant metrics map it to `504`
    /// only when this budget is below `HFS_REQUEST_TIMEOUT`, as the defaults
    /// are (25 s against 30 s). That HTTP timeout starts when the request
    /// arrives, before the count, so with a budget at or above it the request
    /// timeout answers `408` first and drops the call; the budget still stops
    /// the aggregate on the server a moment later. Keep this below
    /// `HFS_REQUEST_TIMEOUT` when raising either for those endpoints to keep
    /// answering `504`.
    ///
    /// The server checks the budget at interrupt points during execution
    /// only. It does not bound server selection
    /// ([`Self::server_selection_timeout_ms`]), waiting for a pooled
    /// connection, or network time, so it is not a wall-clock deadline on the
    /// call.
    ///
    /// Default 25 000 (25 s), five seconds under the default 30 s HTTP request
    /// timeout so the REST endpoints answer `504` rather than `408`; it is
    /// policy, not derived from a large-store measurement. Must be between 1 and
    /// 2 147 483 647 (`i32::MAX`, the server's limit); [`MongoBackend::new`]
    /// rejects anything else.
    #[serde(default = "default_count_by_tenant_max_time_ms")]
    pub count_by_tenant_max_time_ms: u64,

    /// Documents per cursor batch of a SQL-on-FHIR scan (#2161;
    /// `HFS_MONGODB_SOF_CURSOR_BATCH_SIZE`).
    ///
    /// Without a `batch_size` the server answers the first request with 101
    /// documents and every `getMore` with up to 16 MiB, and the driver holds
    /// each reply in memory until the consumer has drained it. A scan streams
    /// its rows at the consumer's pace, so that window is pure buffering. This
    /// bounds it to `batch size` documents per reply.
    ///
    /// The value is a trade-off. Lower means lower first-row latency on a
    /// selective view: the driver applies one `batch_size` to the first batch
    /// and every `getMore`, so the first row waits until the server has
    /// matched a full batch (about 1.15 s at 512 on the 1.8M-row test, against
    /// 0.24 s with no `batch_size`). Higher means fewer round trips, which
    /// matters against a remote MongoDB (about 3,500 `getMore` per 1.8M rows at
    /// 512, about 7,000 at 256).
    ///
    /// Memory: "well under 1 MiB" holds only for the projected view rows of
    /// the in-database aggregate. The patient/group fallback `find` returns
    /// full stored resources, so its buffer is bounded by this many resources
    /// (still capped by the server's 16 MiB reply).
    ///
    /// Default 512. Must be between 1 and 100 000; [`MongoBackend::new`]
    /// rejects anything else.
    #[serde(default = "default_sof_cursor_batch_size")]
    pub sof_cursor_batch_size: u32,

    /// How long, in milliseconds, the settling read of a single-resource write
    /// whose commit outcome stayed unknown waits for the majority to reach that
    /// commit (`maxTimeMS` of the read; #2304, #2419).
    ///
    /// The read is causally consistent with the failed commit, so the server
    /// holds it until its majority snapshot has caught up; a commit that applied
    /// is normally milliseconds short of that. When the bound expires first
    /// (`MaxTimeMSExpired`) the outcome stays unknown: the write answers
    /// `CommitOutcomeUnknown`, never a definite failure. The wait delays a
    /// request whose outcome is already unknown, so the default is short.
    ///
    /// Default 1 000 (1 s). Must be 1 ..= 2 147 483 647 (`i32::MAX`):
    /// [`MongoBackend::new`] rejects anything else, because `0` would mean no
    /// limit to the server and a larger value is refused by it. No `HFS_*`
    /// variable sets it; the integration tests construct a longer one directly,
    /// since a loaded CI host can take more than a second to move the majority.
    #[serde(default = "default_settle_read_max_time_ms")]
    pub settle_read_max_time_ms: u64,

    /// The most `resource_history` documents (versions) a `$purge` removes in one
    /// transaction (#2146). A purge of one resource whose history is longer, and
    /// a `purge_all` batch whose resources have more versions in all, does not
    /// use a transaction: the resource is purged one command at a time, as before
    /// #2146, and a batch is halved.
    ///
    /// The REST layer drops a request that outlives `HFS_REQUEST_TIMEOUT`, and
    /// dropping the request aborts its transaction. A transaction that needs
    /// longer than that is rolled back on every call and its resource can never
    /// be purged, unless the cache is too small to hold it (code 388, which is
    /// also run without a transaction). Counting the versions first is how a long
    /// history is kept out of one. Only versions are counted: the search rows of
    /// the resources are not, and neither is the size of anything.
    ///
    /// The limit bounds the time a purge transaction takes, not the cache it
    /// holds. On a small cache a purge under the limit can still be rolled back
    /// under cache pressure; the purge then runs the transaction once more after
    /// 100 ms and, if that is rolled back too, runs without a transaction, so it
    /// does not answer `503` for it.
    ///
    /// Default [`DEFAULT_PURGE_TRANSACTION_MAX_VERSIONS`](super::storage::DEFAULT_PURGE_TRANSACTION_MAX_VERSIONS),
    /// with the measurement behind it. Must be at least 1: [`MongoBackend::new`]
    /// rejects `0`. No `HFS_*` variable sets it, like `settle_read_max_time_ms`.
    #[serde(default = "default_purge_transaction_max_versions")]
    pub purge_transaction_max_versions: u64,
}

/// Environment variable that sets
/// [`MongoBackendConfig::sof_cursor_batch_size`] (#2161).
pub(crate) const SOF_CURSOR_BATCH_SIZE_ENV: &str = "HFS_MONGODB_SOF_CURSOR_BATCH_SIZE";

/// Default [`MongoBackendConfig::sof_cursor_batch_size`]. Measured on a 1.8M-row
/// collection on localhost: flat 37-40 MB peak RSS at every size tried, first
/// row of a selective view 0.59 s at 256, 1.15 s at 512, 2.27 s at 1024.
pub(crate) const DEFAULT_SOF_CURSOR_BATCH_SIZE: u32 = 512;

/// Largest accepted [`MongoBackendConfig::sof_cursor_batch_size`].
const MAX_SOF_CURSOR_BATCH_SIZE: u32 = 100_000;

fn check_sof_cursor_batch_size(size: u32) -> Result<u32, String> {
    if size == 0 || size > MAX_SOF_CURSOR_BATCH_SIZE {
        return Err(format!(
            "{SOF_CURSOR_BATCH_SIZE_ENV} must be between 1 and {MAX_SOF_CURSOR_BATCH_SIZE}; got {size}"
        ));
    }
    Ok(size)
}

fn default_sof_cursor_batch_size() -> u32 {
    DEFAULT_SOF_CURSOR_BATCH_SIZE
}

/// Environment variable that sets
/// [`MongoBackendConfig::count_by_tenant_max_time_ms`] (#1828).
pub(crate) const COUNT_BY_TENANT_MAX_TIME_MS_ENV: &str = "HFS_MONGODB_COUNT_BY_TENANT_MAX_TIME_MS";

/// Default [`MongoBackendConfig::count_by_tenant_max_time_ms`]: 25 s, by policy
/// (under the default 30 s HTTP request timeout, so REST callers get `504`).
const DEFAULT_COUNT_BY_TENANT_MAX_TIME_MS: u64 = 25_000;

/// Checks a `count_by_tenant` budget and returns it as a [`Duration`]. Zero
/// would mean "no limit" to the server, and values above `i32::MAX` are
/// refused by it, so both are errors naming the variable.
fn check_count_by_tenant_max_time_ms(ms: u64) -> Result<Duration, String> {
    if ms == 0 || ms > i32::MAX as u64 {
        return Err(format!(
            "{COUNT_BY_TENANT_MAX_TIME_MS_ENV} must be between 1 and {}; got {ms}",
            i32::MAX
        ));
    }
    Ok(Duration::from_millis(ms))
}

impl MongoBackendConfig {
    /// Applies `HFS_MONGODB_MAX_CONCURRENT_TRANSACTION_BUNDLES` (#1776),
    /// `HFS_MONGODB_TRANSACTION_BUNDLE_WEIGHT_ENTRIES` (#1806),
    /// `HFS_MONGODB_TRANSACTION_BUNDLE_DEFERRED_INDEX_ENTRIES` (#1975) and
    /// `HFS_MONGODB_TRANSACTION_BUNDLE_MAX_PAYLOAD_BYTES` (#2351) from
    /// `env`. Each value is trimmed; an unset variable, or one empty after
    /// trimming, leaves its field unchanged; anything but a non-negative
    /// integer is an `Err` naming the variable. The deferred-index variable
    /// also takes `off` (any case, the same as `0`: never defer) and `auto`
    /// (follow the admission room). The payload-limit variable takes `off`
    /// (any case) or `0` for no limit.
    pub fn apply_transaction_bundle_env(
        &mut self,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<(), String> {
        if let Some(raw) = env("HFS_MONGODB_MAX_CONCURRENT_TRANSACTION_BUNDLES") {
            let raw = raw.trim();
            if !raw.is_empty() {
                self.max_concurrent_transaction_bundles = raw.parse::<usize>().map_err(|_| {
                    format!(
                        "HFS_MONGODB_MAX_CONCURRENT_TRANSACTION_BUNDLES must be a non-negative integer; got {raw:?}"
                    )
                })?;
            }
        }
        if let Some(raw) = env("HFS_MONGODB_TRANSACTION_BUNDLE_WEIGHT_ENTRIES") {
            let raw = raw.trim();
            if !raw.is_empty() {
                self.transaction_bundle_weight_entries = raw.parse::<usize>().map_err(|_| {
                    format!(
                        "HFS_MONGODB_TRANSACTION_BUNDLE_WEIGHT_ENTRIES must be a non-negative integer; got {raw:?}"
                    )
                })?;
            }
        }
        if let Some(raw) = env("HFS_MONGODB_TRANSACTION_BUNDLE_DEFERRED_INDEX_ENTRIES") {
            let raw = raw.trim();
            if raw.eq_ignore_ascii_case("off") {
                self.transaction_bundle_deferred_index_entries = Some(0);
            } else if raw.eq_ignore_ascii_case("auto") {
                self.transaction_bundle_deferred_index_entries = None;
            } else if !raw.is_empty() {
                self.transaction_bundle_deferred_index_entries =
                    Some(raw.parse::<usize>().map_err(|_| {
                        format!(
                            "HFS_MONGODB_TRANSACTION_BUNDLE_DEFERRED_INDEX_ENTRIES must be a non-negative integer, \"auto\" or \"off\"; got {raw:?}"
                        )
                    })?);
            }
        }
        if let Some(raw) = env("HFS_MONGODB_TRANSACTION_BUNDLE_MAX_PAYLOAD_BYTES") {
            let raw = raw.trim();
            if raw.eq_ignore_ascii_case("off") {
                self.transaction_bundle_max_payload_bytes = None;
            } else if !raw.is_empty() {
                let bytes = raw.parse::<u64>().map_err(|_| {
                    format!(
                        "HFS_MONGODB_TRANSACTION_BUNDLE_MAX_PAYLOAD_BYTES must be a non-negative integer (bytes) or \"off\"; got {raw:?}"
                    )
                })?;
                self.transaction_bundle_max_payload_bytes = (bytes > 0).then_some(bytes);
            }
        }
        Ok(())
    }

    /// Applies `HFS_MONGODB_BROAD_SEARCH_CONCURRENCY` (#1748) and
    /// `HFS_MONGODB_SOF_CURSOR_BATCH_SIZE` (1 to 100 000; #2161) from `env`.
    /// Each value is trimmed; an unset variable, or one empty after trimming,
    /// leaves the field unchanged. Anything but a positive integer is an `Err`
    /// naming the variable.
    pub fn apply_search_env(&mut self, env: impl Fn(&str) -> Option<String>) -> Result<(), String> {
        if let Some(raw) = env("HFS_MONGODB_ADAPTIVE_OFFSET_PAGING") {
            match raw.trim().to_ascii_lowercase().as_str() {
                "" => {}
                "true" | "1" | "yes" | "on" => self.adaptive_offset_paging = true,
                "false" | "0" | "no" | "off" => self.adaptive_offset_paging = false,
                _ => return Err("HFS_MONGODB_ADAPTIVE_OFFSET_PAGING must be true or false".into()),
            }
        }
        if let Some(raw) = env("HFS_MONGODB_MISSING_METADATA") {
            match raw.trim().to_ascii_lowercase().as_str() {
                "" => {}
                "true" | "1" | "yes" | "on" => self.missing_metadata = true,
                "false" | "0" | "no" | "off" => self.missing_metadata = false,
                _ => return Err("HFS_MONGODB_MISSING_METADATA must be true or false".into()),
            }
        }
        if let Some(raw) = env("HFS_MONGODB_COMPOSITE_TUPLE_AUTO_CHECK") {
            match raw.trim().to_ascii_lowercase().as_str() {
                "" => {}
                "true" | "1" | "yes" | "on" => self.composite_tuple_auto_check = true,
                "false" | "0" | "no" | "off" => self.composite_tuple_auto_check = false,
                _ => {
                    return Err(
                        "HFS_MONGODB_COMPOSITE_TUPLE_AUTO_CHECK must be true or false".into(),
                    );
                }
            }
        }
        if let Some(raw) = env("HFS_MONGODB_COMPOSITE_TUPLE_AUTO_BLOCK_HOURS") {
            let raw = raw.trim();
            if !raw.is_empty() {
                self.composite_tuple_auto_block_hours = raw.parse::<u64>().map_err(|_| {
                    "HFS_MONGODB_COMPOSITE_TUPLE_AUTO_BLOCK_HOURS must be a non-negative integer \
                     (hours; 0 keeps the block until it is deleted)"
                        .to_string()
                })?;
            }
        }
        if let Some(raw) = env("HFS_MONGODB_PROBE_TIMEOUT_MS") {
            let raw = raw.trim();
            if !raw.is_empty() {
                self.probe_timeout_ms = raw
                    .parse::<u64>()
                    .ok()
                    .filter(|value| valid_mongodb_timeout_ms(*value))
                    .ok_or_else(|| {
                        "HFS_MONGODB_PROBE_TIMEOUT_MS must be an integer from 1 to 2147483647"
                            .to_owned()
                    })?;
            }
        }
        if let Some(raw) = env("HFS_MONGODB_SEARCH_TIMEOUT_MS") {
            let raw = raw.trim();
            if !raw.is_empty() {
                self.search_timeout_ms = Some(
                    raw.parse::<u64>()
                        .ok()
                        .filter(|value| valid_mongodb_timeout_ms(*value))
                        .ok_or_else(|| {
                            "HFS_MONGODB_SEARCH_TIMEOUT_MS must be an integer from 1 to 2147483647"
                                .to_owned()
                        })?,
                );
            }
        }
        use super::search_admission::BROAD_SEARCH_CONCURRENCY_ENV;
        if let Some(raw) = env(BROAD_SEARCH_CONCURRENCY_ENV) {
            let raw = raw.trim();
            if !raw.is_empty() {
                let limit = raw
                    .parse::<usize>()
                    .ok()
                    .filter(|limit| *limit > 0)
                    .ok_or_else(|| {
                        format!(
                            "{BROAD_SEARCH_CONCURRENCY_ENV} must be a positive integer; got {raw:?}"
                        )
                    })?;
                self.broad_search_concurrency = Some(limit);
            }
        }
        if let Some(raw) = env(SOF_CURSOR_BATCH_SIZE_ENV) {
            let raw = raw.trim();
            if !raw.is_empty() {
                let size = raw.parse::<u32>().map_err(|_| {
                    format!("{SOF_CURSOR_BATCH_SIZE_ENV} must be a positive integer; got {raw:?}")
                })?;
                self.sof_cursor_batch_size = check_sof_cursor_batch_size(size)?;
            }
        }
        Ok(())
    }

    /// Applies `HFS_MONGODB_COUNT_BY_TENANT_MAX_TIME_MS` from `env` (#1828).
    /// The value is trimmed; an unset variable, or one empty after trimming,
    /// leaves the field unchanged. Anything but an integer from 1 to
    /// `i32::MAX` is an `Err` naming the variable.
    pub fn apply_count_env(&mut self, env: impl Fn(&str) -> Option<String>) -> Result<(), String> {
        if let Some(raw) = env(COUNT_BY_TENANT_MAX_TIME_MS_ENV) {
            let raw = raw.trim();
            if !raw.is_empty() {
                let ms = raw.parse::<u64>().map_err(|_| {
                    format!(
                        "{COUNT_BY_TENANT_MAX_TIME_MS_ENV} must be a positive integer \
                         (milliseconds); got {raw:?}"
                    )
                })?;
                check_count_by_tenant_max_time_ms(ms)?;
                self.count_by_tenant_max_time_ms = ms;
            }
        }
        Ok(())
    }

    /// Applies `HFS_MONGODB_REINDEX_{OVERLAP,PREPARE_THREADS,PREFETCH}` from
    /// `env` (#1403). Each value is trimmed; an unset variable, or one empty
    /// after trimming, leaves its field unchanged. Booleans accept
    /// `true|1|yes|on` / `false|0|no|off`, case-insensitively; anything else
    /// is an `Err` naming the variable. The thread count parses as `usize`;
    /// values above 64 are accepted here and clamped later by
    /// `resolve_prepare_width`.
    pub fn apply_reindex_env(
        &mut self,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<(), String> {
        fn parse_bool(name: &str, raw: &str) -> Result<bool, String> {
            match raw.to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" | "on" => Ok(true),
                "false" | "0" | "no" | "off" => Ok(false),
                _ => Err(format!("{name} must be true or false; got {raw:?}")),
            }
        }
        if let Some(raw) = env("HFS_MONGODB_REINDEX_OVERLAP") {
            let raw = raw.trim();
            if !raw.is_empty() {
                self.reindex_overlap = parse_bool("HFS_MONGODB_REINDEX_OVERLAP", raw)?;
            }
        }
        if let Some(raw) = env("HFS_MONGODB_REINDEX_PREPARE_THREADS") {
            let raw = raw.trim();
            if !raw.is_empty() {
                self.reindex_prepare_threads = raw.parse::<usize>().map_err(|_| {
                    format!(
                        "HFS_MONGODB_REINDEX_PREPARE_THREADS must be a non-negative integer; got {raw:?}"
                    )
                })?;
            }
        }
        if let Some(raw) = env("HFS_MONGODB_REINDEX_PREFETCH") {
            let raw = raw.trim();
            if !raw.is_empty() {
                self.reindex_prefetch = parse_bool("HFS_MONGODB_REINDEX_PREFETCH", raw)?;
            }
        }
        Ok(())
    }

    /// Applies `HFS_MONGODB_BULK_INGEST_INDEX_CONCURRENCY` from `env`: the
    /// number of `search_index` `insert` commands one inline-indexed
    /// `$bulk-submit` batch keeps in flight. Trimmed; unset or empty leaves
    /// the field unchanged; anything but a positive integer is an `Err`
    /// naming the variable.
    pub fn apply_bulk_ingest_env(
        &mut self,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<(), String> {
        const NAME: &str = "HFS_MONGODB_BULK_INGEST_INDEX_CONCURRENCY";
        if let Some(raw) = env(NAME) {
            let raw = raw.trim();
            if !raw.is_empty() {
                self.bulk_ingest_index_concurrency = raw
                    .parse::<usize>()
                    .ok()
                    .filter(|n| *n >= 1)
                    .ok_or_else(|| format!("{NAME} must be a positive integer; got {raw:?}"))?;
            }
        }
        Ok(())
    }
}

fn default_connection_string() -> String {
    "mongodb://localhost:27017".to_string()
}

fn default_database_name() -> String {
    "helios".to_string()
}

fn default_max_connections() -> u32 {
    10
}

fn default_connect_timeout_ms() -> u64 {
    5000
}

fn default_server_selection_timeout_ms() -> u64 {
    15_000
}

fn default_max_included_resources() -> usize {
    1000
}

fn default_app_name() -> String {
    "helios-persistence".to_string()
}

fn default_reindex_catch_up_margin_ms() -> u64 {
    120_000
}

fn default_reindex_overlap() -> bool {
    true
}

/// Measured on the 72k Synthea mix (#945 follow-up): 1 → 4 concurrent
/// `insert` commands took the inline-indexed ingest from 24.4 s to 18.7 s,
/// and 8 was only marginally better while using most of the default pool.
fn default_bulk_ingest_index_concurrency() -> usize {
    4
}

fn default_reindex_prefetch() -> bool {
    true
}

fn default_probe_timeout_ms() -> u64 {
    super::search_impl::DEFAULT_PROBE_TIMEOUT_MS
}

fn valid_mongodb_timeout_ms(value: u64) -> bool {
    (1..=i32::MAX as u64).contains(&value)
}

fn default_adaptive_offset_paging() -> bool {
    true
}

fn default_missing_metadata() -> bool {
    true
}

fn default_composite_tuple_auto_check() -> bool {
    true
}

fn default_composite_tuple_auto_block_hours() -> u64 {
    24
}

fn default_reindex_page_budget() -> Duration {
    super::retry::REINDEX_PAGE_BUDGET
}

fn default_bundle_transaction_budget() -> Duration {
    super::retry::DEFAULT_BUNDLE_TRANSACTION_BUDGET
}

fn default_max_concurrent_transaction_bundles() -> usize {
    super::transaction_bundle_gate::DEFAULT_MAX_CONCURRENT_TRANSACTION_BUNDLES
}

fn default_transaction_bundle_weight_entries() -> usize {
    super::transaction_bundle_gate::DEFAULT_TRANSACTION_BUNDLE_WEIGHT_ENTRIES
}

fn default_count_by_tenant_max_time_ms() -> u64 {
    DEFAULT_COUNT_BY_TENANT_MAX_TIME_MS
}

fn default_settle_read_max_time_ms() -> u64 {
    super::storage::SETTLE_READ_MAX_TIME.as_millis() as u64
}

fn default_purge_transaction_max_versions() -> u64 {
    super::storage::DEFAULT_PURGE_TRANSACTION_MAX_VERSIONS
}

impl Debug for MongoBackendConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Destructured without `..` so a new field fails to compile until it
        // is classified as secret or not.
        let Self {
            adaptive_offset_paging,
            missing_metadata,
            composite_tuple_auto_check,
            composite_tuple_auto_block_hours,
            probe_timeout_ms,
            search_timeout_ms,
            connection_string,
            database_name,
            max_connections,
            connect_timeout_ms,
            server_selection_timeout_ms,
            fhir_version,
            data_dir,
            search_offloaded,
            max_included_resources,
            app_name,
            index_build,
            reindex_catch_up_margin_ms,
            reindex_overlap,
            reindex_prepare_threads,
            reindex_prefetch,
            reindex_page_budget,
            bulk_ingest_index_concurrency,
            bundle_transaction_budget,
            bundle_transaction_deadline,
            single_write_deadline,
            max_concurrent_transaction_bundles,
            broad_search_concurrency,
            transaction_bundle_weight_entries,
            transaction_bundle_deferred_index_entries,
            transaction_bundle_max_payload_bytes,
            count_by_tenant_max_time_ms,
            sof_cursor_batch_size,
            settle_read_max_time_ms,
            purge_transaction_max_versions,
        } = self;
        f.debug_struct("MongoBackendConfig")
            .field("adaptive_offset_paging", adaptive_offset_paging)
            .field("missing_metadata", missing_metadata)
            .field("composite_tuple_auto_check", composite_tuple_auto_check)
            .field(
                "composite_tuple_auto_block_hours",
                composite_tuple_auto_block_hours,
            )
            .field("probe_timeout_ms", probe_timeout_ms)
            .field("search_timeout_ms", search_timeout_ms)
            .field(
                "connection_string",
                &crate::core::database_url::redact_database_url(connection_string, "mongodb"),
            )
            .field("database_name", database_name)
            .field("max_connections", max_connections)
            .field("connect_timeout_ms", connect_timeout_ms)
            .field("server_selection_timeout_ms", server_selection_timeout_ms)
            .field("fhir_version", fhir_version)
            .field("data_dir", data_dir)
            .field("search_offloaded", search_offloaded)
            .field("max_included_resources", max_included_resources)
            .field("app_name", app_name)
            .field("index_build", index_build)
            .field("reindex_catch_up_margin_ms", reindex_catch_up_margin_ms)
            .field("reindex_overlap", reindex_overlap)
            .field("reindex_prepare_threads", reindex_prepare_threads)
            .field("reindex_prefetch", reindex_prefetch)
            .field("reindex_page_budget", reindex_page_budget)
            .field(
                "bulk_ingest_index_concurrency",
                bulk_ingest_index_concurrency,
            )
            .field("bundle_transaction_budget", bundle_transaction_budget)
            .field("bundle_transaction_deadline", bundle_transaction_deadline)
            .field("single_write_deadline", single_write_deadline)
            .field(
                "max_concurrent_transaction_bundles",
                max_concurrent_transaction_bundles,
            )
            .field("broad_search_concurrency", broad_search_concurrency)
            .field(
                "transaction_bundle_weight_entries",
                transaction_bundle_weight_entries,
            )
            .field(
                "transaction_bundle_deferred_index_entries",
                transaction_bundle_deferred_index_entries,
            )
            .field(
                "transaction_bundle_max_payload_bytes",
                transaction_bundle_max_payload_bytes,
            )
            .field("count_by_tenant_max_time_ms", count_by_tenant_max_time_ms)
            .field("sof_cursor_batch_size", sof_cursor_batch_size)
            .field("settle_read_max_time_ms", settle_read_max_time_ms)
            .field(
                "purge_transaction_max_versions",
                purge_transaction_max_versions,
            )
            .finish()
    }
}

impl MongoBackendConfig {
    /// The `appName` this config asks for, or the HFS default when unset.
    pub fn app_name_or_default(&self) -> &str {
        self.app_name.as_deref().unwrap_or("helios-persistence")
    }

    /// The pool size the driver will use: the explicit setting, else the URI's
    /// `maxPoolSize`, else the default. Parses the URI without connecting; an
    /// unparsable URI falls through to the default.
    pub fn effective_max_pool_size(&self) -> u32 {
        self.max_connections
            .or_else(|| {
                mongodb::options::ConnectionString::parse(&self.connection_string)
                    .ok()
                    .and_then(|cs| cs.max_pool_size)
            })
            .unwrap_or_else(default_max_connections)
    }
}

impl Default for MongoBackendConfig {
    fn default() -> Self {
        Self {
            adaptive_offset_paging: default_adaptive_offset_paging(),
            missing_metadata: default_missing_metadata(),
            composite_tuple_auto_check: default_composite_tuple_auto_check(),
            composite_tuple_auto_block_hours: default_composite_tuple_auto_block_hours(),
            probe_timeout_ms: default_probe_timeout_ms(),
            search_timeout_ms: None,
            connection_string: default_connection_string(),
            database_name: default_database_name(),
            max_connections: None,
            connect_timeout_ms: None,
            server_selection_timeout_ms: None,
            fhir_version: FhirVersion::default_enabled(),
            data_dir: None,
            search_offloaded: false,
            max_included_resources: default_max_included_resources(),
            app_name: None,
            index_build: IndexBuildMode::default(),
            reindex_catch_up_margin_ms: default_reindex_catch_up_margin_ms(),
            reindex_overlap: default_reindex_overlap(),
            reindex_prepare_threads: 0,
            reindex_prefetch: default_reindex_prefetch(),
            reindex_page_budget: default_reindex_page_budget(),
            bulk_ingest_index_concurrency: default_bulk_ingest_index_concurrency(),
            bundle_transaction_budget: default_bundle_transaction_budget(),
            bundle_transaction_deadline: None,
            single_write_deadline: None,
            max_concurrent_transaction_bundles: default_max_concurrent_transaction_bundles(),
            broad_search_concurrency: None,
            transaction_bundle_weight_entries: default_transaction_bundle_weight_entries(),
            transaction_bundle_deferred_index_entries: None,
            transaction_bundle_max_payload_bytes: None,
            count_by_tenant_max_time_ms: default_count_by_tenant_max_time_ms(),
            sof_cursor_batch_size: default_sof_cursor_batch_size(),
            settle_read_max_time_ms: default_settle_read_max_time_ms(),
            purge_transaction_max_versions: default_purge_transaction_max_versions(),
        }
    }
}

impl MongoBackend {
    pub(crate) const RESOURCES_COLLECTION: &'static str = "resources";
    pub(crate) const RESOURCE_HISTORY_COLLECTION: &'static str = "resource_history";
    pub(crate) const SEARCH_INDEX_COLLECTION: &'static str = "search_index";
    pub(crate) const SEARCH_INDEX_CONTAINED_COLLECTION: &'static str =
        super::search_index_catalog::SEARCH_INDEX_CONTAINED_COLLECTION;
    pub(crate) const TENANTS_COLLECTION: &'static str = "tenants";

    /// The capabilities this backend declares.
    ///
    /// Invariant across every valid configuration, so it is exposed as a
    /// constructor-free associated function. Both [`Backend::supports`] and
    /// [`Backend::capabilities`] delegate here so the two answers cannot drift
    /// apart.
    ///
    /// # Tenancy
    ///
    /// `SharedSchema` only: all tenants share one set of collections, separated
    /// by a `tenant_id` discriminator that every query filters on. There is no
    /// per-tenant database or collection namespace, so it declares neither
    /// `SchemaPerTenant` nor `DatabasePerTenant`.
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
            BackendCapability::Include,
            BackendCapability::Revinclude,
            BackendCapability::Sorting,
            BackendCapability::OffsetPagination,
            BackendCapability::CursorPagination,
            BackendCapability::Transactions,
            BackendCapability::OptimisticLocking,
            BackendCapability::BulkExport,
            BackendCapability::BulkSubmitIngest,
            BackendCapability::BulkSubmitRestWorker,
            BackendCapability::InDbSofRunner,
            BackendCapability::ConditionalCreate,
            BackendCapability::ConditionalUpdate,
            BackendCapability::ConditionalDelete,
            BackendCapability::ConditionalPatch,
            BackendCapability::SharedSchema,
        ]
    }

    /// Creates a new MongoDB backend from the provided configuration.
    pub fn new(config: MongoBackendConfig) -> StorageResult<Self> {
        Self::validate_connection_string(&config.connection_string)?;
        if !valid_mongodb_timeout_ms(config.probe_timeout_ms) {
            return Err(StorageError::Backend(BackendError::Internal {
                backend_name: "mongodb".to_owned(),
                message: "probe_timeout_ms must be an integer from 1 to 2147483647".to_owned(),
                source: None,
            }));
        }
        if config
            .search_timeout_ms
            .is_some_and(|value| !valid_mongodb_timeout_ms(value))
        {
            return Err(StorageError::Backend(BackendError::Internal {
                backend_name: "mongodb".to_owned(),
                message: "search_timeout_ms must be an integer from 1 to 2147483647".to_owned(),
                source: None,
            }));
        }
        if !valid_mongodb_timeout_ms(config.settle_read_max_time_ms) {
            return Err(StorageError::Backend(BackendError::Internal {
                backend_name: "mongodb".to_owned(),
                message: "settle_read_max_time_ms must be an integer from 1 to 2147483647"
                    .to_owned(),
                source: None,
            }));
        }
        if config.purge_transaction_max_versions == 0 {
            return Err(StorageError::Backend(BackendError::Internal {
                backend_name: "mongodb".to_owned(),
                message: "purge_transaction_max_versions must be at least 1".to_owned(),
                source: None,
            }));
        }
        check_sof_cursor_batch_size(config.sof_cursor_batch_size).map_err(|message| {
            StorageError::Backend(BackendError::Internal {
                backend_name: "mongodb".to_string(),
                message,
                source: None,
            })
        })?;
        check_count_by_tenant_max_time_ms(config.count_by_tenant_max_time_ms).map_err(
            |message| {
                StorageError::Backend(BackendError::Internal {
                    backend_name: "mongodb".to_string(),
                    message,
                    source: None,
                })
            },
        )?;

        let stored_by_tenant: StoredByTenant =
            Arc::new(RwLock::new(std::collections::HashMap::new()));
        let loader_cache = stored_by_tenant.clone();
        let registries = Arc::new(TenantSearchRegistries::new(Arc::new(
            move |tenant_id: &str| {
                // A HashMap lookup cannot fail the way a live query can — a
                // missing entry legitimately means "no stored params yet",
                // not "load failed" — so this always reports success (#787).
                Some(
                    loader_cache
                        .read()
                        .get(tenant_id)
                        .cloned()
                        .unwrap_or_default(),
                )
            },
        )));
        Self::initialize_search_registry(registries.base(), &config);

        let broad_search_gate = match config.broad_search_concurrency {
            None => None,
            Some(limit) => {
                let limit = super::search_admission::check_broad_search_limit(limit).map_err(
                    |message| {
                        StorageError::Backend(BackendError::Internal {
                            backend_name: "mongodb".to_string(),
                            message,
                            source: None,
                        })
                    },
                )?;
                let pool_size = config.effective_max_pool_size();
                if limit >= pool_size as usize {
                    tracing::warn!(
                        broad_search_concurrency = limit,
                        max_connections = pool_size,
                        "MongoDB broad search limit is not below the connection pool size; \
                         broad searches can hold every pooled connection"
                    );
                }
                Some(tokio::sync::Semaphore::new(limit))
            }
        };

        let pool_size = config.effective_max_pool_size();
        if bulk_pool_headroom_low(pool_size, super::storage::MONGO_BULK_WRITE_CONCURRENCY) {
            tracing::warn!(
                pool_size,
                bulk_write_concurrency = super::storage::MONGO_BULK_WRITE_CONCURRENCY,
                "MongoDB connection pool leaves little room beside the bulk writers; reads, \
                 searches and transactions can starve while a bulk load runs. Raise the pool \
                 with HFS_MONGODB_MAX_CONNECTIONS or `maxPoolSize` in the URI"
            );
        }

        let (search_index_tx, search_index_rx) = tokio::sync::watch::channel(None::<BuildOutcome>);
        let (missing_index_tx, missing_index_rx) =
            tokio::sync::watch::channel(None::<BuildOutcome>);

        let transaction_bundle_gate = super::transaction_bundle_gate::TransactionBundleGate::new(
            config.max_concurrent_transaction_bundles,
            config.transaction_bundle_weight_entries,
        );
        let deferred_index_min_entries = super::deferred_index::resolve_deferred_index_min_entries(
            config.transaction_bundle_deferred_index_entries,
            transaction_bundle_gate.entry_capacity(),
        );

        let pool_stats = Arc::new(super::pool_stats::MongoPoolStats::new());
        pool_stats.set_max_size(config.effective_max_pool_size());

        Ok(Self {
            probe_cache: super::probe_cache::ProbeCache::default(),
            composite_marker_cache: Arc::default(),
            composite_coverage_checks: Arc::default(),
            manifest_writes: Arc::default(),
            submit_claim_lock: Arc::default(),
            submit_claim_lock_seeded: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            config,
            client: Arc::new(OnceCell::new()),
            pool_stats,
            registries,
            stored_by_tenant,
            search_index_rx,
            existing_search_indexes_ready: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            composite_tuple_index_flags: Default::default(),
            search_index_tx: Arc::new(tokio::sync::Mutex::new(Some(search_index_tx))),
            missing_index_rx,
            missing_index_tx: Arc::new(tokio::sync::Mutex::new(Some(missing_index_tx))),
            references_normalized: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            prepare_pool: Arc::new(std::sync::OnceLock::new()),
            prepare_gate: Arc::new(tokio::sync::Semaphore::new(1)),
            transaction_bundle_gate: Arc::new(transaction_bundle_gate),
            deferred_index_min_entries,
            deferred_step_counters: Default::default(),
            broad_search_gate: broad_search_gate.map(Arc::new),
            reindex_mode_logged: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            write_topology: Default::default(),
            reindex_docs_per_resource: Arc::new(std::sync::Mutex::new(
                std::collections::HashMap::new(),
            )),
            missing_meta_fresh: Arc::default(),
            recorded_missing_fps: Arc::default(),
            missing_fp_runtime: Arc::new(std::sync::OnceLock::new()),
        })
    }

    /// Creates a backend from a MongoDB connection string.
    pub fn from_connection_string(connection_string: impl Into<String>) -> StorageResult<Self> {
        let config = MongoBackendConfig {
            connection_string: connection_string.into(),
            ..Default::default()
        };
        Self::new(config)
    }

    /// Creates a backend from environment variables.
    ///
    /// Supported variables:
    /// - `HFS_MONGODB_URL` (preferred)
    /// - `HFS_MONGODB_URI` (alias)
    /// - `HFS_DATABASE_URL` (fallback)
    /// - `HFS_MONGODB_DATABASE` (default: `helios`)
    /// - `HFS_MONGODB_MAX_CONNECTIONS` (default: the URI's `maxPoolSize`, else `10`)
    /// - `HFS_MONGODB_CONNECT_TIMEOUT_MS` (default: the URI's `connectTimeoutMS`, else `5000`)
    /// - `HFS_MONGODB_SERVER_SELECTION_TIMEOUT_MS` (default: the URI's
    ///   `serverSelectionTimeoutMS`, else `15000`)
    /// - `HFS_MONGODB_MAX_INCLUDED_RESOURCES` (default: `1000`)
    /// - `HFS_MONGODB_INDEX_BUILD` (default: `background`; `inline` | `off`)
    /// - `HFS_MONGODB_REINDEX_OVERLAP` (default: `true`)
    /// - `HFS_MONGODB_REINDEX_PREPARE_THREADS` (default: `0` = cores − 1, 1–4)
    /// - `HFS_MONGODB_REINDEX_PREFETCH` (default: `true`)
    /// - `HFS_MONGODB_MAX_CONCURRENT_TRANSACTION_BUNDLES` (default: 4; 0 = no limit)
    /// - `HFS_MONGODB_TRANSACTION_BUNDLE_DEFERRED_INDEX_ENTRIES` (default: auto = the
    ///   admission room, 4000; off/0 = never). A caller other than `hfs` that leaves
    ///   this on must call `MongoBackend::repair_deferred_search_index` periodically.
    /// - `HFS_MONGODB_TRANSACTION_BUNDLE_MAX_PAYLOAD_BYTES` (default: unset = off;
    ///   `0`/`off` = off)
    /// - `HFS_MONGODB_BROAD_SEARCH_CONCURRENCY` (default: unset, no limit)
    /// - `HFS_MONGODB_COUNT_BY_TENANT_MAX_TIME_MS` (default: `25000`)
    /// - `HFS_MONGODB_SOF_CURSOR_BATCH_SIZE` (default: `512`; 1 to 100000)
    pub fn from_env() -> StorageResult<Self> {
        let connection_string = std::env::var("HFS_MONGODB_URL")
            .or_else(|_| std::env::var("HFS_MONGODB_URI"))
            .or_else(|_| std::env::var("HFS_DATABASE_URL"))
            .unwrap_or_else(|_| default_connection_string());

        let database_name =
            std::env::var("HFS_MONGODB_DATABASE").unwrap_or_else(|_| default_database_name());

        let max_connections = std::env::var("HFS_MONGODB_MAX_CONNECTIONS")
            .ok()
            .and_then(|v| v.parse::<u32>().ok());

        let connect_timeout_ms = std::env::var("HFS_MONGODB_CONNECT_TIMEOUT_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok());

        let server_selection_timeout_ms = std::env::var("HFS_MONGODB_SERVER_SELECTION_TIMEOUT_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok());

        let max_included_resources = std::env::var("HFS_MONGODB_MAX_INCLUDED_RESOURCES")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or_else(default_max_included_resources)
            .max(1);

        let index_build = IndexBuildMode::from_env().map_err(|message| {
            StorageError::Backend(BackendError::Internal {
                backend_name: "mongodb".to_string(),
                message,
                source: None,
            })
        })?;

        let mut config = MongoBackendConfig {
            connection_string,
            database_name,
            max_connections,
            connect_timeout_ms,
            server_selection_timeout_ms,
            max_included_resources,
            index_build,
            ..Default::default()
        };

        config
            .apply_reindex_env(|n| std::env::var(n).ok())
            .and_then(|()| config.apply_search_env(|n| std::env::var(n).ok()))
            .and_then(|()| config.apply_count_env(|n| std::env::var(n).ok()))
            .map_err(|message| {
                StorageError::Backend(BackendError::Internal {
                    backend_name: "mongodb".to_string(),
                    message,
                    source: None,
                })
            })?;

        config
            .apply_transaction_bundle_env(|n| std::env::var(n).ok())
            .map_err(|message| {
                StorageError::Backend(BackendError::Internal {
                    backend_name: "mongodb".to_string(),
                    message,
                    source: None,
                })
            })?;

        Self::new(config)
    }

    fn validate_connection_string(connection_string: &str) -> StorageResult<()> {
        let uri = connection_string.trim();
        if uri.is_empty() {
            return Err(StorageError::Backend(BackendError::ConnectionFailed {
                backend_name: "mongodb".to_string(),
                message: "MongoDB connection string cannot be empty".to_string(),
            }));
        }

        if !Self::looks_like_mongodb_uri(uri) {
            // Malformed connection strings may contain credentials (#2139).
            tracing::warn!(
                "MongoDB connection string does not start with mongodb:// or mongodb+srv://"
            );
        }

        Ok(())
    }

    fn looks_like_mongodb_uri(connection_string: &str) -> bool {
        connection_string.starts_with("mongodb://")
            || connection_string.starts_with("mongodb+srv://")
    }

    fn initialize_search_registry(
        registry: &Arc<RwLock<SearchParameterRegistry>>,
        config: &MongoBackendConfig,
    ) {
        let loader = SearchParameterLoader::new(config.fhir_version);
        let mut reg = registry.write();

        let mut fallback_count = 0;
        let mut spec_count = 0;
        let mut spec_file: Option<PathBuf> = None;
        let mut custom_count = 0;
        let mut custom_files: Vec<String> = Vec::new();

        // 1. Load minimal embedded fallback params.
        match loader.load_embedded() {
            Ok(params) => {
                for param in params {
                    if reg.register(param).is_ok() {
                        fallback_count += 1;
                    }
                }
            }
            Err(e) => {
                tracing::error!("Failed to load embedded SearchParameters: {}", e);
            }
        }

        // 2. Load spec file params.
        let data_dir = config
            .data_dir
            .clone()
            .unwrap_or_else(|| PathBuf::from("./data"));
        let spec_filename = loader.spec_filename();
        let spec_path = data_dir.join(spec_filename);
        match loader.load_from_spec_file(&data_dir) {
            Ok(params) => {
                for param in params {
                    if reg.register(param).is_ok() {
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

        // 3. Load custom SearchParameters.
        match loader.load_custom_from_directory_with_files(&data_dir) {
            Ok((params, files)) => {
                for param in params {
                    if reg.register(param).is_ok() {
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

        let resource_type_count = reg.resource_types().len();
        let spec_info = spec_file
            .map(|p| format!(" from {}", p.display()))
            .unwrap_or_default();
        let custom_info = if custom_files.is_empty() {
            String::new()
        } else {
            format!(" [{}]", custom_files.join(", "))
        };

        tracing::info!(
            "MongoDB SearchParameter registry initialized: {} total ({} spec{}, {} fallback, {} custom{}) covering {} resource types",
            reg.len(),
            spec_count,
            spec_info,
            fallback_count,
            custom_count,
            custom_info,
            resource_type_count
        );
    }

    /// Initializes the MongoDB schema/index bootstrap for this backend.
    ///
    /// Inline-class indexes are created before this returns. The
    /// generation-4 `search_index` indexes are built by `SearchIndexBuilder`,
    /// which moves any contained rows out of `search_index` first, in every
    /// mode (#1160): spawned and left running in `background` mode, awaited
    /// in `inline` mode, and only inspected in `off` mode (see
    /// `IndexBuildMode`). `idx_resources_missing_params` follows the same
    /// mode from its own task, `MissingIndexBuilder` (#2001). Before it
    /// spawns `SearchIndexBuilder` it reads what `search_index` held at boot,
    /// so the #1391 reindex reminder only counts rows that were there before
    /// this boot could write (#2268).
    ///
    /// With `search_offloaded` (mongo-es) none of that is built: the
    /// `search_index` indexes, `SearchIndexBuilder` and `MissingIndexBuilder`
    /// are all skipped, and readiness does not require them (#2289).
    ///
    /// The first command is a `ping`, so a server that cannot be reached
    /// fails with the driver error still in hand, and that error is logged at
    /// `error` before the driver-free `Unavailable` is returned (#2325).
    pub async fn init_schema(&self) -> StorageResult<()> {
        let db = self.get_database().await?;
        // `hfs` exits with what `init_schema` returns. For an unreachable server
        // that is the driver-free `Unavailable`, whose driver error is only in a
        // `warn` line that `HFS_LOG_LEVEL=error` hides. This first command fails
        // with the driver error still in hand, and logging it at `error` keeps the
        // cause of a failed start at every log level (#2325).
        if let Err(err) = db.run_command(doc! { "ping": 1_i32 }).await {
            tracing::error!(
                error = %err,
                "MongoDB startup check failed; schema initialization stopped"
            );
            return Err(StorageError::Backend(classify_mongodb_error(
                "Failed to initialize the schema",
                err,
            )));
        }
        schema::initialize_schema_async(&db, self.config.search_offloaded).await?;

        let mut missing_tx = self.missing_index_tx.lock().await.take();
        if (!self.config.missing_metadata || self.config.search_offloaded)
            && let Some(tx) = missing_tx.take()
        {
            // Disabled (#2006) or search offloaded (#2289): nothing reads or
            // maintains the index, so it is neither built nor required. An
            // existing one is left in place.
            let _ = tx.send(Some(BuildOutcome::Skipped {
                missing: Vec::new(),
            }));
        }
        let missing_handle = missing_tx.map(|tx| {
            let builder = MissingIndexBuilder::new(db.clone(), self.config.index_build);
            tokio::spawn(async move {
                let outcome = builder.run().await;
                let _ = tx.send(Some(outcome));
            })
        });

        // Taken once: `init_schema` runs once per backend instance (boot). A
        // second call finds `None` here and skips spawning another build —
        // `search_index_rx` still carries the first build's outcome.
        let mut tx = self.search_index_tx.lock().await.take();
        if self.config.search_offloaded
            && let Some(tx) = tx.take()
        {
            // Search runs in Elasticsearch (#2289): `search_index` stays empty
            // and unread, so its value indexes are neither built nor hinted.
            let _ = tx.send(Some(BuildOutcome::Skipped {
                missing: Vec::new(),
            }));
        }
        if let Some(tx) = tx {
            // Read before the builder is spawned, so before any write of this
            // boot: in `background` mode the server takes writes while the build
            // runs, and those rows are not an upgrade's (#2268).
            let rows_at_boot = SearchIndexBuilder::rows_at_boot(&db).await;
            // The marker may already be set by an earlier boot: raise the flag
            // now so readers do not wait for the builder task to reach it.
            if matches!(super::schema::references_normalized(&db).await, Ok(true)) {
                self.references_normalized_flag()
                    .store(true, std::sync::atomic::Ordering::Release);
            }
            let builder =
                SearchIndexBuilder::new(db.clone(), self.config.index_build, rows_at_boot)
                    .with_references_flag(self.references_normalized_flag())
                    .with_existing_readiness_flag(Arc::clone(&self.existing_search_indexes_ready))
                    .with_tuple_index_flags(self.composite_tuple_index_flags.clone());
            // An already-maintained database can use its verified existing
            // indexes as soon as boot returns, before the new index builds.
            if let Err(error) = builder.prime_existing_readiness().await {
                tracing::warn!(
                    %error,
                    "could not verify existing search indexes at boot; keeping fallback plans"
                );
            }
            let handle = tokio::spawn(async move {
                let outcome = builder.run().await;
                let _ = tx.send(Some(outcome));
            });
            if self.config.index_build == IndexBuildMode::Inline {
                handle.await.map_err(|e| {
                    StorageError::Backend(BackendError::Internal {
                        backend_name: "mongodb".to_string(),
                        message: format!("search_index build task panicked: {e}"),
                        source: None,
                    })
                })?;
                if let Some(BuildOutcome::Failed { message }) =
                    self.search_index_rx.borrow().clone()
                {
                    return Err(StorageError::Backend(BackendError::Internal {
                        backend_name: "mongodb".to_string(),
                        message,
                        source: None,
                    }));
                }
            }
        }

        if let Some(handle) = missing_handle
            && self.config.index_build == IndexBuildMode::Inline
        {
            handle.await.map_err(|e| {
                StorageError::Backend(BackendError::Internal {
                    backend_name: "mongodb".to_string(),
                    message: format!("missing_params index build task panicked: {e}"),
                    source: None,
                })
            })?;
            if let Some(BuildOutcome::Failed { message }) = self.missing_index_rx.borrow().clone() {
                return Err(StorageError::Backend(BackendError::Internal {
                    backend_name: "mongodb".to_string(),
                    message,
                    source: None,
                }));
            }
        }

        // Populate the per-tenant stored-param cache so the registries can build
        // each tenant's overlay lazily.
        self.reload_stored_cache().await?;
        Ok(())
    }

    /// Existing value-index plans remain available after their specifications
    /// are verified, even while the additive date-end index is unavailable.
    /// No extra listIndexes request is needed on the search path.
    pub(super) fn search_indexes_ready(&self) -> bool {
        self.existing_search_indexes_ready
            .load(std::sync::atomic::Ordering::Acquire)
            || self.date_end_index_ready()
    }

    /// Whether the generation-9 tuple index `idx_search_composite_tuple_qty_v2`
    /// is ready to hint (#3438): the background `tuple_code` coverage check
    /// waits for it, the `$reindex` marker check runs unhinted until then,
    /// and the tuple search hints it from then on
    /// ([`super::search_index_builder::TupleIndexFlags::tuple_hint`]).
    pub(super) fn composite_tuple_index_ready(&self) -> bool {
        self.composite_tuple_index_flags.hint_ready()
    }

    /// Whether some tuple index can serve the tuple path (#3438):
    /// `idx_search_composite_tuple_qty_v2` or generation 6's
    /// `idx_search_composite_tuple_qty`, present and built. Without one the
    /// planner keeps pair validation.
    pub(super) fn composite_tuple_search_index_usable(&self) -> bool {
        self.composite_tuple_index_flags.usable()
    }

    /// The tuple-index flags, shared with the builder and the coverage check.
    pub(super) fn composite_tuple_index_flags(
        &self,
    ) -> &super::search_index_builder::TupleIndexFlags {
        &self.composite_tuple_index_flags
    }

    /// Overrides what the builder published about the tuple index. For tests:
    /// the coverage check while the index builds, without a slow build.
    #[doc(hidden)]
    pub fn set_composite_tuple_index_ready_for_tests(&self, ready: bool) {
        self.composite_tuple_index_flags.set_hint_ready(ready);
    }

    /// Overrides whether some tuple index serves the tuple path. For tests:
    /// a database with neither tuple index, without dropping one.
    #[doc(hidden)]
    pub fn set_composite_tuple_search_index_usable_for_tests(&self, usable: bool) {
        self.composite_tuple_index_flags.set_usable(usable);
    }

    /// `(hint_ready, usable)` of the tuple-index flags. For tests.
    #[doc(hidden)]
    pub fn composite_tuple_index_flags_for_tests(&self) -> (bool, bool) {
        (
            self.composite_tuple_index_flags.hint_ready(),
            self.composite_tuple_index_flags.usable(),
        )
    }

    /// Every use of `idx_search_date_end` waits for the full current build:
    /// the descending-date walks (filtered and unfiltered) and the hint on
    /// date filters bounded on the range end (`gt`; `ge`/`ne` leave the choice
    /// to the planner). Until then those searches keep their previous plan,
    /// `idx_search_date_v3` included. Keeping this separate prevents the
    /// existing-index flag from enabling them.
    pub(super) fn date_end_index_ready(&self) -> bool {
        matches!(
            self.search_index_rx.borrow().as_ref(),
            Some(BuildOutcome::UpToDate | BuildOutcome::Built { .. })
        )
    }

    /// Whether the normalization of `search_index.value_reference` (#2394) is
    /// complete (completion marker set) **and** the index behind the
    /// `value_reference_target` arm is usable. Only then may a reader drop
    /// the `_history` and absolute-URL regex arms for exact `$in` matches;
    /// otherwise it must keep the legacy arms, which answer both shapes.
    pub(super) fn references_normalized(&self) -> bool {
        self.references_marker_set() && self.search_indexes_ready()
    }

    /// Whether the completion marker is set, regardless of index readiness.
    /// Enough for `search_index_contained`, which has no reference index.
    pub(super) fn references_marker_set(&self) -> bool {
        self.references_normalized
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Shared handle the `search_index` builder uses to publish the marker.
    pub(super) fn references_normalized_flag(&self) -> Arc<std::sync::atomic::AtomicBool> {
        Arc::clone(&self.references_normalized)
    }

    /// `:missing=true` may use `missing_params` metadata, and hint
    /// `idx_resources_missing_params`, only once `MissingIndexBuilder` has
    /// confirmed the index is built and visible (#2001). Until then it takes
    /// the value-index route, which returns the same results.
    pub(super) fn missing_params_index_ready(&self) -> bool {
        matches!(
            self.missing_index_rx.borrow().as_ref(),
            Some(BuildOutcome::UpToDate | BuildOutcome::Built { .. })
        )
    }

    /// Waits for the post-boot `idx_resources_missing_params` build started
    /// by `init_schema` and returns its outcome; `None` if `init_schema` has
    /// not run. Same contract as [`Self::wait_for_search_index_build`].
    pub async fn wait_for_missing_index_build(&self) -> Option<BuildOutcome> {
        if self.missing_index_tx.lock().await.is_some() {
            return None;
        }
        let mut rx = self.missing_index_rx.clone();
        loop {
            if let Some(outcome) = rx.borrow().clone() {
                return Some(outcome);
            }
            if rx.changed().await.is_err() {
                return Some(BuildOutcome::Failed {
                    message: "missing_params index build task ended without reporting".to_string(),
                });
            }
        }
    }

    /// Waits for the post-boot `search_index` build started by `init_schema`
    /// and returns its outcome; `None` if `init_schema` has not run. Safe to
    /// call repeatedly: the outcome is kept. Holds no lock across an `.await`,
    /// so it is safe to cancel (e.g. the caller's future is dropped mid-wait).
    pub async fn wait_for_search_index_build(&self) -> Option<BuildOutcome> {
        {
            let sender = self.search_index_tx.lock().await;
            if sender.is_some() {
                // init_schema hasn't taken the sender yet, so it hasn't run.
                return None;
            }
        }
        let mut rx = self.search_index_rx.clone();
        loop {
            if let Some(outcome) = rx.borrow().clone() {
                return Some(outcome);
            }
            // `Err` means the sender was dropped without ever sending: the
            // spawned task ended (e.g. panicked) before publishing an outcome.
            if rx.changed().await.is_err() {
                return Some(BuildOutcome::Failed {
                    message: "search_index build task ended without reporting".to_string(),
                });
            }
        }
    }

    /// The filter [`Self::reload_stored_cache_for_tenant`] reads one tenant's
    /// stored SearchParameters with. It bounds `tenant_id`, so it is answered
    /// by `idx_resources_type_scan` (`tenant_id, resource_type, is_deleted,
    /// …`) instead of a `COLLSCAN` over every tenant's resources (#1764).
    ///
    /// `#[doc(hidden)] pub` only so the integration tests can `explain` the
    /// exact filter and pin that it seeks by `tenant_id`.
    #[doc(hidden)]
    pub fn stored_search_parameters_filter(tenant_id: &str) -> mongodb::bson::Document {
        mongodb::bson::doc! {
            "tenant_id": tenant_id,
            "resource_type": "SearchParameter",
            "is_deleted": false,
        }
    }

    /// Reloads every tenant's stored active SearchParameters into the sync
    /// `stored_by_tenant` cache (grouped by tenant), then drops the cached
    /// per-tenant registries so they rebuild against the fresh overlay.
    ///
    /// Used at startup and by the TTL refresh. Every index on `resources`
    /// except `idx_resources_live_tenant` (#1910) leads with `tenant_id`. That
    /// one leads with `is_deleted`, so for a tenant-less query it can at most
    /// narrow to `is_deleted: false`, i.e. fetch every live resource. A single
    /// tenant-less query would therefore read the whole collection (#1764).
    /// Instead this lists the tenants with a `distinct` on
    /// `tenant_id` (a `DISTINCT_SCAN` of the identity index) and then seeks
    /// each tenant's SearchParameters on its own, so the cost follows the
    /// number of tenants and SearchParameters, not the size of `resources`.
    pub(crate) async fn reload_stored_cache(&self) -> StorageResult<usize> {
        use mongodb::bson::{Bson, Document, doc};

        let db = self.get_database().await?;
        let collection = db.collection::<Document>(Self::RESOURCES_COLLECTION);
        let tenant_ids = collection
            .distinct("tenant_id", doc! {})
            .await
            .map_err(|e| {
                crate::error::StorageError::Backend(BackendError::Internal {
                    backend_name: "mongodb".to_string(),
                    message: format!("Failed to list tenants for SearchParameters: {}", e),
                    source: None,
                })
            })?;

        let mut by_tenant: std::collections::HashMap<String, Vec<SearchParameterDefinition>> =
            std::collections::HashMap::new();
        let mut count = 0;
        for tenant_id in tenant_ids {
            let Bson::String(tenant_id) = tenant_id else {
                continue;
            };
            let defs = self
                .load_stored_search_parameters(&collection, &tenant_id)
                .await?;
            if !defs.is_empty() {
                count += defs.len();
                by_tenant.insert(tenant_id, defs);
            }
        }

        *self.stored_by_tenant.write() = by_tenant;
        self.registries.invalidate_all();
        self.probe_cache.clear();
        Ok(count)
    }

    /// Reloads one tenant's stored active SearchParameters into the sync
    /// `stored_by_tenant` cache, then drops only that tenant's cached registry
    /// so it rebuilds against the fresh overlay on next access.
    ///
    /// The SearchParameter write paths call this with the writing tenant: a
    /// write in one tenant cannot change another tenant's overlay, so there is
    /// no reason to reload (or invalidate) the others (#1764).
    pub(crate) async fn reload_stored_cache_for_tenant(
        &self,
        tenant_id: &str,
    ) -> StorageResult<usize> {
        use mongodb::bson::Document;

        let db = self.get_database().await?;
        let collection = db.collection::<Document>(Self::RESOURCES_COLLECTION);
        let defs = self
            .load_stored_search_parameters(&collection, tenant_id)
            .await?;
        let count = defs.len();

        {
            let mut stored = self.stored_by_tenant.write();
            if defs.is_empty() {
                stored.remove(tenant_id);
            } else {
                stored.insert(tenant_id.to_string(), defs);
            }
        }
        self.registries.invalidate(tenant_id);
        self.probe_cache.clear();
        Ok(count)
    }

    /// Reads `tenant_id`'s live, `active` stored SearchParameters, skipping
    /// any document that cannot be read or parsed.
    async fn load_stored_search_parameters(
        &self,
        collection: &mongodb::Collection<mongodb::bson::Document>,
        tenant_id: &str,
    ) -> StorageResult<Vec<SearchParameterDefinition>> {
        use crate::search::registry::{SearchParameterSource, SearchParameterStatus};

        let mut cursor = collection
            .find(Self::stored_search_parameters_filter(tenant_id))
            .await
            .map_err(|e| {
                crate::error::StorageError::Backend(BackendError::Internal {
                    backend_name: "mongodb".to_string(),
                    message: format!("Failed to query SearchParameters: {}", e),
                    source: None,
                })
            })?;

        let loader = SearchParameterLoader::new(self.config.fhir_version);
        let mut defs = Vec::new();
        while cursor.advance().await.map_err(|e| {
            crate::error::StorageError::Backend(BackendError::Internal {
                backend_name: "mongodb".to_string(),
                message: format!("SearchParameter cursor advance: {}", e),
                source: None,
            })
        })? {
            let document = match cursor.deserialize_current() {
                Ok(document) => document,
                Err(e) => {
                    tracing::warn!("Failed to read SearchParameter document: {}", e);
                    continue;
                }
            };
            let Ok(payload) = document.get_document("data") else {
                tracing::warn!("Stored SearchParameter document has no data payload");
                continue;
            };
            let json = match super::storage::document_to_value(payload) {
                Ok(json) => json,
                Err(e) => {
                    tracing::warn!("Failed to convert SearchParameter payload: {}", e);
                    continue;
                }
            };
            if let Ok(mut def) = loader.parse_resource(&json)
                && def.status == SearchParameterStatus::Active
            {
                def.source = SearchParameterSource::Stored;
                defs.push(def);
            }
        }
        Ok(defs)
    }

    /// TTL-cache refresh (#235): reload the stored-param cache and drop the
    /// cached per-tenant registries.
    pub async fn refresh_stored_search_parameters(&self) -> StorageResult<usize> {
        self.reload_stored_cache().await
    }

    /// Creates a MongoDB client from backend configuration.
    /// Returns the shared MongoDB client for this backend.
    pub(crate) async fn get_client(&self) -> StorageResult<Client> {
        self.client
            .get_or_try_init(|| {
                connect_client_with_stats(
                    &self.config,
                    Some(self.topology_event_handler()),
                    Some(&self.pool_stats),
                )
            })
            .await
            .cloned()
    }

    /// The pool counters fed by this backend's CMAP handler (#2284). Sample
    /// [`MongoPoolStats::snapshot`](super::pool_stats::MongoPoolStats::snapshot)
    /// at scrape time.
    pub fn pool_stats(&self) -> &Arc<super::pool_stats::MongoPoolStats> {
        &self.pool_stats
    }

    /// Returns a handle to the shared client cell, so collaborators constructed
    /// from `&self` (e.g. the in-DB SOF runner) can lazily initialise and reuse
    /// the same pooled client.
    pub(crate) fn client_cell(&self) -> Arc<OnceCell<Client>> {
        Arc::clone(&self.client)
    }

    /// The handler for this backend's client's topology (SDAM) events (#2411):
    /// it forgets the kept transactional `hello` answer when the driver reports
    /// a server as unreachable, as a standalone server or as a replica-set
    /// member without a configuration (see `topology_events`). Each
    /// collaborator that can build the shared client ([`Self::client_cell`])
    /// passes it to [`connect_client`].
    pub(super) fn topology_event_handler(&self) -> EventHandler<SdamEvent> {
        super::topology_events::write_topology_event_handler(Arc::clone(&self.write_topology))
    }

    /// Returns the configured MongoDB database handle.
    ///
    /// `#[doc(hidden)] pub` rather than `pub(crate)` only so the out-of-crate
    /// bulk-export window tests (`tests/mongodb_tests.rs`) can pin a stored
    /// resource's `last_updated` and assert on `_since`/`_until` without
    /// depending on wall-clock timing. It hands out a raw database handle that
    /// bypasses tenant scoping, so it is not stable API — workspace callers
    /// should use the `ResourceStorage`/`SearchProvider` methods instead.
    #[doc(hidden)]
    pub async fn get_database(&self) -> StorageResult<Database> {
        let client = self.get_client().await?;
        Ok(client.database(&self.config.database_name))
    }

    /// Returns the backend configuration.
    pub fn config(&self) -> &MongoBackendConfig {
        &self.config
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

    /// A value extractor over a tenant's registry.
    pub(crate) fn tenant_extractor(&self, tenant_id: &str) -> SearchParameterExtractor {
        SearchParameterExtractor::new(self.tenant_registry(tenant_id), self.config.fhir_version)
    }

    /// Returns whether search indexing is offloaded to a secondary backend.
    pub fn is_search_offloaded(&self) -> bool {
        self.config.search_offloaded
    }

    /// Sets the search-offloaded flag.
    pub fn set_search_offloaded(&mut self, offloaded: bool) {
        self.config.search_offloaded = offloaded;
    }

    /// The entry count from which a transaction Bundle writes its search rows
    /// after the commit (#1975), or `None` when no Bundle does.
    ///
    /// Resolved once from
    /// [`MongoBackendConfig::transaction_bundle_deferred_index_entries`] and
    /// the admission room. `None` while search is offloaded, because the
    /// offloaded backend writes no rows in the transaction to defer; that is
    /// checked on every call, as the composite sets the flag after construction.
    pub fn deferred_search_index_min_entries(&self) -> Option<usize> {
        if self.is_search_offloaded() {
            return None;
        }
        self.deferred_index_min_entries
    }

    /// What the post-commit search-row steps of deferred transaction Bundles
    /// (#1975) have done on this instance since it was created: how many ran,
    /// the rows they wrote, their own wall time, and how many left work to the
    /// repair (#2036). The same numbers feed the
    /// `mongodb_deferred_search_index_*` metrics, but these are per instance
    /// and can be read back: take a snapshot before a Bundle and one after,
    /// and subtract with
    /// [`DeferredIndexStepTotals::since`](super::DeferredIndexStepTotals::since).
    pub fn deferred_index_step_totals(&self) -> super::DeferredIndexStepTotals {
        self.deferred_step_counters.snapshot()
    }
}

/// Connection wrapper for MongoDB.
#[derive(Clone)]
pub struct MongoConnection {
    pub(crate) database: Database,
}

impl Debug for MongoConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MongoConnection")
            .field("database", &self.database.name())
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl Backend for MongoBackend {
    type Connection = MongoConnection;

    fn kind(&self) -> BackendKind {
        BackendKind::MongoDB
    }

    fn name(&self) -> &'static str {
        "mongodb"
    }

    fn supports(&self, capability: BackendCapability) -> bool {
        Self::declared_capabilities().contains(&capability)
    }

    fn capabilities(&self) -> Vec<BackendCapability> {
        Self::declared_capabilities()
    }

    async fn acquire(&self) -> Result<Self::Connection, BackendError> {
        let client = self
            .get_client()
            .await
            .map_err(|e| BackendError::ConnectionFailed {
                backend_name: "mongodb".to_string(),
                message: e.to_string(),
            })?;
        let database = client.database(&self.config.database_name);
        Ok(MongoConnection { database })
    }

    async fn release(&self, _conn: Self::Connection) {
        // MongoDB connection pooling is managed by the client internally.
    }

    async fn health_check(&self) -> Result<(), BackendError> {
        if !Self::looks_like_mongodb_uri(&self.config.connection_string) {
            return Err(BackendError::Unavailable {
                backend_name: "mongodb".to_string(),
                message: "Invalid MongoDB connection string format".to_string(),
            });
        }

        let db = self.get_database().await.map_err(|e| {
            crate::error::mongodb_unavailable_detail("Unable to create database handle", None, &e)
        })?;

        db.run_command(doc! { "ping": 1_i32 })
            .await
            .map_err(|e| crate::error::mongodb_unavailable("Health check failed", &e))?;

        Ok(())
    }

    async fn initialize(&self) -> Result<(), BackendError> {
        self.init_schema()
            .await
            .map_err(|e| BackendError::Internal {
                backend_name: "mongodb".to_string(),
                message: format!("Failed to initialize schema: {}", e),
                source: None,
            })
    }

    async fn migrate(&self) -> Result<(), BackendError> {
        let db = self
            .get_database()
            .await
            .map_err(|e| BackendError::Internal {
                backend_name: "mongodb".to_string(),
                message: format!("Failed to acquire database for migration: {}", e),
                source: None,
            })?;

        schema::migrate_schema_async(&db, self.config.search_offloaded)
            .await
            .map_err(|e| BackendError::Internal {
                backend_name: "mongodb".to_string(),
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

impl MongoBackend {
    /// Returns the search modifiers the MongoDB backend actually honors for a
    /// parameter type.
    ///
    /// `:missing` (true and false) and token `:not` ARE implemented (#881):
    /// both are resolved generically in `search_impl::matching_resource_ids`
    /// from search-index-entry presence/absence and positive-filter
    /// complement respectively, *before* any type-specific value parsing
    /// runs — which is why `:missing` is safe to advertise on date/number/
    /// quantity even though a literal `"true"`/`"false"` value would fail
    /// their parsers. They are advertised on exactly the types
    /// `SearchModifier::is_valid_for` permits (the same gate
    /// `search_query_builder` uses to reject a modifier before it reaches any
    /// backend): `:missing` on every index-backed type (string, token, date,
    /// number, quantity, reference, uri), `:not` on token only. Composite
    /// search itself is served (#1206) by the grouped `(resource_id,
    /// composite_group)` pair check in `matching_resource_ids`;
    /// `missing_presence_filter` would serve `:missing` on a composite for a
    /// direct `SearchProvider` caller, but over REST every modifier on a
    /// composite is rejected upstream by `SearchModifier::is_valid_for`; the
    /// backend itself rejects every composite modifier other than
    /// `:missing` in `validate_query_support`. Special params stay
    /// unadvertised for both because they are never indexed by value.
    ///
    /// `_id` and `_lastUpdated` take a different route and are no longer
    /// imprecise here (#1055). `matching_resource_ids` skips them by name and
    /// hands them to `build_resource_id_condition` /
    /// `build_resource_last_updated_conditions`, which now honour the
    /// modifiers this function advertises for them: `:not` and `:missing` on
    /// `_id`, `:missing` on `_lastUpdated`. Anything else on those two names
    /// is rejected with `UnsupportedModifier` rather than silently degrading
    /// to a positive match — which is what `_id:not` used to do, returning
    /// exactly the resource the caller asked to exclude.
    ///
    /// One residual imprecision: this function is keyed on parameter *type*,
    /// so the Token arm advertises `text`/`code-text` for every token param
    /// including `_id` (via its Token fallback), while
    /// `validate_query_support` now rejects `_id:text`. Advertised-but-
    /// rejected is a visible 400 rather than the old silent wrong answer;
    /// narrowing it would need a name-aware capability path.
    ///
    /// `:above`/`:below` are implemented for `uri` (#1002) and `reference`
    /// (#1408): `build_uri_filter` / `build_reference_filter` resolve them
    /// segment-aware, mirroring SQLite and Elasticsearch, so they are
    /// advertised there. Token `:of-type` and reference `:identifier` are
    /// served too (#1408) — the latter by `resolve_reference_identifier` in
    /// `matching_resource_ids`, ahead of the filter builders — as is the
    /// reference `:[type]` qualifier, which like on the other backends is not
    /// a named modifier and so is not listed. `:in`/`:not-in` stay
    /// unimplemented and unadvertised for every type (rejected outright by
    /// `validate_query_support`), as do token `:above`/`:below` (terminology
    /// subsumption) and `:text-advanced` on token and reference — each still
    /// hits an `UnsupportedModifier` catch-all in its type-specific builder.
    pub(super) fn modifiers_for_type(param_type: SearchParamType) -> Vec<&'static str> {
        match param_type {
            SearchParamType::String => vec!["exact", "contains", "text", "missing"],
            SearchParamType::Token => vec!["text", "code-text", "of-type", "not", "missing"],
            SearchParamType::Reference => vec![
                "identifier",
                "contains",
                "text",
                "code-text",
                "below",
                "above",
                "missing",
            ],
            SearchParamType::Uri => vec!["exact", "contains", "below", "above", "missing"],
            SearchParamType::Date | SearchParamType::Number | SearchParamType::Quantity => {
                vec!["missing"]
            }
            SearchParamType::Composite | SearchParamType::Special => vec![],
        }
    }
}

impl SearchCapabilityProvider for MongoBackend {
    fn resource_search_capabilities(
        &self,
        resource_type: &str,
    ) -> Option<ResourceSearchCapabilities> {
        let params = {
            let registry = self.base_registry().read();
            registry.get_active_params(resource_type)
        };
        let common_params = {
            let registry = self.base_registry().read();
            registry.get_active_params("Resource")
        };
        if params.is_empty() && common_params.is_empty() {
            return None;
        }

        let mut search_params = Vec::new();
        for param in &params {
            let mut cap = SearchParamFullCapability::new(&param.code, param.param_type)
                .with_definition(&param.url)
                .with_modifiers(Self::modifiers_for_type(param.param_type));
            if let Some(ref targets) = param.target {
                cap = cap.with_targets(targets.iter().map(|s| s.as_str()));
            }
            search_params.push(cap);
        }
        for param in &common_params {
            if !search_params.iter().any(|p| p.name == param.code) {
                search_params.push(
                    SearchParamFullCapability::new(&param.code, param.param_type)
                        .with_definition(&param.url)
                        .with_modifiers(Self::modifiers_for_type(param.param_type)),
                );
            }
        }

        Some(
            ResourceSearchCapabilities::new(resource_type)
                .with_special_params(vec![SpecialSearchParam::Id])
                .with_include_capabilities(vec![
                    IncludeCapability::Include,
                    IncludeCapability::Revinclude,
                ])
                .with_pagination_capabilities(vec![
                    PaginationCapability::Count,
                    PaginationCapability::Offset,
                    PaginationCapability::MaxPageSize(1000),
                    PaginationCapability::DefaultPageSize(20),
                ])
                .with_result_mode_capabilities(vec![ResultModeCapability::Total])
                .with_param_list(search_params),
        )
    }

    fn global_search_capabilities(&self) -> GlobalSearchCapabilities {
        GlobalSearchCapabilities::new().with_special_params(vec![SpecialSearchParam::Id])
    }
}

#[cfg(test)]
mod capability_tests {
    use super::*;
    use crate::types::{SearchModifier, SearchParameter, SearchValue};

    #[test]
    fn test_modifiers_for_type_reflects_mongo_support() {
        // String honors exact/contains/text, and :missing (#881, presence-only).
        let s = MongoBackend::modifiers_for_type(SearchParamType::String);
        assert!(s.contains(&"exact"));
        assert!(s.contains(&"text"));
        assert!(s.contains(&"missing"));

        // Token honors text/code-text but not the non-spec :code; :not and
        // :missing ARE honored (#881, generically in `matching_resource_ids`),
        // and so is :of-type (#1408). Terminology-backed modifiers are not.
        let t = MongoBackend::modifiers_for_type(SearchParamType::Token);
        assert!(!t.contains(&"code"));
        assert!(t.contains(&"code-text"));
        assert!(t.contains(&"not"));
        assert!(t.contains(&"missing"));
        assert!(t.contains(&"of-type"));
        assert!(!t.contains(&"in"));
        assert!(!t.contains(&"above"));

        // Reference honors contains/text/code-text/missing, and :identifier
        // and :above/:below (#1408).
        let r = MongoBackend::modifiers_for_type(SearchParamType::Reference);
        assert!(r.contains(&"contains"));
        assert!(r.contains(&"text"));
        assert!(r.contains(&"missing"));
        assert!(r.contains(&"identifier"));
        assert!(r.contains(&"above"));
        assert!(r.contains(&"below"));

        // Uri honors exact/contains/missing and :above/:below (#1002,
        // segment-aware in build_uri_filter).
        let u = MongoBackend::modifiers_for_type(SearchParamType::Uri);
        assert!(u.contains(&"contains"));
        assert!(u.contains(&"missing"));
        assert!(u.contains(&"above"));
        assert!(u.contains(&"below"));
    }

    /// Every `SearchParamType` variant paired with a value `matching_resource_ids`
    /// (`search_impl.rs`) can build a *positive* index filter from. Written as
    /// an exhaustive match with no wildcard arm: adding a new `SearchParamType`
    /// variant makes this fail to compile, which is the point — it forces the
    /// author to also decide what `modifiers_for_type` should advertise for it,
    /// rather than silently skipping it in these tests.
    fn sample_value_for(param_type: SearchParamType) -> &'static str {
        match param_type {
            SearchParamType::String => "smith",
            SearchParamType::Uri => "http://example.org/x",
            SearchParamType::Number => "5",
            SearchParamType::Date => "2020-01-01",
            SearchParamType::Quantity => "5|http://unitsofmeasure.org|mg",
            SearchParamType::Token => "http://loinc.org|1234-5",
            SearchParamType::Reference => "Patient/123",
            SearchParamType::Composite => "unused-composite-has-no-single-value",
            SearchParamType::Special => "unused-special-has-no-single-value",
        }
    }

    /// All nine `SearchParamType` variants, built through `sample_value_for` so
    /// the exhaustiveness guarantee above actually applies to this list.
    fn all_param_types() -> Vec<SearchParamType> {
        [
            SearchParamType::String,
            SearchParamType::Uri,
            SearchParamType::Number,
            SearchParamType::Date,
            SearchParamType::Quantity,
            SearchParamType::Token,
            SearchParamType::Reference,
            SearchParamType::Composite,
            SearchParamType::Special,
        ]
        .into_iter()
        .inspect(|t| {
            let _ = sample_value_for(*t);
        })
        .collect()
    }

    /// #1054: the CapabilityStatement must advertise `:missing`/`:not` on
    /// exactly the parameter types where a client is actually allowed to send
    /// them. `SearchModifier::is_valid_for` is that gate in production — it is
    /// what `crates/rest/src/extractors/search_query_builder.rs` calls to 400 a
    /// modifier before it ever reaches a backend — so the expected answer is
    /// derived from it rather than hardcoded here. Both modifiers are resolved
    /// generically (type-agnostically) in
    /// `MongoBackend::matching_resource_ids` (`search_impl.rs`, #881): `:missing`
    /// from search-index-entry presence/absence, `:not` from the positive
    /// filter's complement. Neither reaches type-specific value parsing, which
    /// is why `:missing` is safe on date/number/quantity (see
    /// `query_support_tests::missing_is_supported_without_type_specific_value_parsing`
    /// in search_impl.rs) and is not gated here on anything Mongo-specific.
    #[test]
    fn missing_and_not_are_advertised_wherever_the_gate_allows_them() {
        for param_type in all_param_types() {
            let advertised = MongoBackend::modifiers_for_type(param_type);

            assert_eq!(
                advertised.contains(&"missing"),
                SearchModifier::Missing.is_valid_for(param_type),
                "advertised `missing` for {param_type} disagrees with \
                 SearchModifier::Missing::is_valid_for"
            );
            assert_eq!(
                advertised.contains(&"not"),
                SearchModifier::Not.is_valid_for(param_type),
                "advertised `not` for {param_type} disagrees with \
                 SearchModifier::Not::is_valid_for"
            );
        }
    }

    /// Companion guard to the test above: for every modifier `modifiers_for_type`
    /// actually advertises for a type, the Mongo index-filter path must be able
    /// to build a filter from it (never advertise something the query builders
    /// reject), the string must round-trip through `SearchModifier::parse` (no
    /// stray/typo'd modifier spellings), and it must never be one of the four
    /// modifiers `MongoBackend::validate_query_support` (`search_impl.rs`,
    /// private to that module) hard-rejects for every type regardless of
    /// per-type support. This is the closest hermetic stand-in for a literal
    /// cross-check against `validate_query_support`: that method is private to
    /// `search_impl`, which is off-limits for edits this wave, so it cannot be
    /// called directly from here.
    #[test]
    fn advertised_modifiers_are_honored_by_the_mongo_index_path() {
        let backend = MongoBackend::new(MongoBackendConfig::default()).unwrap();

        for param_type in all_param_types() {
            for &modifier_str in &MongoBackend::modifiers_for_type(param_type) {
                // `validate_query_support` (search_impl.rs) rejects `:in`/
                // `:not-in` outright for every parameter type; advertising
                // either would be a straightforward regression back to
                // over-promising. `:above`/`:below` are rejected for every
                // type EXCEPT uri (#1002) and reference (#1408), whose
                // builders resolve them segment-aware.
                assert!(
                    !matches!(modifier_str, "in" | "not-in"),
                    "{param_type} advertises `{modifier_str}`, which \
                     validate_query_support rejects unconditionally"
                );
                assert!(
                    !matches!(modifier_str, "above" | "below")
                        || matches!(
                            param_type,
                            SearchParamType::Uri | SearchParamType::Reference
                        ),
                    "{param_type} advertises `{modifier_str}`, which \
                     validate_query_support rejects for every type except uri and reference"
                );

                // The advertised string must be a real, round-trippable
                // modifier spelling, not a typo or a legacy alias.
                let parsed = SearchModifier::parse(modifier_str).unwrap_or_else(|| {
                    panic!(
                        "{param_type} advertises `{modifier_str}`, which \
                         SearchModifier::parse does not recognize"
                    )
                });
                // `Display` writes `of-type` in its legacy camelCase, which
                // `parse` reads back; every other spelling is its own.
                assert_eq!(
                    SearchModifier::parse(&parsed.to_string()),
                    Some(parsed.clone()),
                    "{param_type}'s advertised `{modifier_str}` does not round-trip \
                     through SearchModifier::parse/Display"
                );
                assert!(
                    parsed.to_string() == modifier_str || modifier_str == "of-type",
                    "{param_type} advertises `{modifier_str}`, which is not the \
                     spelling SearchModifier writes"
                );

                // `:missing` and `:not` are resolved generically in
                // `matching_resource_ids` *before* any type-specific value
                // filter is built (#881: presence-only / positive-complement),
                // so the faithful probe for them clears the modifier rather
                // than setting it — setting it would wrongly fail (e.g. token's
                // `build_token_filter` has no `Missing`/`Not` arm and would hit
                // its `Some(other) => Err(UnsupportedModifier)` catch-all).
                // Reference `:identifier` is resolved there too (#1408), by
                // `resolve_reference_identifier`: it needs the database, which
                // a filter builder does not have, so the builder never sees it.
                let probe_modifier = match modifier_str {
                    "missing" | "not" | "identifier" => None,
                    other => Some(SearchModifier::parse(other).unwrap()),
                };

                let param = SearchParameter {
                    name: "test_param".to_string(),
                    param_type,
                    modifier: probe_modifier,
                    values: vec![SearchValue::eq(sample_value_for(param_type))],
                    ..Default::default()
                };

                let result = backend.build_search_index_filter("t1", "Patient", &param);
                assert!(
                    result.is_ok(),
                    "{param_type} advertises `{modifier_str}` but the Mongo index \
                     filter path rejected it: {:?}",
                    result.err()
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_debug_redacts_connection_string_credentials() {
        let config = MongoBackendConfig {
            connection_string:
                "mongodb://admin:m0ngo-s3cret@mongo.internal:27017/fhir?authSource=x-opt-tok"
                    .to_string(),
            database_name: "fhir_db".to_string(),
            ..Default::default()
        };
        let out = format!("{config:?}");
        assert!(!out.contains("m0ngo-s3cret"), "password leaked: {out}");
        assert!(!out.contains("admin"), "user leaked: {out}");
        assert!(!out.contains("x-opt-tok"), "options leaked: {out}");
        assert!(out.contains("mongo.internal"), "{out}");
        assert!(out.contains("fhir_db"), "{out}");
    }

    /// Parses `uri` into driver options, applies `config` over them, and
    /// returns the result. Non-SRV URIs only, so no DNS is involved.
    async fn resolved_options(uri: &str, config: MongoBackendConfig) -> ClientOptions {
        let mut options = ClientOptions::parse(uri).await.expect("valid uri");
        apply_client_option_defaults(&mut options, &config);
        options
    }

    const FULL_URI: &str = "mongodb://127.0.0.1:27017/?maxPoolSize=200&connectTimeoutMS=1234\
        &serverSelectionTimeoutMS=2345&appName=from-uri&maxIdleTimeMS=3456";

    #[tokio::test]
    async fn uri_options_are_honoured_when_no_variable_is_set() {
        let options = resolved_options(FULL_URI, MongoBackendConfig::default()).await;
        assert_eq!(options.max_pool_size, Some(200));
        assert_eq!(options.connect_timeout, Some(Duration::from_millis(1234)));
        assert_eq!(
            options.server_selection_timeout,
            Some(Duration::from_millis(2345))
        );
        assert_eq!(options.app_name.as_deref(), Some("from-uri"));
        assert_eq!(options.max_idle_time, Some(Duration::from_millis(3456)));
    }

    #[tokio::test]
    async fn explicit_settings_override_the_uri() {
        let config = MongoBackendConfig {
            max_connections: Some(7),
            connect_timeout_ms: Some(11),
            server_selection_timeout_ms: Some(22),
            app_name: Some("from-config".to_string()),
            ..Default::default()
        };
        let options = resolved_options(FULL_URI, config).await;
        assert_eq!(options.max_pool_size, Some(7));
        assert_eq!(options.connect_timeout, Some(Duration::from_millis(11)));
        assert_eq!(
            options.server_selection_timeout,
            Some(Duration::from_millis(22))
        );
        assert_eq!(options.app_name.as_deref(), Some("from-config"));
        // No variable exists for the idle time, so the URI still wins.
        assert_eq!(options.max_idle_time, Some(Duration::from_millis(3456)));
    }

    #[tokio::test]
    async fn defaults_apply_when_neither_uri_nor_variable_sets_an_option() {
        let options =
            resolved_options("mongodb://127.0.0.1:27017", MongoBackendConfig::default()).await;
        assert_eq!(options.max_pool_size, Some(10));
        assert_eq!(options.connect_timeout, Some(Duration::from_millis(5000)));
        assert_eq!(
            options.server_selection_timeout,
            Some(Duration::from_millis(15_000))
        );
        assert_eq!(options.app_name.as_deref(), Some("helios-persistence"));
        assert_eq!(options.max_idle_time, Some(MAX_CONNECTION_IDLE_TIME));
    }

    #[test]
    fn effective_max_pool_size_follows_variable_then_uri_then_default() {
        let config = |uri: &str, max_connections| MongoBackendConfig {
            connection_string: uri.to_string(),
            max_connections,
            ..Default::default()
        };
        assert_eq!(
            config("mongodb://h/?maxPoolSize=200", None).effective_max_pool_size(),
            200
        );
        assert_eq!(
            config("mongodb://h/?maxPoolSize=200", Some(10)).effective_max_pool_size(),
            10
        );
        assert_eq!(config("mongodb://h/", None).effective_max_pool_size(), 10);
    }

    #[test]
    fn bulk_pool_headroom_warning_threshold() {
        assert!(bulk_pool_headroom_low(10, 8));
        assert!(bulk_pool_headroom_low(8, 8));
        assert!(bulk_pool_headroom_low(2, 8));
        assert!(!bulk_pool_headroom_low(12, 8));
        assert!(!bulk_pool_headroom_low(32, 8));
    }

    #[test]
    fn app_name_defaults_to_the_historical_constant() {
        assert_eq!(MongoBackendConfig::default().app_name, None);
        assert_eq!(
            MongoBackendConfig::default().app_name_or_default(),
            "helios-persistence"
        );
    }

    #[test]
    fn config_index_build_defaults_to_background_and_reads_env() {
        assert_eq!(
            MongoBackendConfig::default().index_build,
            IndexBuildMode::Background
        );
        // from_env is process-global; guard the variable.
        //
        // SAFETY: this is the only test in this module that touches the
        // environment; it runs single-threaded relative to itself and
        // restores the variable before returning, so there is no
        // cross-test data race on the process environment.
        unsafe { std::env::set_var("HFS_MONGODB_INDEX_BUILD", "inline") };
        let backend = MongoBackend::from_env().expect("from_env");
        assert_eq!(backend.config().index_build, IndexBuildMode::Inline);
        unsafe { std::env::set_var("HFS_MONGODB_INDEX_BUILD", "nonsense") };
        let err = MongoBackend::from_env().expect_err("invalid mode must be rejected");
        assert!(format!("{err}").contains("HFS_MONGODB_INDEX_BUILD"));
        unsafe { std::env::remove_var("HFS_MONGODB_INDEX_BUILD") };
    }

    #[tokio::test]
    async fn value_index_hints_wait_for_successful_build() {
        let backend = MongoBackend::new(MongoBackendConfig::default()).unwrap();
        assert!(!backend.search_indexes_ready());
        let sender = backend.search_index_tx.lock().await;
        let sender = sender.as_ref().unwrap();
        for (outcome, ready) in [
            (
                BuildOutcome::Failed {
                    message: "failed".into(),
                },
                false,
            ),
            (
                BuildOutcome::Skipped {
                    missing: vec!["idx_search_date_v3".into()],
                },
                false,
            ),
            (BuildOutcome::UpToDate, true),
            (
                BuildOutcome::Built {
                    created: vec![],
                    dropped: vec![],
                },
                true,
            ),
        ] {
            sender.send(Some(outcome)).unwrap();
            assert_eq!(backend.search_indexes_ready(), ready);
            assert_eq!(backend.date_end_index_ready(), ready);
        }
    }

    #[tokio::test]
    async fn verified_existing_indexes_survive_a_pending_skipped_or_failed_date_end_build() {
        let backend = MongoBackend::new(MongoBackendConfig::default()).unwrap();
        backend
            .existing_search_indexes_ready
            .store(true, std::sync::atomic::Ordering::Release);
        assert!(backend.search_indexes_ready());
        assert!(!backend.date_end_index_ready());
        let sender = backend.search_index_tx.lock().await;
        let sender = sender.as_ref().unwrap();
        for outcome in [
            BuildOutcome::Skipped {
                missing: vec![super::super::search_index_catalog::SEARCH_DATE_END_INDEX.into()],
            },
            BuildOutcome::Failed {
                message: "date-end build failed".into(),
            },
        ] {
            sender.send(Some(outcome)).unwrap();
            assert!(backend.search_indexes_ready());
            assert!(!backend.date_end_index_ready());
        }
        backend
            .existing_search_indexes_ready
            .store(false, std::sync::atomic::Ordering::Release);
        assert!(!backend.search_indexes_ready());
        assert!(!backend.date_end_index_ready());
    }

    #[test]
    fn broad_search_admission_is_disabled_unless_configured() {
        for pool in [1, 2, 10] {
            let config = MongoBackendConfig {
                max_connections: Some(pool),
                ..Default::default()
            };
            assert!(
                MongoBackend::new(config)
                    .unwrap()
                    .broad_search_gate
                    .is_none()
            );
        }
        for limit in [2, 3] {
            let config = MongoBackendConfig {
                max_connections: Some(2),
                broad_search_concurrency: Some(limit),
                ..Default::default()
            };
            assert_eq!(
                MongoBackend::new(config)
                    .unwrap()
                    .broad_search_gate
                    .as_ref()
                    .unwrap()
                    .available_permits(),
                limit
            );
        }
        // A near miss of the documented name must not enable the gate; the
        // name here is deliberately not one the backend reads.
        let mut config = MongoBackendConfig::default();
        config
            .apply_search_env(|name| {
                (name == "HFS_MONGODB_BROAD_TOTAL_CONCURRENCY").then(|| "3".into())
            })
            .unwrap();
        assert_eq!(
            config.broad_search_concurrency, None,
            "only HFS_MONGODB_BROAD_SEARCH_CONCURRENCY enables admission"
        );
    }

    #[test]
    fn adaptive_offset_paging_defaults_on_and_accepts_explicit_rollback() {
        let default = MongoBackendConfig::default();
        assert!(default.adaptive_offset_paging);
        let mut serialized = serde_json::to_value(&default).unwrap();
        serialized
            .as_object_mut()
            .unwrap()
            .remove("adaptive_offset_paging");
        assert!(
            serde_json::from_value::<MongoBackendConfig>(serialized)
                .unwrap()
                .adaptive_offset_paging
        );
        for (raw, enabled) in [
            ("true", true),
            (" TRUE ", true),
            ("1", true),
            ("on", true),
            ("false", false),
            (" FALSE ", false),
            ("0", false),
            ("off", false),
            ("", true),
        ] {
            let mut config = default.clone();
            config
                .apply_search_env(|name| {
                    (name == "HFS_MONGODB_ADAPTIVE_OFFSET_PAGING").then(|| raw.to_string())
                })
                .unwrap();
            assert_eq!(config.adaptive_offset_paging, enabled, "{raw:?}");
        }
        let mut disabled = default.clone();
        disabled.adaptive_offset_paging = false;
        disabled.apply_search_env(|_| None).unwrap();
        assert!(!disabled.adaptive_offset_paging);
        assert!(
            MongoBackendConfig::default()
                .apply_search_env(|name| (name == "HFS_MONGODB_ADAPTIVE_OFFSET_PAGING")
                    .then(|| "invalid".to_string()))
                .is_err()
        );
    }

    #[test]
    fn missing_metadata_defaults_on_and_can_be_disabled() {
        let default = MongoBackendConfig::default();
        assert!(default.missing_metadata);
        let mut serialized = serde_json::to_value(&default).unwrap();
        serialized
            .as_object_mut()
            .unwrap()
            .remove("missing_metadata");
        assert!(
            serde_json::from_value::<MongoBackendConfig>(serialized)
                .unwrap()
                .missing_metadata
        );
        for (raw, enabled) in [
            ("on", true),
            (" TRUE ", true),
            ("off", false),
            ("0", false),
            ("", true),
        ] {
            let mut config = default.clone();
            config
                .apply_search_env(|name| {
                    (name == "HFS_MONGODB_MISSING_METADATA").then(|| raw.to_string())
                })
                .unwrap();
            assert_eq!(config.missing_metadata, enabled, "{raw:?}");
        }
        assert!(
            MongoBackendConfig::default()
                .apply_search_env(|name| (name == "HFS_MONGODB_MISSING_METADATA")
                    .then(|| "sometimes".to_string()))
                .is_err()
        );
    }

    #[test]
    fn composite_tuple_auto_check_defaults_on_and_can_be_disabled() {
        let default = MongoBackendConfig::default();
        assert!(default.composite_tuple_auto_check);
        let mut serialized = serde_json::to_value(&default).unwrap();
        serialized
            .as_object_mut()
            .unwrap()
            .remove("composite_tuple_auto_check");
        assert!(
            serde_json::from_value::<MongoBackendConfig>(serialized)
                .unwrap()
                .composite_tuple_auto_check
        );
        for (raw, enabled) in [
            ("on", true),
            (" TRUE ", true),
            ("off", false),
            ("0", false),
            ("", true),
        ] {
            let mut config = default.clone();
            config
                .apply_search_env(|name| {
                    (name == "HFS_MONGODB_COMPOSITE_TUPLE_AUTO_CHECK").then(|| raw.to_string())
                })
                .unwrap();
            assert_eq!(config.composite_tuple_auto_check, enabled, "{raw:?}");
        }
        assert!(
            MongoBackendConfig::default()
                .apply_search_env(|name| (name == "HFS_MONGODB_COMPOSITE_TUPLE_AUTO_CHECK")
                    .then(|| "sometimes".to_string()))
                .is_err()
        );
        assert!(format!("{default:?}").contains("composite_tuple_auto_check: true"));
    }

    #[test]
    fn composite_tuple_auto_block_hours_defaults_to_a_day_and_parses() {
        let default = MongoBackendConfig::default();
        assert_eq!(default.composite_tuple_auto_block_hours, 24);
        let mut serialized = serde_json::to_value(&default).unwrap();
        serialized
            .as_object_mut()
            .unwrap()
            .remove("composite_tuple_auto_block_hours");
        assert_eq!(
            serde_json::from_value::<MongoBackendConfig>(serialized)
                .unwrap()
                .composite_tuple_auto_block_hours,
            24
        );
        for (raw, hours) in [("0", 0), (" 48 ", 48), ("1", 1), ("", 24), ("  ", 24)] {
            let mut config = default.clone();
            config
                .apply_search_env(|name| {
                    (name == "HFS_MONGODB_COMPOSITE_TUPLE_AUTO_BLOCK_HOURS")
                        .then(|| raw.to_string())
                })
                .unwrap();
            assert_eq!(config.composite_tuple_auto_block_hours, hours, "{raw:?}");
        }
        for raw in ["-1", "1.5", "a day", "24h"] {
            let err = MongoBackendConfig::default()
                .apply_search_env(|name| {
                    (name == "HFS_MONGODB_COMPOSITE_TUPLE_AUTO_BLOCK_HOURS")
                        .then(|| raw.to_string())
                })
                .unwrap_err();
            assert!(
                err.contains("HFS_MONGODB_COMPOSITE_TUPLE_AUTO_BLOCK_HOURS"),
                "{raw:?}: {err}"
            );
        }
        assert!(format!("{default:?}").contains("composite_tuple_auto_block_hours: 24"));
    }

    #[test]
    fn broad_search_admission_validates_configuration() {
        let mut config = MongoBackendConfig::default();
        assert_eq!(config.broad_search_concurrency, None);
        config
            .apply_search_env(|name| {
                (name == "HFS_MONGODB_BROAD_SEARCH_CONCURRENCY").then(|| "3".to_string())
            })
            .unwrap();
        let backend = MongoBackend::new(config).unwrap();
        assert_eq!(
            backend
                .broad_search_gate
                .as_ref()
                .unwrap()
                .available_permits(),
            3
        );
        for invalid in ["0", "-1", "invalid", "18446744073709551616"] {
            assert!(
                MongoBackendConfig::default()
                    .apply_search_env(|name| (name == "HFS_MONGODB_BROAD_SEARCH_CONCURRENCY")
                        .then(|| invalid.to_string()))
                    .is_err()
            );
        }
        for initial in [None, Some(3)] {
            for blank in ["", " "] {
                let mut config = MongoBackendConfig {
                    broad_search_concurrency: initial,
                    ..Default::default()
                };
                config
                    .apply_search_env(|name| {
                        (name == "HFS_MONGODB_BROAD_SEARCH_CONCURRENCY").then(|| blank.to_string())
                    })
                    .unwrap();
                assert_eq!(config.broad_search_concurrency, initial);
            }
        }
        for limit in [0, tokio::sync::Semaphore::MAX_PERMITS + 1, usize::MAX] {
            assert!(
                MongoBackend::new(MongoBackendConfig {
                    broad_search_concurrency: Some(limit),
                    ..Default::default()
                })
                .is_err(),
                "invalid permit limit: {limit}"
            );
        }
    }

    #[test]
    fn search_deadline_configuration_is_optional_and_validated() {
        assert_eq!(MongoBackendConfig::default().search_timeout_ms, None);
        for initial in [None, Some(2500)] {
            for value in [None, Some(""), Some("  ")] {
                let mut config = MongoBackendConfig {
                    search_timeout_ms: initial,
                    ..Default::default()
                };
                config
                    .apply_search_env(|name| {
                        (name == "HFS_MONGODB_SEARCH_TIMEOUT_MS")
                            .then_some(value)
                            .flatten()
                            .map(str::to_owned)
                    })
                    .unwrap();
                assert_eq!(config.search_timeout_ms, initial);
            }
        }
        for (value, expected) in [("1", 1), (" 2500 ", 2500), ("2147483647", i32::MAX as u64)] {
            let mut config = MongoBackendConfig::default();
            config
                .apply_search_env(|name| {
                    (name == "HFS_MONGODB_SEARCH_TIMEOUT_MS").then(|| value.to_owned())
                })
                .unwrap();
            assert_eq!(config.search_timeout_ms, Some(expected));
            assert!(MongoBackend::new(config).is_ok());
        }
        for value in [
            "0",
            "-1",
            "1.5",
            "false",
            "2147483648",
            "18446744073709551616",
        ] {
            assert!(
                MongoBackendConfig::default()
                    .apply_search_env(
                        |name| (name == "HFS_MONGODB_SEARCH_TIMEOUT_MS").then(|| value.to_owned())
                    )
                    .is_err()
            );
        }
        for value in [0, i32::MAX as u64 + 1, u64::MAX] {
            assert!(
                MongoBackend::new(MongoBackendConfig {
                    search_timeout_ms: Some(value),
                    ..Default::default()
                })
                .is_err()
            );
        }
    }

    #[tokio::test]
    async fn search_deadline_expires_in_admission_without_database_work() {
        use crate::core::SearchProvider;
        let backend = MongoBackend::new(MongoBackendConfig {
            search_timeout_ms: Some(20),
            broad_search_concurrency: Some(1),
            ..Default::default()
        })
        .unwrap();
        let gate = backend.broad_search_gate().unwrap();
        let held = gate.acquire().await.unwrap();
        let tenant = crate::tenant::TenantContext::new(
            crate::tenant::TenantId::new("deadline"),
            crate::tenant::TenantPermissions::full_access(),
        );
        let query = crate::types::SearchQuery::new("Patient");
        let result = backend.search_count(&tenant, &query).await;
        assert!(matches!(
            result,
            Err(StorageError::Backend(BackendError::Timeout { .. }))
        ));
        assert!(
            backend.client.get().is_none(),
            "admission expiry must not initialize MongoDB"
        );
        drop(held);
        tokio::task::yield_now().await;
        assert_eq!(gate.available_permits(), 1);
    }

    #[test]
    fn probe_timeout_configuration_preserves_defaults_and_validates_values() {
        assert_eq!(MongoBackendConfig::default().probe_timeout_ms, 10);
        for raw in [None, Some(""), Some("  ")] {
            let mut config = MongoBackendConfig {
                probe_timeout_ms: 23,
                ..Default::default()
            };
            config
                .apply_search_env(|name| {
                    (name == "HFS_MONGODB_PROBE_TIMEOUT_MS")
                        .then_some(raw)
                        .flatten()
                        .map(str::to_owned)
                })
                .unwrap();
            assert_eq!(config.probe_timeout_ms, 23);
        }
        for (raw, expected) in [("1", 1), (" 25 ", 25), ("2147483647", i32::MAX as u64)] {
            let mut config = MongoBackendConfig::default();
            config
                .apply_search_env(|name| {
                    (name == "HFS_MONGODB_PROBE_TIMEOUT_MS").then(|| raw.to_owned())
                })
                .unwrap();
            assert_eq!(config.probe_timeout_ms, expected);
            assert!(MongoBackend::new(config).is_ok());
        }
        for raw in [
            "0",
            "-1",
            "1.5",
            "true",
            "2147483648",
            "18446744073709551616",
        ] {
            let mut config = MongoBackendConfig::default();
            assert!(
                config
                    .apply_search_env(|name| {
                        (name == "HFS_MONGODB_PROBE_TIMEOUT_MS").then(|| raw.to_owned())
                    })
                    .is_err(),
                "{raw}"
            );
            assert_eq!(config.probe_timeout_ms, 10);
        }
        for value in [0, i32::MAX as u64 + 1, u64::MAX] {
            assert!(
                MongoBackend::new(MongoBackendConfig {
                    probe_timeout_ms: value,
                    ..Default::default()
                })
                .is_err()
            );
        }
    }

    #[test]
    fn config_reindex_pipeline_defaults() {
        let default = MongoBackendConfig::default();
        assert!(default.reindex_overlap);
        assert_eq!(default.reindex_prepare_threads, 0);
        assert!(default.reindex_prefetch);
        assert_eq!(default.reindex_page_budget, Duration::from_secs(30));

        let from_empty: MongoBackendConfig =
            serde_json::from_str("{}").expect("every field must have a serde default");
        assert!(from_empty.reindex_overlap);
        assert_eq!(from_empty.reindex_prepare_threads, 0);
        assert!(from_empty.reindex_prefetch);
        assert_eq!(from_empty.reindex_page_budget, Duration::from_secs(30));
    }

    #[test]
    fn config_bundle_transaction_budget_defaults_to_120_seconds_and_is_settable() {
        let default = MongoBackendConfig::default();
        assert_eq!(default.bundle_transaction_budget, Duration::from_secs(120));

        // An older serialized config without the field still loads.
        let from_empty: MongoBackendConfig =
            serde_json::from_str("{}").expect("every field must have a serde default");
        assert_eq!(
            from_empty.bundle_transaction_budget,
            Duration::from_secs(120)
        );

        // The field survives a round trip and `..Default::default()` keeps it.
        let config = MongoBackendConfig {
            bundle_transaction_budget: Duration::from_secs(28),
            ..Default::default()
        };
        let json = serde_json::to_string(&config).expect("serializes");
        let back: MongoBackendConfig = serde_json::from_str(&json).expect("deserializes");
        assert_eq!(back.bundle_transaction_budget, Duration::from_secs(28));
    }

    #[test]
    fn apply_search_env_reads_and_rejects() {
        let mut config = MongoBackendConfig::default();
        config
            .apply_search_env(|name| {
                (name == "HFS_MONGODB_BROAD_SEARCH_CONCURRENCY").then(|| " 4 ".to_string())
            })
            .expect("valid value");
        assert_eq!(config.broad_search_concurrency, Some(4));

        let mut config = MongoBackendConfig {
            broad_search_concurrency: Some(2),
            ..Default::default()
        };
        config
            .apply_search_env(|name| {
                (name == "HFS_MONGODB_BROAD_SEARCH_CONCURRENCY").then(|| "  ".to_string())
            })
            .expect("a blank value is ignored");
        assert_eq!(config.broad_search_concurrency, Some(2));
        config.apply_search_env(|_| None).expect("unset is ignored");
        assert_eq!(config.broad_search_concurrency, Some(2));

        for invalid in ["0", "-1", "two", "1.5"] {
            let err = MongoBackendConfig::default()
                .apply_search_env(|name| {
                    (name == "HFS_MONGODB_BROAD_SEARCH_CONCURRENCY").then(|| invalid.to_string())
                })
                .expect_err("invalid value");
            assert!(
                err.contains("HFS_MONGODB_BROAD_SEARCH_CONCURRENCY"),
                "{err}"
            );
        }
    }

    #[test]
    fn count_by_tenant_max_time_defaults_to_25_seconds_and_survives_serde() {
        let default = MongoBackendConfig::default();
        assert_eq!(default.count_by_tenant_max_time_ms, 25_000);
        assert_eq!(
            default.count_by_tenant_max_time_ms,
            DEFAULT_COUNT_BY_TENANT_MAX_TIME_MS
        );

        // An older serialized config without the field still loads.
        let from_empty: MongoBackendConfig =
            serde_json::from_str("{}").expect("every field must have a serde default");
        assert_eq!(from_empty.count_by_tenant_max_time_ms, 25_000);

        let config = MongoBackendConfig {
            count_by_tenant_max_time_ms: 1_500,
            ..Default::default()
        };
        let json = serde_json::to_string(&config).expect("serializes");
        let back: MongoBackendConfig = serde_json::from_str(&json).expect("deserializes");
        assert_eq!(back.count_by_tenant_max_time_ms, 1_500);
    }

    #[test]
    fn settle_read_max_time_defaults_to_one_second_and_survives_serde() {
        let default = MongoBackendConfig::default();
        assert_eq!(default.settle_read_max_time_ms, 1_000);
        assert_eq!(
            default.settle_read_max_time_ms,
            super::super::storage::SETTLE_READ_MAX_TIME.as_millis() as u64
        );

        // An older serialized config without the field still loads.
        let from_empty: MongoBackendConfig =
            serde_json::from_str("{}").expect("every field must have a serde default");
        assert_eq!(from_empty.settle_read_max_time_ms, 1_000);

        let config = MongoBackendConfig {
            settle_read_max_time_ms: 30_000,
            ..Default::default()
        };
        let json = serde_json::to_string(&config).expect("serializes");
        let back: MongoBackendConfig = serde_json::from_str(&json).expect("deserializes");
        assert_eq!(back.settle_read_max_time_ms, 30_000);

        // Not a secret: the hand-written Debug prints it.
        assert!(
            format!("{config:?}").contains("settle_read_max_time_ms: 30000"),
            "{config:?}"
        );

        // `new` refuses a bound the server would read as "no limit" (0) or
        // refuse (above `i32::MAX`), like the other maxTimeMS settings, and
        // accepts the range edges.
        for invalid in [0, i32::MAX as u64 + 1, u64::MAX] {
            let err = MongoBackend::new(MongoBackendConfig {
                settle_read_max_time_ms: invalid,
                ..Default::default()
            })
            .expect_err("out-of-range bound must be refused");
            assert!(
                err.to_string().contains("settle_read_max_time_ms"),
                "{invalid}: {err}"
            );
        }
        for valid in [1, i32::MAX as u64] {
            assert!(
                MongoBackend::new(MongoBackendConfig {
                    settle_read_max_time_ms: valid,
                    ..Default::default()
                })
                .is_ok(),
                "{valid}"
            );
        }
    }

    #[test]
    fn purge_transaction_max_versions_defaults_survives_serde_and_rejects_zero() {
        let default = MongoBackendConfig::default();
        assert_eq!(
            default.purge_transaction_max_versions,
            super::super::storage::DEFAULT_PURGE_TRANSACTION_MAX_VERSIONS
        );
        assert!(default.purge_transaction_max_versions >= 1);

        // An older serialized config without the field still loads.
        let from_empty: MongoBackendConfig =
            serde_json::from_str("{}").expect("every field must have a serde default");
        assert_eq!(
            from_empty.purge_transaction_max_versions,
            super::super::storage::DEFAULT_PURGE_TRANSACTION_MAX_VERSIONS
        );

        let config = MongoBackendConfig {
            purge_transaction_max_versions: 3,
            ..Default::default()
        };
        let json = serde_json::to_string(&config).expect("serializes");
        let back: MongoBackendConfig = serde_json::from_str(&json).expect("deserializes");
        assert_eq!(back.purge_transaction_max_versions, 3);
        assert!(
            format!("{config:?}").contains("purge_transaction_max_versions: 3"),
            "{config:?}"
        );

        let err = MongoBackend::new(MongoBackendConfig {
            purge_transaction_max_versions: 0,
            ..Default::default()
        })
        .expect_err("0 is refused");
        assert!(
            err.to_string().contains("purge_transaction_max_versions"),
            "{err}"
        );
        for valid in [1, u64::MAX] {
            assert!(
                MongoBackend::new(MongoBackendConfig {
                    purge_transaction_max_versions: valid,
                    ..Default::default()
                })
                .is_ok(),
                "{valid}"
            );
        }
    }

    #[test]
    fn sof_cursor_batch_size_defaults_parses_and_rejects() {
        let default = MongoBackendConfig::default();
        assert_eq!(default.sof_cursor_batch_size, 512);
        let from_empty: MongoBackendConfig =
            serde_json::from_str("{}").expect("every field must have a serde default");
        assert_eq!(from_empty.sof_cursor_batch_size, 512);

        let mut config = MongoBackendConfig::default();
        config
            .apply_search_env(|name| (name == SOF_CURSOR_BATCH_SIZE_ENV).then(|| " 1024 ".into()))
            .expect("valid value");
        assert_eq!(config.sof_cursor_batch_size, 1024);
        for edge in ["1", "100000"] {
            config
                .apply_search_env(|name| (name == SOF_CURSOR_BATCH_SIZE_ENV).then(|| edge.into()))
                .expect("range edge");
            assert_eq!(config.sof_cursor_batch_size.to_string(), edge);
        }

        let mut config = MongoBackendConfig {
            sof_cursor_batch_size: 64,
            ..Default::default()
        };
        config
            .apply_search_env(|name| (name == SOF_CURSOR_BATCH_SIZE_ENV).then(|| "  ".into()))
            .expect("blank is ignored");
        config.apply_search_env(|_| None).expect("unset is ignored");
        assert_eq!(config.sof_cursor_batch_size, 64);

        for invalid in ["0", "-1", "many", "1.5", "100001", "4294967296"] {
            let err = MongoBackendConfig::default()
                .apply_search_env(|name| {
                    (name == SOF_CURSOR_BATCH_SIZE_ENV).then(|| invalid.into())
                })
                .expect_err("invalid value");
            assert!(err.contains(SOF_CURSOR_BATCH_SIZE_ENV), "{invalid}: {err}");
        }

        let rejected = MongoBackend::new(MongoBackendConfig {
            sof_cursor_batch_size: 0,
            ..Default::default()
        });
        assert!(rejected.is_err(), "zero batch size must be refused");
    }

    #[test]
    fn apply_count_env_reads_and_rejects() {
        let mut config = MongoBackendConfig::default();
        config
            .apply_count_env(|name| {
                (name == "HFS_MONGODB_COUNT_BY_TENANT_MAX_TIME_MS").then(|| " 45000 ".to_string())
            })
            .expect("valid value");
        assert_eq!(config.count_by_tenant_max_time_ms, 45_000);

        let mut config = MongoBackendConfig {
            count_by_tenant_max_time_ms: 2_000,
            ..Default::default()
        };
        config
            .apply_count_env(|_| Some("  ".to_string()))
            .expect("a blank value is ignored");
        assert_eq!(config.count_by_tenant_max_time_ms, 2_000);
        config.apply_count_env(|_| None).expect("unset is ignored");
        assert_eq!(config.count_by_tenant_max_time_ms, 2_000);

        let mut config = MongoBackendConfig::default();
        config
            .apply_count_env(|_| Some(i32::MAX.to_string()))
            .expect("the server's maximum is accepted");
        assert_eq!(config.count_by_tenant_max_time_ms, i32::MAX as u64);

        for invalid in ["0", "-1", "thirty", "1.5", "2147483648"] {
            let mut config = MongoBackendConfig::default();
            let err = config
                .apply_count_env(|_| Some(invalid.to_string()))
                .expect_err("invalid value");
            assert!(
                err.contains("HFS_MONGODB_COUNT_BY_TENANT_MAX_TIME_MS"),
                "{invalid}: {err}"
            );
            assert_eq!(
                config.count_by_tenant_max_time_ms, 25_000,
                "{invalid}: a rejected value leaves the field unchanged"
            );
        }
    }

    #[test]
    fn new_rejects_an_out_of_range_count_by_tenant_budget() {
        for invalid in [0, i32::MAX as u64 + 1] {
            let err = MongoBackend::new(MongoBackendConfig {
                count_by_tenant_max_time_ms: invalid,
                ..Default::default()
            })
            .expect_err("out-of-range budget must be refused");
            assert!(
                err.to_string()
                    .contains("HFS_MONGODB_COUNT_BY_TENANT_MAX_TIME_MS"),
                "{invalid}: {err}"
            );
        }
        assert!(
            MongoBackend::new(MongoBackendConfig {
                count_by_tenant_max_time_ms: 1,
                ..Default::default()
            })
            .is_ok()
        );
    }

    #[test]
    fn broad_search_gate_is_sized_from_the_config() {
        let permits = |max_connections, broad_search_concurrency| {
            MongoBackend::new(MongoBackendConfig {
                max_connections: Some(max_connections),
                broad_search_concurrency,
                ..Default::default()
            })
            .expect("valid config")
            .broad_search_gate()
            .map(tokio::sync::Semaphore::available_permits)
        };
        assert_eq!(permits(10, None), None, "unset means no limit");
        assert_eq!(permits(1, None), None);
        assert_eq!(permits(10, Some(3)), Some(3));
        assert_eq!(permits(10, Some(12)), Some(12));
        assert!(
            MongoBackend::new(MongoBackendConfig {
                broad_search_concurrency: Some(0),
                ..Default::default()
            })
            .is_err()
        );
    }

    #[tokio::test]
    async fn broad_searches_wait_for_a_permit_and_narrow_ones_do_not() {
        use crate::types::{SearchParamType, SearchParameter, SearchQuery, SearchValue};

        let backend = MongoBackend::new(MongoBackendConfig {
            broad_search_concurrency: Some(1),
            ..Default::default()
        })
        .expect("valid config");
        let token = |name: &str, param_type, value: &str| SearchParameter {
            name: name.to_string(),
            param_type,
            modifier: None,
            values: vec![SearchValue::eq(value)],
            chain: vec![],
            components: vec![],
        };
        let mut broad = SearchQuery::new("Observation");
        broad.parameters = vec![token("code", SearchParamType::Token, "1234-5")];
        let mut narrow = SearchQuery::new("Observation");
        narrow.parameters = vec![token("subject", SearchParamType::Reference, "Patient/p-1")];

        let held = backend
            .admit_broad_search(&broad)
            .await
            .expect("gate open")
            .expect("a broad search takes a permit");
        let waiting = backend.admit_broad_search(&broad);
        tokio::pin!(waiting);
        assert!(futures::poll!(&mut waiting).is_pending());
        assert!(
            backend
                .admit_broad_search(&narrow)
                .await
                .expect("gate open")
                .is_none(),
            "a narrow search never waits"
        );
        drop(held);
        let next = waiting.await.expect("gate open");
        assert!(
            next.is_some(),
            "the waiting search gets the released permit"
        );
        drop(next);
        assert_eq!(
            backend
                .broad_search_gate()
                .map(tokio::sync::Semaphore::available_permits),
            Some(1)
        );
    }

    #[tokio::test]
    async fn broad_search_error_returns_its_permit() {
        use crate::core::SearchProvider;
        let backend = MongoBackend::new(MongoBackendConfig {
            connection_string: "mongodb://127.0.0.1:1".into(),
            broad_search_concurrency: Some(1),
            ..Default::default()
        })
        .unwrap();
        let mut query = crate::types::SearchQuery::new("Observation");
        query.total = Some(crate::types::TotalMode::Accurate);
        query.cursor = Some("invalid-cursor".into());
        let tenant = crate::tenant::TenantContext::system();
        let result = tokio::time::timeout(Duration::from_secs(1), backend.search(&tenant, &query))
            .await
            .expect("cursor validation does not need a live database");
        assert!(matches!(
            result,
            Err(StorageError::Search(
                crate::error::SearchError::InvalidCursor { .. }
            ))
        ));
        assert_eq!(backend.broad_search_gate().unwrap().available_permits(), 1);
    }

    #[tokio::test]
    async fn broad_search_count_waits_without_a_total_option_and_releases_on_cancel() {
        use crate::core::SearchProvider;
        use crate::types::SearchQuery;
        let backend = MongoBackend::new(MongoBackendConfig {
            connection_string: "mongodb://127.0.0.1:1".into(),
            broad_search_concurrency: Some(1),
            ..Default::default()
        })
        .unwrap();
        let gate = backend.broad_search_gate().unwrap();
        let held = gate.acquire().await.unwrap();
        let tenant = crate::tenant::TenantContext::new(
            crate::tenant::TenantId::new("admission"),
            crate::tenant::TenantPermissions::full_access(),
        );
        let query = SearchQuery::new("Observation");
        let mut counting = Box::pin(backend.search_count(&tenant, &query));
        assert!(futures::poll!(&mut counting).is_pending());
        assert!(
            backend.client.get().is_none(),
            "a queued count must not open the database client"
        );
        drop(held);
        assert!(futures::poll!(&mut counting).is_pending());
        assert_eq!(
            gate.available_permits(),
            0,
            "the admitted count holds its permit"
        );
        drop(counting);
        assert_eq!(
            gate.available_permits(),
            1,
            "cancelling the count returns its permit"
        );
    }

    #[tokio::test]
    async fn without_a_configured_limit_no_search_waits() {
        use crate::types::{SearchParamType, SearchParameter, SearchQuery, SearchValue};

        let backend = MongoBackend::new(MongoBackendConfig::default()).expect("valid config");
        let mut broad = SearchQuery::new("Observation");
        broad.parameters = vec![SearchParameter {
            name: "code".to_string(),
            param_type: SearchParamType::Token,
            modifier: None,
            values: vec![SearchValue::eq("1234-5")],
            chain: vec![],
            components: vec![],
        }];
        let permits: Vec<_> =
            futures::future::join_all((0..64).map(|_| backend.admit_broad_search(&broad))).await;
        assert!(
            permits.iter().all(|permit| matches!(permit, Ok(None))),
            "every broad search proceeds without a permit"
        );
    }

    #[test]
    fn config_bundle_transaction_deadline_defaults_to_none_and_round_trips() {
        assert_eq!(
            MongoBackendConfig::default().bundle_transaction_deadline,
            None
        );

        let from_empty: MongoBackendConfig =
            serde_json::from_str("{}").expect("every field must have a serde default");
        assert_eq!(from_empty.bundle_transaction_deadline, None);

        let config = MongoBackendConfig {
            bundle_transaction_deadline: Some(Duration::from_secs(598)),
            ..Default::default()
        };
        let json = serde_json::to_string(&config).expect("serializes");
        let back: MongoBackendConfig = serde_json::from_str(&json).expect("deserializes");
        assert_eq!(
            back.bundle_transaction_deadline,
            Some(Duration::from_secs(598))
        );
    }

    #[test]
    fn apply_bulk_ingest_env_reads_and_rejects() {
        let mut config = MongoBackendConfig::default();
        assert_eq!(config.bulk_ingest_index_concurrency, 4);
        config
            .apply_bulk_ingest_env(|name| match name {
                "HFS_MONGODB_BULK_INGEST_INDEX_CONCURRENCY" => Some(" 8 ".to_string()),
                _ => None,
            })
            .unwrap();
        assert_eq!(config.bulk_ingest_index_concurrency, 8);
        // Unset or blank leaves the field alone.
        config
            .apply_bulk_ingest_env(|name| match name {
                "HFS_MONGODB_BULK_INGEST_INDEX_CONCURRENCY" => Some(String::new()),
                _ => None,
            })
            .unwrap();
        assert_eq!(config.bulk_ingest_index_concurrency, 8);
        for bad in ["0", "-1", "many"] {
            let err = config
                .apply_bulk_ingest_env(|name| match name {
                    "HFS_MONGODB_BULK_INGEST_INDEX_CONCURRENCY" => Some(bad.to_string()),
                    _ => None,
                })
                .unwrap_err();
            assert!(
                err.contains("HFS_MONGODB_BULK_INGEST_INDEX_CONCURRENCY"),
                "{err}"
            );
        }
    }

    #[test]
    fn config_single_write_deadline_defaults_to_none_and_round_trips() {
        assert_eq!(MongoBackendConfig::default().single_write_deadline, None);

        let from_empty: MongoBackendConfig =
            serde_json::from_str("{}").expect("every field must have a serde default");
        assert_eq!(from_empty.single_write_deadline, None);

        let config = MongoBackendConfig {
            single_write_deadline: Some(Duration::from_secs(28)),
            ..Default::default()
        };
        let json = serde_json::to_string(&config).expect("serializes");
        let back: MongoBackendConfig = serde_json::from_str(&json).expect("deserializes");
        assert_eq!(back.single_write_deadline, Some(Duration::from_secs(28)));
    }

    #[test]
    fn apply_reindex_env_reads_and_rejects() {
        let mut config = MongoBackendConfig::default();
        config
            .apply_reindex_env(|name| match name {
                "HFS_MONGODB_REINDEX_OVERLAP" => Some(" On ".to_string()),
                "HFS_MONGODB_REINDEX_PREPARE_THREADS" => Some("8".to_string()),
                _ => None,
            })
            .expect("valid values");
        assert!(
            config.reindex_overlap,
            "\" On \" trims and parses case-insensitively"
        );
        assert_eq!(config.reindex_prepare_threads, 8);
        assert!(
            config.reindex_prefetch,
            "an unset variable leaves the default"
        );

        let mut config = MongoBackendConfig {
            reindex_prepare_threads: 3,
            ..Default::default()
        };
        config
            .apply_reindex_env(|name| match name {
                "HFS_MONGODB_REINDEX_PREPARE_THREADS" => Some(String::new()),
                _ => None,
            })
            .expect("an empty value leaves the field unchanged");
        assert_eq!(config.reindex_prepare_threads, 3);

        let mut config = MongoBackendConfig::default();
        let err = config
            .apply_reindex_env(|name| match name {
                "HFS_MONGODB_REINDEX_PREPARE_THREADS" => Some("x".to_string()),
                _ => None,
            })
            .expect_err("a non-integer must be rejected");
        assert!(err.contains("HFS_MONGODB_REINDEX_PREPARE_THREADS"));

        let mut config = MongoBackendConfig::default();
        let err = config
            .apply_reindex_env(|name| match name {
                "HFS_MONGODB_REINDEX_OVERLAP" => Some("sideways".to_string()),
                _ => None,
            })
            .expect_err("a non-boolean must be rejected");
        assert!(err.contains("HFS_MONGODB_REINDEX_OVERLAP"));
    }

    #[test]
    fn config_max_concurrent_transaction_bundles_defaults_to_4_and_round_trips() {
        assert_eq!(
            MongoBackendConfig::default().max_concurrent_transaction_bundles,
            4
        );
        let from_empty: MongoBackendConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(from_empty.max_concurrent_transaction_bundles, 4);

        let set = MongoBackendConfig {
            max_concurrent_transaction_bundles: 2,
            ..Default::default()
        };
        let back: MongoBackendConfig =
            serde_json::from_str(&serde_json::to_string(&set).unwrap()).unwrap();
        assert_eq!(back.max_concurrent_transaction_bundles, 2);
    }

    #[test]
    fn config_transaction_bundle_weight_entries_defaults_to_1000_and_round_trips() {
        assert_eq!(
            MongoBackendConfig::default().transaction_bundle_weight_entries,
            1000
        );
        let from_empty: MongoBackendConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(from_empty.transaction_bundle_weight_entries, 1000);

        let set = MongoBackendConfig {
            transaction_bundle_weight_entries: 50,
            ..Default::default()
        };
        let back: MongoBackendConfig =
            serde_json::from_str(&serde_json::to_string(&set).unwrap()).unwrap();
        assert_eq!(back.transaction_bundle_weight_entries, 50);
    }

    #[test]
    fn apply_transaction_bundle_env_reads_the_weight() {
        const VAR: &str = "HFS_MONGODB_TRANSACTION_BUNDLE_WEIGHT_ENTRIES";
        const LIMIT_VAR: &str = "HFS_MONGODB_MAX_CONCURRENT_TRANSACTION_BUNDLES";
        let with = |name: &'static str, value: &'static str| {
            move |n: &str| (n == name).then(|| value.to_string())
        };

        let mut config = MongoBackendConfig::default();
        config
            .apply_transaction_bundle_env(with(VAR, " 250 "))
            .unwrap();
        assert_eq!(config.transaction_bundle_weight_entries, 250);
        // Only the weight variable is set: the limit is untouched.
        assert_eq!(config.max_concurrent_transaction_bundles, 4);

        config.apply_transaction_bundle_env(with(VAR, "0")).unwrap();
        assert_eq!(config.transaction_bundle_weight_entries, 0);

        let mut config = MongoBackendConfig {
            transaction_bundle_weight_entries: 300,
            ..Default::default()
        };
        config.apply_transaction_bundle_env(with(VAR, "")).unwrap();
        assert_eq!(config.transaction_bundle_weight_entries, 300);
        config.apply_transaction_bundle_env(|_| None).unwrap();
        assert_eq!(config.transaction_bundle_weight_entries, 300);

        // Only the limit variable is set: the weight is untouched.
        config
            .apply_transaction_bundle_env(with(LIMIT_VAR, "7"))
            .unwrap();
        assert_eq!(config.max_concurrent_transaction_bundles, 7);
        assert_eq!(config.transaction_bundle_weight_entries, 300);

        for bad in ["x", "-1"] {
            let err = config
                .apply_transaction_bundle_env(with(VAR, bad))
                .expect_err("a non-negative integer is required");
            assert!(err.contains(VAR), "{err}");
        }
    }

    #[test]
    fn apply_transaction_bundle_env_reads_and_rejects() {
        const VAR: &str = "HFS_MONGODB_MAX_CONCURRENT_TRANSACTION_BUNDLES";
        let with = |value: &'static str| move |name: &str| (name == VAR).then(|| value.to_string());

        let mut config = MongoBackendConfig::default();
        config.apply_transaction_bundle_env(with("8")).unwrap();
        assert_eq!(config.max_concurrent_transaction_bundles, 8);

        config.apply_transaction_bundle_env(with(" 0 ")).unwrap();
        assert_eq!(config.max_concurrent_transaction_bundles, 0);

        let mut config = MongoBackendConfig {
            max_concurrent_transaction_bundles: 3,
            ..Default::default()
        };
        config.apply_transaction_bundle_env(with("")).unwrap();
        assert_eq!(config.max_concurrent_transaction_bundles, 3);
        config.apply_transaction_bundle_env(|_| None).unwrap();
        assert_eq!(config.max_concurrent_transaction_bundles, 3);

        for bad in ["x", "-1"] {
            let err = config
                .apply_transaction_bundle_env(with(bad))
                .expect_err("a non-negative integer is required");
            assert!(err.contains(VAR), "{err}");
        }
    }

    #[test]
    fn config_transaction_bundle_deferred_index_entries_defaults_to_auto_and_round_trips() {
        assert_eq!(
            MongoBackendConfig::default().transaction_bundle_deferred_index_entries,
            None
        );
        let from_empty: MongoBackendConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(from_empty.transaction_bundle_deferred_index_entries, None);

        let set = MongoBackendConfig {
            transaction_bundle_deferred_index_entries: Some(5),
            ..Default::default()
        };
        let back: MongoBackendConfig =
            serde_json::from_str(&serde_json::to_string(&set).unwrap()).unwrap();
        assert_eq!(back.transaction_bundle_deferred_index_entries, Some(5));
    }

    #[test]
    fn apply_transaction_bundle_env_reads_the_deferred_index_entries() {
        const VAR: &str = "HFS_MONGODB_TRANSACTION_BUNDLE_DEFERRED_INDEX_ENTRIES";
        let with = |value: &'static str| move |name: &str| (name == VAR).then(|| value.to_string());

        let mut config = MongoBackendConfig {
            transaction_bundle_deferred_index_entries: Some(7),
            ..Default::default()
        };
        config.apply_transaction_bundle_env(|_| None).unwrap();
        assert_eq!(config.transaction_bundle_deferred_index_entries, Some(7));
        config.apply_transaction_bundle_env(with("  ")).unwrap();
        assert_eq!(config.transaction_bundle_deferred_index_entries, Some(7));

        // `auto` goes back to following the admission room.
        config.apply_transaction_bundle_env(with("auto")).unwrap();
        assert_eq!(config.transaction_bundle_deferred_index_entries, None);

        // `off` and `0` both mean never defer.
        config.apply_transaction_bundle_env(with("off")).unwrap();
        assert_eq!(config.transaction_bundle_deferred_index_entries, Some(0));
        config.transaction_bundle_deferred_index_entries = None;
        config.apply_transaction_bundle_env(with("OFF")).unwrap();
        assert_eq!(config.transaction_bundle_deferred_index_entries, Some(0));
        config.transaction_bundle_deferred_index_entries = None;
        config.apply_transaction_bundle_env(with("0")).unwrap();
        assert_eq!(config.transaction_bundle_deferred_index_entries, Some(0));

        config.apply_transaction_bundle_env(with(" 5000 ")).unwrap();
        assert_eq!(config.transaction_bundle_deferred_index_entries, Some(5000));

        let err = config
            .apply_transaction_bundle_env(with("many"))
            .expect_err("a non-integer must be rejected");
        assert!(err.contains(VAR), "{err}");
        // A rejected value leaves the field as it was.
        assert_eq!(config.transaction_bundle_deferred_index_entries, Some(5000));

        // The other two variables are not touched by it.
        assert_eq!(config.max_concurrent_transaction_bundles, 4);
        assert_eq!(config.transaction_bundle_weight_entries, 1000);
    }

    #[test]
    fn config_transaction_bundle_max_payload_bytes_defaults_to_off_and_round_trips() {
        assert_eq!(
            MongoBackendConfig::default().transaction_bundle_max_payload_bytes,
            None
        );
        let from_empty: MongoBackendConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(from_empty.transaction_bundle_max_payload_bytes, None);

        let set = MongoBackendConfig {
            transaction_bundle_max_payload_bytes: Some(1234),
            ..Default::default()
        };
        let back: MongoBackendConfig =
            serde_json::from_str(&serde_json::to_string(&set).unwrap()).unwrap();
        assert_eq!(back.transaction_bundle_max_payload_bytes, Some(1234));
    }

    #[test]
    fn apply_transaction_bundle_env_reads_the_max_payload_bytes() {
        const VAR: &str = "HFS_MONGODB_TRANSACTION_BUNDLE_MAX_PAYLOAD_BYTES";
        let with = |value: &'static str| move |name: &str| (name == VAR).then(|| value.to_string());

        let mut config = MongoBackendConfig {
            transaction_bundle_max_payload_bytes: Some(7),
            ..Default::default()
        };
        // Unset, empty and blank leave the field as it was.
        config.apply_transaction_bundle_env(|_| None).unwrap();
        assert_eq!(config.transaction_bundle_max_payload_bytes, Some(7));
        config.apply_transaction_bundle_env(with("")).unwrap();
        assert_eq!(config.transaction_bundle_max_payload_bytes, Some(7));
        config.apply_transaction_bundle_env(with("  ")).unwrap();
        assert_eq!(config.transaction_bundle_max_payload_bytes, Some(7));

        config
            .apply_transaction_bundle_env(with(" 50000000 "))
            .unwrap();
        assert_eq!(
            config.transaction_bundle_max_payload_bytes,
            Some(50_000_000)
        );

        // `0` and `off` (any case) both turn the limit off.
        for off in ["0", "off", "OFF"] {
            config.transaction_bundle_max_payload_bytes = Some(7);
            config.apply_transaction_bundle_env(with(off)).unwrap();
            assert_eq!(config.transaction_bundle_max_payload_bytes, None, "{off}");
        }

        config.transaction_bundle_max_payload_bytes = Some(5000);
        for bad in ["x", "-1", "1.5", "50MB"] {
            let err = config
                .apply_transaction_bundle_env(with(bad))
                .expect_err("a non-negative integer or `off` is required");
            assert!(err.contains(VAR), "{err}");
            // A rejected value leaves the field as it was.
            assert_eq!(config.transaction_bundle_max_payload_bytes, Some(5000));
        }

        // The other variables are not touched by it.
        assert_eq!(config.max_concurrent_transaction_bundles, 4);
        assert_eq!(config.transaction_bundle_weight_entries, 1000);
        assert_eq!(config.transaction_bundle_deferred_index_entries, None);
    }

    #[test]
    fn deferred_search_index_min_entries_follows_the_room_and_offload() {
        let min_entries = |config: MongoBackendConfig| {
            MongoBackend::new(config)
                .expect("a lazy backend needs no connection")
                .deferred_search_index_min_entries()
        };

        // Default gate: 4 x 1,000.
        assert_eq!(min_entries(MongoBackendConfig::default()), Some(4000));
        // Follows the room of a small entry-weighted gate.
        assert_eq!(
            min_entries(MongoBackendConfig {
                max_concurrent_transaction_bundles: 1,
                transaction_bundle_weight_entries: 2,
                ..Default::default()
            }),
            Some(2)
        );
        // A gate that is off or counts Bundles has no entry room: the default.
        assert_eq!(
            min_entries(MongoBackendConfig {
                max_concurrent_transaction_bundles: 0,
                ..Default::default()
            }),
            Some(4000)
        );
        assert_eq!(
            min_entries(MongoBackendConfig {
                transaction_bundle_weight_entries: 0,
                ..Default::default()
            }),
            Some(4000)
        );
        // `Some(0)` never defers; any other value is taken as is.
        assert_eq!(
            min_entries(MongoBackendConfig {
                transaction_bundle_deferred_index_entries: Some(0),
                ..Default::default()
            }),
            None
        );
        assert_eq!(
            min_entries(MongoBackendConfig {
                transaction_bundle_deferred_index_entries: Some(9),
                ..Default::default()
            }),
            Some(9)
        );

        // Offloaded search writes no rows in the transaction to defer; the
        // composite sets the flag after construction, so it is read live.
        let mut backend = MongoBackend::new(MongoBackendConfig::default()).unwrap();
        assert_eq!(backend.deferred_search_index_min_entries(), Some(4000));
        backend.set_search_offloaded(true);
        assert_eq!(backend.deferred_search_index_min_entries(), None);
        backend.set_search_offloaded(false);
        assert_eq!(backend.deferred_search_index_min_entries(), Some(4000));
    }

    /// #2325: `hfs` exits with what `init_schema` returns, and for an unreachable
    /// server that is the driver-free `Unavailable`. The cause must reach the log
    /// at `error`, which `HFS_LOG_LEVEL=error` keeps, not only in the `warn` line.
    /// Points at a closed local port, so it needs no server or Docker.
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn init_schema_without_a_server_logs_the_driver_error_at_error_level() {
        // `.into()` keeps this compiling before and after #2341 makes these
        // `Option<u64>`; until then clippy sees it as a same-type conversion.
        #[allow(clippy::useless_conversion)]
        let backend = MongoBackend::new(MongoBackendConfig {
            connection_string: "mongodb://127.0.0.1:1/".into(),
            connect_timeout_ms: 200u64.into(),
            server_selection_timeout_ms: 200u64.into(),
            ..Default::default()
        })
        .expect("a well-formed connection string builds a backend");

        let result = tokio::time::timeout(Duration::from_secs(30), backend.init_schema())
            .await
            .expect("an unreachable server fails within its server-selection timeout");

        match result {
            Err(StorageError::Backend(BackendError::Unavailable {
                backend_name,
                message,
            })) => {
                assert_eq!(backend_name, "mongodb");
                assert_eq!(
                    message,
                    "Failed to initialize the schema: the database is temporarily unavailable; retry the request"
                );
                assert!(!message.contains("127.0.0.1"), "{message}");
            }
            other => panic!("expected the driver-free Unavailable, got {other:?}"),
        }

        // The closure returns `Err` instead of asserting: it runs under the
        // global buffer lock, and a panic there would poison it for every other
        // traced test in the binary. "ERROR" in capitals is the level; the driver
        // text spells it "Error: Kind:", which does not match.
        logs_assert(|lines: &[&str]| {
            let startup: Vec<&&str> = lines
                .iter()
                .filter(|l| l.contains("ERROR") && l.contains("MongoDB startup check failed"))
                .collect();
            if startup.len() != 1 {
                return Err(format!(
                    "expected exactly 1 startup ERROR line, got {startup:?}"
                ));
            }
            if !startup[0].contains("127.0.0.1") {
                return Err(format!(
                    "the startup line lacks the driver text: {}",
                    startup[0]
                ));
            }

            let shared: Vec<&&str> = lines
                .iter()
                .filter(|l| l.contains("MongoDB is temporarily unavailable"))
                .collect();
            if shared.len() != 1 {
                return Err(format!(
                    "expected exactly 1 shared warn line, got {shared:?}"
                ));
            }
            if !shared[0].contains("WARN") || !shared[0].contains("Failed to initialize the schema")
            {
                return Err(format!(
                    "the shared line is not a WARN with its context: {}",
                    shared[0]
                ));
            }
            Ok(())
        });
    }

    /// #2324: `health_check` has no driver error in hand when `get_database`
    /// cannot build the client, only a `StorageError` that wraps one. Its message
    /// names the operation only, and the wrapped text goes to the shared `warn`
    /// line. No network: the client is never built.
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn health_check_leaves_the_client_build_failure_to_the_log() {
        let backend = MongoBackend::new(MongoBackendConfig {
            connection_string: "mongodb://db.example.invalid:notaport/".into(),
            ..Default::default()
        })
        .expect("the scheme prefix check passes");

        match <MongoBackend as Backend>::health_check(&backend).await {
            Err(BackendError::Unavailable {
                backend_name,
                message,
            }) => {
                assert_eq!(backend_name, "mongodb");
                assert_eq!(
                    message,
                    "Unable to create database handle: the database is temporarily unavailable; retry the request"
                );
                assert!(!message.contains("notaport"), "{message}");
            }
            other => panic!("expected the driver-free Unavailable, got {other:?}"),
        }

        // The closure returns `Err` instead of asserting: it runs under the
        // global buffer lock, and a panic there would poison it for every other
        // traced test in the binary.
        logs_assert(|lines: &[&str]| {
            let shared: Vec<&&str> = lines
                .iter()
                .filter(|l| l.contains("MongoDB is temporarily unavailable"))
                .collect();
            if shared.len() != 1 {
                return Err(format!(
                    "expected exactly 1 shared warn line, got {shared:?}"
                ));
            }
            if !shared[0].contains("WARN")
                || !shared[0].contains("Unable to create database handle")
                || !shared[0].contains("notaport")
            {
                return Err(format!(
                    "the line is not a WARN with its context and the cause: {}",
                    shared[0]
                ));
            }
            Ok(())
        });
    }

    /// #2324: a failed ping's server-selection error lists the topology and every
    /// server address, and `health_check` and `readiness_check` used to put it in
    /// their `Unavailable` message. Now the message names the operation only and
    /// the driver text goes to the shared `warn` line. A closed local port, so it
    /// needs no server or Docker.
    ///
    /// `readiness_check`'s own `get_database` arm cannot be reached here: it runs
    /// after `health_check` has already created the client. The helper test in
    /// `error.rs` covers the helper that arm calls.
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn health_and_readiness_checks_leave_the_driver_text_to_the_log() {
        // `.into()` keeps this compiling before and after #2341 makes these
        // `Option<u64>`; until then clippy sees it as a same-type conversion.
        #[allow(clippy::useless_conversion)]
        let backend = MongoBackend::new(MongoBackendConfig {
            connection_string: "mongodb://127.0.0.1:1/".into(),
            connect_timeout_ms: 200u64.into(),
            server_selection_timeout_ms: 200u64.into(),
            ..Default::default()
        })
        .expect("a well-formed connection string builds a backend");

        let expected =
            "Health check failed: the database is temporarily unavailable; retry the request";

        let health = tokio::time::timeout(
            Duration::from_secs(30),
            <MongoBackend as Backend>::health_check(&backend),
        )
        .await
        .expect("an unreachable server fails within its server-selection timeout");
        match health {
            Err(BackendError::Unavailable {
                backend_name,
                message,
            }) => {
                assert_eq!(backend_name, "mongodb");
                assert_eq!(message, expected);
                assert!(!message.contains("127.0.0.1"), "{message}");
            }
            other => panic!("expected the driver-free Unavailable, got {other:?}"),
        }

        let readiness = tokio::time::timeout(
            Duration::from_secs(30),
            crate::core::ResourceStorage::readiness_check(&backend),
        )
        .await
        .expect("an unreachable server fails within its server-selection timeout");
        match readiness {
            Err(BackendError::Unavailable { message, .. }) => {
                assert_eq!(message, expected);
                assert!(!message.contains("127.0.0.1"), "{message}");
            }
            other => panic!("expected the driver-free Unavailable, got {other:?}"),
        }

        // One shared `warn` line per failed ping (`readiness_check` runs
        // `health_check` first), each with the context and the driver text. The
        // closure returns `Err` instead of asserting, see the test above.
        logs_assert(|lines: &[&str]| {
            let shared: Vec<&&str> = lines
                .iter()
                .filter(|l| l.contains("MongoDB is temporarily unavailable"))
                .collect();
            if shared.len() != 2 {
                return Err(format!(
                    "expected exactly 2 shared warn lines, got {shared:?}"
                ));
            }
            if let Some(line) = shared.iter().find(|l| {
                !l.contains("WARN")
                    || !l.contains("Health check failed")
                    || !l.contains("127.0.0.1")
            }) {
                return Err(format!(
                    "the line is not a WARN with its context and the driver text: {line}"
                ));
            }
            Ok(())
        });
    }
}
