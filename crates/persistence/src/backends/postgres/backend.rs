//! PostgreSQL backend implementation.

use std::collections::HashMap;
use std::fmt::Debug;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use deadpool_postgres::{Config, GenericClient, Pool, Runtime};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

use helios_fhir::FhirVersion;

use super::tls::{
    self, PostgresChannelBinding, PostgresSslMode, PostgresSslNegotiation, PostgresTlsSettings,
    PostgresTlsVersion,
};
use crate::core::{Backend, BackendCapability, BackendKind};
use crate::error::{BackendError, StorageResult};
use crate::search::{
    SearchParameterDefinition, SearchParameterExtractor, SearchParameterLoader,
    SearchParameterRegistry, SearchParameterSource, SearchParameterStatus, TenantSearchRegistries,
};

/// Sync in-memory cache of each tenant's stored (POSTed) active SearchParameter
/// definitions, keyed by tenant id. Postgres queries are async but the per-tenant
/// registry loader must be sync, so async paths (startup, TTL refresh, and
/// SearchParameter writes) populate this map and the loader reads it.
type StoredByTenant = Arc<RwLock<HashMap<String, StoredOverlay>>>;

/// One tenant's cached stored-SearchParameter overlay.
struct StoredOverlay {
    /// The persisted rows this overlay was read from, when a write validated
    /// it (see [`PostgresBackend::write_extractor`]). `None` after the
    /// all-tenant refresh, which does not fingerprint: the next write for the
    /// tenant re-reads and fingerprints once.
    fingerprint: Option<OverlayFingerprint>,
    /// The tenant's stored active definitions, read by the registry loader.
    definitions: Vec<SearchParameterDefinition>,
    /// The registry a validated write extracts with: the shared base when the
    /// overlay is empty, otherwise the base with the overlay registered on
    /// top. Built once per fingerprint, never per write.
    registry: Option<Arc<RwLock<SearchParameterRegistry>>>,
    /// When the fingerprint probe last confirmed this overlay against the
    /// database. A write within the backend's fingerprint TTL of this instant
    /// reuses the overlay without probing. Replaced (so `None`) by every
    /// local SearchParameter write, whose cache reload drops the entry.
    validated_at: Option<std::time::Instant>,
}

/// Default window in which a write trusts a validated overlay without probing
/// the database again: zero, i.e. every write probes (the exact, previous
/// behavior). Opt in with `HFS_PG_SP_FINGERPRINT_TTL_MS=<ms>` (for example
/// `1000`): a SearchParameter committed by this process still invalidates the
/// cache immediately; only one committed by another HFS process can then take
/// up to that long to be seen by ordinary writes.
const DEFAULT_OVERLAY_FINGERPRINT_TTL: Duration = Duration::ZERO;

fn overlay_fingerprint_ttl_from_env() -> Duration {
    std::env::var("HFS_PG_SP_FINGERPRINT_TTL_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_OVERLAY_FINGERPRINT_TTL)
}

/// Parses a boolean `HFS_PG_*` opt-in flag (`1`/`true`/`on`/`yes`), default
/// `false`. Warns on non-empty unrecognized values so typos are visible in logs.
fn pg_opt_in_flag_from_env(name: &str) -> bool {
    let Ok(raw) = std::env::var(name) else {
        return false;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => true,
        "0" | "false" | "off" | "no" => false,
        _ => {
            tracing::warn!(
                env_var = name,
                value = trimmed,
                "unrecognized boolean value for PostgreSQL opt-in flag; defaulting to false"
            );
            false
        }
    }
}

/// Whether byte-capped reindex page fetches size rows by stored (compressed)
/// bytes (`pg_column_size(data)`) instead of decoded JSON text bytes
/// (`octet_length(data::text)`). Default `false` (decoded bytes, matching
/// SQLite/MongoDB and preserving `HFS_REINDEX_BATCH_BYTES` decoded-memory
/// bounds). Opt in with `HFS_PG_REINDEX_STORED_BYTES_CAP=true`.
fn reindex_stored_bytes_cap_from_env() -> bool {
    pg_opt_in_flag_from_env("HFS_PG_REINDEX_STORED_BYTES_CAP")
}

/// The composite row limit of one resource, from `HFS_PG_MAX_COMPOSITE_ROWS`.
///
/// Unset is the default of 65,536. A value that is not a whole number, or is
/// under the floor of 1,024, is a configuration error: see
/// [`parse_max_composite_rows`](super::search::composite_rows::parse_max_composite_rows).
fn max_composite_rows_from_env() -> StorageResult<usize> {
    super::search::composite_rows::parse_max_composite_rows(
        std::env::var("HFS_PG_MAX_COMPOSITE_ROWS").ok().as_deref(),
    )
    .map_err(config_error)
}

/// Whether PostgreSQL bulk index rebuild also defers `resource_fts` GIN indexes
/// (`idx_fts_content`, `idx_fts_narrative`) alongside `search_index` value
/// indexes. Default `false` (keeps the `resource_fts` GIN indexes live). Opt
/// in with `HFS_PG_BULK_INDEX_REBUILD_FTS=true`.
fn bulk_index_rebuild_fts_from_env() -> bool {
    pg_opt_in_flag_from_env("HFS_PG_BULK_INDEX_REBUILD_FTS")
}

/// Whether schema initialization upgrades `idx_search_reference_pattern` online
/// with `INCLUDE (resource_id)` so reference and cohort-compartment lookups can
/// run as zero-heap-fetch `Index Only Scan`s (once `VACUUM` / autovacuum has
/// marked `search_index` pages all-visible).
///
/// Default `false` (leaves the existing deduplicated non-covering index
/// untouched on startup). Accepted truthy values: `1`, `true`, `on`, `yes`
/// (case-insensitive). Startup waits for the online build to complete (~334 s
/// measured on a ~20M-resource corpus) and fails soft with a warning if a
/// bounded `lock_timeout` or other error prevents the upgrade. Unsetting the
/// flag keeps the upgraded index in place. Enable on one instance or during
/// maintenance — not while another instance runs a bulk index rebuild.
///
/// Worst-case startup delay: the build is attempted up to three times, and the
/// last step of `CREATE INDEX CONCURRENTLY` waits (at most the 5 s
/// `lock_timeout`) for every older snapshot in the database. A query or
/// transaction that stays open, even one that never touches `search_index`,
/// can therefore fail each attempt after the build work is done: startup
/// blocks for up to about three build times and comes up without the covering
/// index. Run it in a quiet window.
///
/// Disk: adding `INCLUDE (resource_id)` disables B-tree deduplication, so
/// `idx_search_reference_pattern` grows more the more resources share a
/// reference: 3x (5.5 GB to 16 GB) to 8x (146 MB to 1,225 MB) measured on
/// mixed corpora, up to ~20x where most references are shared by 100 or more
/// resources. The old and new index exist side by side until the swap.
fn covering_reference_index_from_env() -> bool {
    std::env::var("HFS_PG_COVERING_REFERENCE_INDEX")
        .ok()
        .is_some_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "on" | "yes"
            )
        })
}

/// Whether schema initialization enables the transactional
/// `resource_type_counts` and `resource_type_count_deltas` counter tables and
/// the statement-level triggers on `resources` that feed them, for
/// `count_all_types`, `count`, `count_by_types`, `count_by_tenant`, and
/// unfiltered `_summary=count` queries that do not scan `resources`. Default
/// `false` (zero trigger/write overhead and zero startup backfill on default
/// path). Opt in with `HFS_PG_FAST_TYPE_COUNTS=true`.
fn fast_type_counts_from_env() -> bool {
    std::env::var("HFS_PG_FAST_TYPE_COUNTS")
        .ok()
        .is_some_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "on" | "yes"
            )
        })
}

/// How fresh the overlay a write extracts with must be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OverlayFreshness {
    /// An overlay validated within the fingerprint TTL is reused without a
    /// probe. For ordinary single-resource and Bundle writes, where a
    /// SearchParameter committed by another process may take up to the TTL to
    /// be seen.
    WithinTtl,
    /// Always probe the database fingerprint, whatever the TTL. For callers
    /// whose batch takes its overlay snapshot under the tenant gate and must
    /// see every SearchParameter committed before that point (bulk submit).
    Authoritative,
}

impl OverlayFreshness {
    /// Whether a recently validated cached overlay may stand in for a probe.
    fn may_skip_probe(self, ttl: Duration, pending_search_parameter: bool) -> bool {
        self == Self::WithinTtl && !pending_search_parameter && !ttl.is_zero()
    }
}

/// The tenant's validated overlay registry, if it was confirmed against the
/// database within `ttl`. `None` means the caller must probe.
fn fresh_overlay_registry(
    stored: &StoredByTenant,
    tenant_id: &str,
    ttl: Duration,
) -> Option<Arc<RwLock<SearchParameterRegistry>>> {
    let stored = stored.read();
    let overlay = stored.get(tenant_id)?;
    overlay
        .validated_at
        .is_some_and(|t| t.elapsed() < ttl)
        .then(|| overlay.registry.clone())
        .flatten()
}

/// A cheap summary of a tenant's `SearchParameter` rows (#1897): the tenant's
/// row of `search_parameter_epoch` (schema v58).
///
/// Database triggers on `resources` bump `epoch` in the same transaction as
/// every insert, update, delete or truncate that touches a `SearchParameter`
/// row, whoever the writer is, so a reader sees the new epoch exactly when it
/// sees the changed row. `row_version` is the row's `xmin`, so even a row
/// deleted and re-created at a lower epoch reads as a change. A tenant with no
/// row reads as `(0, None)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OverlayFingerprint {
    epoch: i64,
    row_version: Option<i64>,
}

/// Key `(tenant_id, submitter, submission_id, manifest_id, file_url)` for active
/// `errors_only` streams verified to have zero prior error receipts.
pub(super) type CleanErrorsOnlyFileKey = (String, String, String, String, String);
pub(super) type CleanErrorsOnlyFiles =
    Arc<std::sync::Mutex<std::collections::HashSet<CleanErrorsOnlyFileKey>>>;

/// PostgreSQL backend for FHIR resource storage.
///
/// Cheap to clone: a pool handle, shared registries and the config.
#[derive(Clone)]
pub struct PostgresBackend {
    pool: Pool,
    /// This pool's share of the server's connection budget, handed back to the
    /// other pools when the last clone is dropped. `None` when the server's
    /// `max_connections` could not be read.
    _pool_registration: Option<Arc<super::pool_budget::PoolRegistration>>,
    config: PostgresConfig,
    /// Per-tenant search parameter registries (shared base + per-tenant overlay).
    registries: Arc<TenantSearchRegistries>,
    /// Sync cache of each tenant's stored params, read by the registry loader.
    stored_by_tenant: StoredByTenant,
    /// How long a validated overlay is trusted without a fingerprint probe.
    overlay_fingerprint_ttl: Duration,
    /// Opt-in (`HFS_PG_REINDEX_STORED_BYTES_CAP`, default `false`): size
    /// byte-capped reindex pages by `pg_column_size(data)` (compressed stored
    /// bytes) instead of `octet_length(data::text)` (decoded JSON text bytes).
    pub(super) reindex_stored_bytes_cap: bool,
    /// Most composite `search_index` rows one resource becomes on the
    /// denormalized layout (`HFS_PG_MAX_COMPOSITE_ROWS`, default
    /// [`DEFAULT_MAX_COMPOSITE_ROWS`](super::search::composite_rows::DEFAULT_MAX_COMPOSITE_ROWS)).
    max_composite_rows: usize,
    /// Opt-in (`HFS_PG_BULK_INDEX_REBUILD_FTS`, default `false`): also defer
    /// `resource_fts` GIN indexes during PostgreSQL bulk index rebuild.
    pub(super) bulk_index_rebuild_fts: bool,
    /// Opt-in (`HFS_PG_COVERING_REFERENCE_INDEX`, default `false`): upgrade
    /// `idx_search_reference_pattern` online with `INCLUDE (resource_id)` at
    /// schema init so reference and cohort lookups avoid `search_index` heap
    /// fetches.
    covering_reference_index: bool,
    /// Opt-in (`HFS_PG_FAST_TYPE_COUNTS`, default `false`): maintain exact
    /// transactional per-type live counts in `resource_type_counts` plus
    /// append-only `resource_type_count_deltas` via statement-level triggers on
    /// `resources`.
    fast_type_counts: bool,
    /// `search_index` layout, read from the marker once the schema is initialized.
    /// Unset until then, which reads as [`IndexLayout::Legacy`] — the form that
    /// is correct against either layout.
    index_layout: Arc<std::sync::OnceLock<super::schema::IndexLayout>>,
    /// Set after schema initialization only when the live-row patient
    /// reference GIN index has been verified. Shared by backend clones.
    patient_export_index_ready: Arc<AtomicBool>,
    /// Set after schema initialization only when `HFS_PG_FAST_TYPE_COUNTS=true`
    /// and the `resource_type_counts` + `resource_type_count_deltas` tables and
    /// triggers have been atomically backfilled and verified. Shared by backend
    /// clones.
    fast_type_counts_ready: Arc<AtomicBool>,
    /// Spawns at most one background delta compactor per backend handle group
    /// (only initialized when `HFS_PG_FAST_TYPE_COUNTS=true`); dropping the
    /// last clone closes the watch channel so the compactor exits promptly.
    fast_type_counts_compactor_shutdown: Arc<std::sync::OnceLock<tokio::sync::watch::Sender<()>>>,
    /// Whether this instance may have the patient export index at all: set by
    /// `init_schema()`, left false by `init_schema_without_patient_export_index()`
    /// so an audit-only store never builds it on demand. Shared by clones.
    patient_export_index_enabled: Arc<AtomicBool>,
    /// Serializes this process's on-demand builds of the patient export
    /// index and tracks failure/busy backoff, so concurrent Patient/Group
    /// `$export` batches start one build and repeated failures do not hammer
    /// PostgreSQL.
    patient_export_on_demand_build: Arc<tokio::sync::Mutex<OnDemandIndexBuildState>>,
    /// Bulk-ingest defer window state of the patient export index
    /// (`begin/end_bulk_ingest`), shared by clones; see `bulk_index_rebuild.rs`.
    pub(super) patient_export_defer: super::bulk_index_rebuild::BulkIndexRebuild,
    /// Per-attempt PostgreSQL `lock_timeout` when dropping
    /// `idx_resources_patient_refs_v1` at the start of a deferred bulk ingest.
    pub(super) patient_export_drop_lock_timeout: Duration,
    /// Base backoff between `DROP INDEX` lock-timeout retries (doubles per retry).
    pub(super) patient_export_drop_retry_backoff: Duration,
    /// Base exponential backoff after an on-demand patient export index build failure.
    on_demand_failure_base_backoff: Duration,
    /// Which per-entry receipts PostgreSQL bulk submit stores (`all` by
    /// default; opt-in `errors_only` via `HFS_BULK_SUBMIT_RECEIPT_MODE`).
    pub(super) bulk_submit_receipt_mode: crate::core::BulkSubmitReceiptMode,
    /// Active `errors_only` file streams verified to have zero prior error
    /// receipts when the stream began, avoiding per-batch `DELETE` queries on
    /// first-attempt passes. Never touched in default `all` mode.
    pub(super) clean_errors_only_files: CleanErrorsOnlyFiles,
    /// Whether PostgreSQL bulk submission expiry uses non-atomic chunked
    /// deletion (`HFS_BULK_SUBMIT_CHUNKED_PURGE`, default `false`).
    pub(super) bulk_submit_chunked_purge: bool,
    /// Skipping already-blank change rows also skips their locks and triggers.
    pub(super) skip_null_purge_updates: bool,
    /// Set once the lazy opt-in `bulk_submissions_untracked_changes` table is
    /// known to exist in this database. Never set or created in default mode.
    pub(super) untracked_changes_table_ready: Arc<AtomicBool>,
    /// Serializes lazy creation of `bulk_submissions_untracked_changes` within
    /// this process when `HFS_BULK_SUBMIT_RECORD_CHANGES=false`.
    pub(super) untracked_changes_ddl_lock: Arc<tokio::sync::Mutex<()>>,
    /// Whether the `resource_fts` table exists, resolved once.
    ///
    /// The FTS write path used to ask `information_schema.tables` on every
    /// single resource write — 254,970 catalog queries in one 5-minute crud
    /// run. The answer only changes when the schema is created or migrated,
    /// both of which happen before the instance serves traffic.
    pub(super) fts_table_exists: Arc<std::sync::OnceLock<bool>>,
    /// Reindex admission is shared by clones and by every reindex entry point.
    pub(super) reindex_admission: Arc<Semaphore>,
    pub(super) reindex_width: usize,
    pub(super) cleanup_tracker: Arc<super::cleanup::CleanupTracker>,
    /// Bulk index rebuild window state (`begin/end_bulk_index_rebuild`),
    /// shared by clones; see `bulk_index_rebuild.rs`.
    pub(super) bulk_index_rebuild: super::bulk_index_rebuild::BulkIndexRebuild,
    /// Lock timeout used when dropping legacy 0.2.12 stored ViewDefinition
    /// objects during schema initialization. Defaults to 10 s; overridden only
    /// by integration tests.
    legacy_stored_view_cleanup_lock_timeout: Duration,
    /// Interval between background retries when startup cleanup of legacy
    /// 0.2.12 stored ViewDefinition objects fails. Defaults to 30 s; overridden
    /// only by integration tests.
    legacy_stored_view_cleanup_retry_interval: Duration,
    /// Ensures at most one background cleanup retry loop runs per backend
    /// handle group.
    legacy_stored_view_cleanup_retry_running: Arc<AtomicBool>,
    /// Liveness token shared across clones of this backend; the background
    /// retry task holds a `Weak` and exits at its next tick once all backend
    /// handles are dropped.
    legacy_stored_view_cleanup_alive: Arc<()>,
    /// TLS connector matching the pool's configuration, shared with
    /// [`crate::sof::postgres::PgInDbRunner`] so out-of-band `CancelRequest`
    /// connections use the same TLS settings.
    pub(super) tls_connector: tls::PostgresTlsConnector,
    #[cfg(test)]
    pub(super) reindex_test_hook: Option<Arc<super::storage::ReindexTestHook>>,
    #[cfg(test)]
    pub(super) reindex_test_pause: Option<Arc<tokio::sync::Notify>>,
    #[cfg(test)]
    pub(super) reindex_test_entered: Option<Arc<tokio::sync::Notify>>,
}

impl Debug for PostgresBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PostgresBackend")
            .field("config", &self.config)
            .field("base_registry_len", &self.registries.base().read().len())
            .finish_non_exhaustive()
    }
}

/// Configuration for the PostgreSQL backend.
///
/// `Debug` is hand-written so the password never reaches a log line (#2149).
#[derive(Clone, Serialize, Deserialize)]
pub struct PostgresConfig {
    /// PostgreSQL host.
    #[serde(default = "default_host")]
    pub host: String,

    /// PostgreSQL port.
    #[serde(default = "default_port")]
    pub port: u16,

    /// Database name.
    #[serde(default = "default_dbname")]
    pub dbname: String,

    /// Database user.
    #[serde(default = "default_user")]
    pub user: String,

    /// Database password.
    #[serde(default)]
    pub password: Option<String>,

    /// SSL mode (`sslmode`). See [`tls`] for what each mode checks.
    #[serde(default)]
    pub ssl_mode: PostgresSslMode,

    /// `sslrootcert`: a PEM file of trusted roots for the verify modes, or
    /// `system` for the platform store (the default when unset).
    #[serde(default)]
    pub ssl_root_cert: Option<String>,

    /// `sslcert`: a client certificate (PEM) for `cert` authentication.
    #[serde(default)]
    pub ssl_cert: Option<PathBuf>,

    /// `sslkey`: the private key (PEM) of [`Self::ssl_cert`].
    #[serde(default)]
    pub ssl_key: Option<PathBuf>,

    /// SCRAM channel binding (`channel_binding`). See [`tls`] for the modes.
    #[serde(default)]
    pub channel_binding: PostgresChannelBinding,

    /// `sslcrl`: a PEM file of certificate revocation lists, checked when
    /// [`Self::ssl_mode`] verifies the server certificate.
    #[serde(default)]
    pub ssl_crl: Option<PathBuf>,

    /// How the TLS handshake starts (`sslnegotiation`).
    #[serde(default)]
    pub ssl_negotiation: PostgresSslNegotiation,

    /// `ssl_min_protocol_version`.
    #[serde(default)]
    pub ssl_min_protocol_version: Option<PostgresTlsVersion>,

    /// `ssl_max_protocol_version`.
    #[serde(default)]
    pub ssl_max_protocol_version: Option<PostgresTlsVersion>,

    /// Maximum number of connections in the pool.
    #[serde(default = "default_max_connections")]
    pub max_connections: usize,

    /// Treat `max_connections` as a default to fit the server, not a fixed size.
    ///
    /// When set, [`PostgresBackend::new`] limits the pool at startup to its share of
    /// half of the server's `max_connections`, shared with the other pools this
    /// process opens against the same host and port (#2216). The URL and
    /// environment constructors set it when `HFS_PG_MAX_CONNECTIONS` gives no
    /// size; a config built by hand keeps `max_connections` as given unless the
    /// caller sets it.
    #[serde(default)]
    pub limit_pool_to_server: bool,

    /// Upper bound, in seconds, for establishing a connection to the server.
    ///
    /// Bounds the whole of connection establishment — DNS, TCP, TLS and the
    /// Postgres startup/auth exchange — via deadpool's `create_timeout`, not just
    /// the TCP handshake that tokio-postgres' own `connect_timeout` covers.
    ///
    /// Raise it for servers that are slow to answer a fresh connection: a cold or
    /// loaded cluster, a cross-region failover, or a TLS handshake against a
    /// distant proxy. Settable as `HFS_PG_CONNECT_TIMEOUT_SECS`.
    #[serde(default = "default_connect_timeout_secs")]
    pub connect_timeout_secs: u64,

    /// Statement timeout in milliseconds.
    #[serde(default = "default_statement_timeout_ms")]
    pub statement_timeout_ms: u64,

    /// Statement budget, in milliseconds, for the cross-tenant
    /// `count_by_tenant` aggregate and no other statement (#1911;
    /// `HFS_PG_COUNT_BY_TENANT_STATEMENT_TIMEOUT_MS`).
    ///
    /// That aggregate reads every live row of every tenant, so its cost grows
    /// with the whole store. It runs as `SET LOCAL statement_timeout` in its
    /// own read-only transaction, so the budget ends with that transaction
    /// and never reaches the pooled session's later statements. When it
    /// expires the call fails with [`BackendError::Timeout`], which callers
    /// must read as "counts unavailable", never as zero.
    ///
    /// The budget only tightens: the count runs under the smaller of this and
    /// [`Self::statement_timeout_ms`] (see
    /// [`Self::effective_count_by_tenant_statement_timeout_ms`]), so raising
    /// it past `HFS_PG_STATEMENT_TIMEOUT_MS` has no effect.
    ///
    /// `GET /admin/tenants`, the existence probe of `DELETE
    /// /admin/tenants/{id}` and the console tenant metrics answer `504` only
    /// when the effective budget is below `HFS_REQUEST_TIMEOUT`, as the
    /// defaults are (25 s against 30 s). The request timeout starts when the
    /// request arrives, before the count, so with a budget at or above it the
    /// request timeout answers `408` first; the budget still ends the count in
    /// PostgreSQL a moment later, and its session stays out of the pool until
    /// then (#1826). The Tenants UI, which counts outside the request timeout,
    /// sees the `Timeout` itself.
    ///
    /// Like `statement_timeout`, it counts lock waits and execution, not
    /// waiting for a pooled connection (`pool_wait_timeout_secs`) or network
    /// time. Those, and the handler's work before the count (`GET
    /// /admin/tenants` lists the tenant registry first), spend the request
    /// timeout's headroom: at defaults a slow count answers `504` only while
    /// they take under the 5 s between budget and request timeout. A pool
    /// checkout that waits longer, possible when the pool is saturated (its
    /// wait is up to 10 s by default), still ends in `408`.
    ///
    /// Default 25 000 (25 s), five seconds under the default 30 s HTTP request
    /// timeout; #1828 picks the same default for the MongoDB backend's count
    /// budget. It is policy, not derived from a large-store measurement. Must be between 1 and 2 147 483 647
    /// (PostgreSQL's limit for `statement_timeout`); [`PostgresBackend::new`]
    /// rejects anything else.
    #[serde(default = "default_count_by_tenant_statement_timeout_ms")]
    pub count_by_tenant_statement_timeout_ms: u64,

    /// `plan_cache_mode` shipped to every pooled connection.
    ///
    /// Defaults to [`PostgresPlanCacheMode::ForceCustomPlan`]. Settable as
    /// `HFS_PG_PLAN_CACHE_MODE` (`force_custom_plan` | `auto` |
    /// `force_generic_plan`). See the type's documentation for why the default
    /// is not PostgreSQL's.
    #[serde(default)]
    pub plan_cache_mode: PostgresPlanCacheMode,

    /// When `idx_resources_patient_refs_v1`, the GIN index only Patient and
    /// Group `$export` read, is built and maintained.
    ///
    /// Defaults to [`PostgresPatientExportIndexMode::Eager`] (built at startup
    /// and maintained on every write). Settable as
    /// `HFS_PG_PATIENT_EXPORT_INDEX` (`eager`, `deferred` or `on_demand`).
    #[serde(default)]
    pub patient_export_index: PostgresPatientExportIndexMode,

    /// How long to wait for a free pooled connection before returning
    /// `BackendError::Unavailable`.
    #[serde(default = "default_pool_wait_timeout_secs")]
    pub pool_wait_timeout_secs: u64,

    /// FHIR version for this backend instance.
    #[serde(default = "crate::default_fhir_version")]
    pub fhir_version: FhirVersion,

    /// Directory containing FHIR SearchParameter spec files.
    #[serde(default)]
    pub data_dir: Option<PathBuf>,

    /// When true, search indexing is offloaded to a secondary backend.
    #[serde(default)]
    pub search_offloaded: bool,

    /// Opt-in flag (`HFS_SOF_MULTITABLE_PREFILTER`, default `false`) enabling
    /// extended multi-table / `IN` / `OR` clinical code `search_index`
    /// prefiltering with a 20,000-row candidate cap.
    #[serde(default = "default_sof_multitable_prefilter")]
    pub sof_multitable_prefilter: bool,

    /// Whether full-mode PostgreSQL SELECT-subquery decorrelation is enabled
    /// (wired from `ServerConfig::sof_pg_decorrelate` / `HFS_SOF_PG_DECORRELATE`,
    /// default `false`).
    #[serde(default = "default_sof_decorrelate")]
    pub sof_decorrelate: bool,

    /// Opt-in flag (`HFS_SOF_PG_SCALAR_FOREACH_FUSION`, default `false`) that
    /// fuses statically `0..1` scalar prefixes of PostgreSQL ViewDefinition
    /// `forEach` / `forEachOrNull` paths into a single type-guarded
    /// `LATERAL jsonb_array_elements(...)` step instead of chaining one unnest
    /// per segment.
    #[serde(default = "default_sof_scalar_foreach_fusion")]
    pub sof_scalar_foreach_fusion: bool,
}

/// `HFS_PG_SSL_MODE`: the minimum `sslmode` for every PostgreSQL connection
/// HFS opens. It raises a weaker `sslmode` on a connection URL and never lowers
/// a stronger one (#2746).
const SSL_MODE_ENV: &str = "HFS_PG_SSL_MODE";
/// `HFS_PG_SSL_ROOT_CERT`: `sslrootcert` when the URL does not set one.
const SSL_ROOT_CERT_ENV: &str = "HFS_PG_SSL_ROOT_CERT";
/// `HFS_PG_SSL_CERT`: `sslcert` when the URL does not set one.
const SSL_CERT_ENV: &str = "HFS_PG_SSL_CERT";
/// `HFS_PG_SSL_KEY`: `sslkey` when the URL does not set one.
const SSL_KEY_ENV: &str = "HFS_PG_SSL_KEY";
/// `HFS_PG_SSL_CRL`: `sslcrl` when the URL does not set one.
const SSL_CRL_ENV: &str = "HFS_PG_SSL_CRL";
/// `HFS_PG_CHANNEL_BINDING`: the minimum `channel_binding` for every
/// PostgreSQL connection HFS opens. It raises a weaker `channel_binding` on a
/// connection URL and never lowers a stronger one.
const CHANNEL_BINDING_ENV: &str = "HFS_PG_CHANNEL_BINDING";

/// The source label of `HFS_DATABASE_URL` in configuration errors.
const DATABASE_URL_ENV: &str = "HFS_DATABASE_URL";

fn config_error(message: String) -> crate::error::StorageError {
    crate::error::StorageError::Backend(BackendError::InvalidConfiguration {
        backend_name: "postgres".to_string(),
        message,
    })
}

/// The effective `sslmode` from a URL's `sslmode` (with the URL's source name)
/// and the raw `HFS_PG_SSL_MODE` value.
///
/// The variable is a minimum: the stronger of the two wins, so a deployment-wide
/// `HFS_PG_SSL_MODE=disable` cannot quietly weaken a `verify-full` written on one
/// URL (the audit database's, say). A weaker variable is ignored with a warning.
/// An unknown variable value is an error, so a misspelt mode cannot fall back
/// to cleartext. With neither set, the mode is `prefer`.
fn resolve_ssl_mode(
    url: Option<(PostgresSslMode, &str)>,
    env_value: Option<&str>,
) -> StorageResult<PostgresSslMode> {
    let env_mode = env_value
        .map(|value| {
            PostgresSslMode::parse(value)
                .ok_or_else(|| config_error(tls::unknown_ssl_mode_message(SSL_MODE_ENV, value)))
        })
        .transpose()?;
    Ok(match (url, env_mode) {
        (Some((url_mode, source)), Some(env_mode)) => {
            if env_mode < url_mode {
                tracing::warn!(
                    "{SSL_MODE_ENV}={} is weaker than sslmode={} on {source} and is ignored for \
                     that connection: {SSL_MODE_ENV} sets a minimum",
                    env_mode.as_str(),
                    url_mode.as_str()
                );
            }
            url_mode.max(env_mode)
        }
        (Some((url_mode, _)), None) => url_mode,
        (None, Some(env_mode)) => env_mode,
        (None, None) => PostgresSslMode::default(),
    })
}

/// The effective `channel_binding` from a URL's `channel_binding` (with the
/// URL's source name) and the raw `HFS_PG_CHANNEL_BINDING` value.
///
/// Like `HFS_PG_SSL_MODE`, the variable is a minimum: the stronger of the two
/// wins, and a weaker variable is ignored with a warning. An unknown variable
/// value is an error. With neither set, the mode is `prefer`.
fn resolve_channel_binding(
    url: Option<(PostgresChannelBinding, &str)>,
    env_value: Option<&str>,
) -> StorageResult<PostgresChannelBinding> {
    let env_mode = env_value
        .map(|value| {
            PostgresChannelBinding::parse(value).ok_or_else(|| {
                config_error(tls::unknown_channel_binding_message(
                    CHANNEL_BINDING_ENV,
                    value,
                ))
            })
        })
        .transpose()?;
    Ok(match (url, env_mode) {
        (Some((url_mode, source)), Some(env_mode)) => {
            if env_mode < url_mode {
                tracing::warn!(
                    "{CHANNEL_BINDING_ENV}={} is weaker than channel_binding={} on {source} and \
                     is ignored for that connection: {CHANNEL_BINDING_ENV} sets a minimum",
                    env_mode.as_str(),
                    url_mode.as_str()
                );
            }
            url_mode.max(env_mode)
        }
        (Some((url_mode, _)), None) => url_mode,
        (None, Some(env_mode)) => env_mode,
        (None, None) => PostgresChannelBinding::default(),
    })
}

/// An error with its `source()` chain, `": "`-joined.
fn error_chain(error: &dyn std::error::Error) -> String {
    let mut out = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let text = cause.to_string();
        if !out.ends_with(&text) {
            out.push_str(": ");
            out.push_str(&text);
        }
        source = cause.source();
    }
    out
}

/// A path-valued variable; unset and empty are the same.
fn env_path(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

/// `plan_cache_mode` for pooled connections.
///
/// PostgreSQL promotes a persistent prepared statement to a **generic plan**
/// after five executions, and a generic plan is one built without the parameter
/// values. For most of this backend that is free money — a primary-key lookup
/// plans the same way either way — which is why the write path's statements were
/// cached with the default `auto` and left there.
///
/// The search path is not most of this backend. Two of its predicate shapes are
/// only sargable when the planner can see the value, and both are hot:
///
/// - `value_reference = $3 OR value_reference LIKE $4 ESCAPE '\'` — the prefix
///   bounds `idx_search_reference_pattern` needs exist only while the pattern is
///   a `Const`. Measured against a 21.8M-row `search_index`:
///   **1,499 buffers under a custom plan, 6,005,788 under a generic one.**
/// - `value_token_code = $3 OR value_token_code = $4` (an OR-list such as
///   `?category=laboratory,vital-signs`) — neither plan can make the `OR` an
///   index condition, but only the custom plan estimates it well enough to pick
///   the `last_updated`-ordered index that lets the `LIMIT` stop early.
///   **464 buffers versus 2,453,618.**
///
/// End to end on those two shapes: 6,349 qps today, 7,626 qps cached with
/// `ForceCustomPlan`, **56.8 qps** cached with `Auto`.
///
/// So the default is `ForceCustomPlan`: it keeps every plan byte-identical to
/// the one this backend produces today (a throwaway statement is planned with
/// its values in hand, which *is* a custom plan) while the statement cache still
/// removes the parse, the parse analysis, the Describe and a round trip. It also
/// retires a hazard the write path already carries — a cached point read that
/// has gone generic can pick a prefix-redundant index and filter, which a
/// sibling seat measured at 1,575 buffers for a three-buffer primary-key lookup.
///
/// `Auto` is PostgreSQL's own default and is the larger win — it is what makes
/// the safe shapes 1.7x rather than 1.2x — but it is not safe to switch on until
/// the reference predicate is rewritten as an explicit range, the way schema v34
/// rewrote the string predicate. The knob exists so that can be A/B'd on the
/// benchmark host without a code change, not because operators should tune it.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PostgresPlanCacheMode {
    /// Plan every execution with the parameter values in hand. The default.
    #[default]
    ForceCustomPlan,
    /// PostgreSQL's own policy: custom for five executions, then generic if the
    /// generic plan does not cost more.
    Auto,
    /// Always use a generic plan. Present for symmetry and A/B measurement;
    /// see the type documentation for what it does to reference search.
    ForceGenericPlan,
}

impl PostgresPlanCacheMode {
    /// The GUC value. A fixed set of literals — nothing derived from
    /// configuration text is ever interpolated into the startup packet.
    fn as_guc(self) -> &'static str {
        match self {
            Self::ForceCustomPlan => "force_custom_plan",
            Self::Auto => "auto",
            Self::ForceGenericPlan => "force_generic_plan",
        }
    }

    /// Parses `HFS_PG_PLAN_CACHE_MODE`. An unrecognised value is ignored rather
    /// than substituted, so a typo cannot silently ship a different plan policy
    /// or a malformed startup packet.
    fn from_env_value(v: &str) -> Option<Self> {
        match v.trim().to_ascii_lowercase().as_str() {
            "force_custom_plan" => Some(Self::ForceCustomPlan),
            "auto" => Some(Self::Auto),
            "force_generic_plan" => Some(Self::ForceGenericPlan),
            _ => None,
        }
    }
}

/// When `idx_resources_patient_refs_v1` is built and maintained
/// (`HFS_PG_PATIENT_EXPORT_INDEX`).
///
/// The index is a GIN index over `hfs_patient_references_v1(data)`, a
/// recursive scan of the whole JSON document, so every live row written to
/// `resources` pays for it. Only Patient and Group `$export` read it, and they
/// return the same rows without it, through a slower JSON predicate. The mode
/// trades write cost during a bulk load against the speed of those exports.
///
/// All HFS instances sharing one PostgreSQL database must use the same mode:
/// an `eager` instance caches readiness at startup and does not re-check the
/// catalog per export batch if another instance drops the index.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PostgresPatientExportIndexMode {
    /// Build the index at startup and maintain it on every write, bulk loads
    /// included. The default (preserves existing behavior).
    #[default]
    Eager,
    /// Build the index at startup. An explicit opt-in where a bulk submit that
    /// defers indexing records and drops the index before writing (under
    /// `lock_timeout = 2 s` per attempt, up to 3 attempts, so behind a long
    /// reader it queues `resources` traffic for at most 2 s per attempt before
    /// rolling back and keeping the index active), and rebuilds it with
    /// `CREATE INDEX CONCURRENTLY` when the ingest ends. If the end-of-ingest
    /// rebuild fails, the bookkeeping row stays recorded and is retried at the
    /// next qualifying bulk ingest end or on server restart (not in the
    /// background).
    Deferred,
    /// Explicit opt-in: do not build the index at startup. The first Patient or
    /// Group `$export` builds it with `CREATE INDEX CONCURRENTLY`; until it is
    /// ready, exports use the JSON predicate.
    OnDemand,
}

/// Per-process backoff state for on-demand `idx_resources_patient_refs_v1` builds.
#[derive(Default)]
struct OnDemandIndexBuildState {
    /// Builds that failed in a row; a build that succeeds resets it.
    consecutive_failures: u32,
    /// Until then, export batches skip the build and use the JSON predicate.
    next_retry_at: Option<std::time::Instant>,
}

impl OnDemandIndexBuildState {
    /// Counts a failed build and holds the next one off for the backoff that
    /// count earns. Returns that backoff, for the log.
    fn record_failure(&mut self, base: Duration) -> Duration {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let backoff = on_demand_build_backoff_with_base(base, self.consecutive_failures);
        self.next_retry_at = Some(std::time::Instant::now() + backoff);
        backoff
    }
}

/// Base exponential backoff after an on-demand index build failure (5 s -> 10 s
/// -> 20 s -> ... -> 300 s).
const ON_DEMAND_BUILD_FAILURE_BASE_BACKOFF: Duration = Duration::from_secs(5);
/// Ceiling on exponential backoff after repeated on-demand build failures.
const ON_DEMAND_BUILD_FAILURE_MAX_BACKOFF: Duration = Duration::from_secs(300);
/// Short cooldown when another process already holds the defer/build lock
/// (active bulk ingest or concurrent build in progress), so rapid export
/// batches do not hammer the catalog while recovering promptly once finished.
const ON_DEMAND_BUILD_BUSY_COOLDOWN: Duration = Duration::from_secs(2);

/// How long to wait before the next on-demand build after
/// `consecutive_failures` failed in a row: `base`, doubled per further
/// failure, up to the ceiling.
fn on_demand_build_backoff_with_base(base: Duration, consecutive_failures: u32) -> Duration {
    let shift = consecutive_failures.saturating_sub(1).min(10);
    let secs = base
        .as_secs()
        .saturating_mul(1u64 << shift)
        .min(ON_DEMAND_BUILD_FAILURE_MAX_BACKOFF.as_secs());
    Duration::from_secs(secs)
}

/// How long to wait before the next on-demand build after
/// `consecutive_failures` failed in a row with the default base backoff.
#[cfg(test)]
pub(super) fn on_demand_build_backoff(consecutive_failures: u32) -> Duration {
    on_demand_build_backoff_with_base(ON_DEMAND_BUILD_FAILURE_BASE_BACKOFF, consecutive_failures)
}

impl PostgresPatientExportIndexMode {
    /// Parses `HFS_PG_PATIENT_EXPORT_INDEX`. Like the other `HFS_PG_*`
    /// settings, an unrecognised value is ignored and the default stays.
    fn from_env_value(v: &str) -> Option<Self> {
        match v.trim().to_ascii_lowercase().as_str() {
            "eager" => Some(Self::Eager),
            "deferred" => Some(Self::Deferred),
            "on_demand" | "on-demand" => Some(Self::OnDemand),
            _ => None,
        }
    }
}

fn default_host() -> String {
    "localhost".to_string()
}

fn default_port() -> u16 {
    5432
}

fn default_dbname() -> String {
    "helios".to_string()
}

fn default_user() -> String {
    "helios".to_string()
}

/// Default pool size.
///
/// FHIR search is dominated by database round-trips rather than local CPU, so
/// connections spend most of their life waiting on the wire and a pool somewhat
/// larger than the core count is right. The ceiling matters more than the floor:
/// past roughly `db_cores * 2` extra connections do not add throughput, they just
/// move the queue out of the client (cheap: a semaphore) and into Postgres
/// (expensive: a backend process and its `work_mem`).
///
/// The old fixed default of 10 throttled search badly — at 30 concurrent clients
/// with multi-second queries, two-thirds of every request's latency was spent
/// waiting for a connection (issue #224).
///
/// Doubling it did not help on a database with cores of its own: 300 concurrent
/// CRUD clients against 8 dedicated PostgreSQL cores ran at a median ~4,400 req/s
/// with 64 connections against ~5,030 with 32, using more database CPU per
/// request (#2216). A database sharing the cores with `hfs` and bound on the WAL
/// flush gained from 64; set `HFS_PG_MAX_CONNECTIONS` there. Started from the
/// URL or the environment, the default is also limited by what the server
/// accepts, see [`PostgresConfig::limit_pool_to_server`].
fn default_max_connections() -> usize {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    (cores * 4).clamp(16, 64)
}

fn default_connect_timeout_secs() -> u64 {
    5
}

/// Reads `HFS_PG_CONNECT_TIMEOUT_SECS`, falling back to the default.
///
/// This value bounds deadpool's `create_timeout` and is therefore a hard ceiling
/// on connection establishment. It must be reachable from every construction path
/// — an operator whose server needs longer than the default has no other way to
/// say so, and before this was wired up the field was dead config, so no
/// deployment has ever had to think about it.
fn connect_timeout_secs_from_env() -> u64 {
    std::env::var("HFS_PG_CONNECT_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(default_connect_timeout_secs)
}

fn default_statement_timeout_ms() -> u64 {
    30000
}

/// Environment variable that sets
/// [`PostgresConfig::count_by_tenant_statement_timeout_ms`] (#1911).
pub(crate) const COUNT_BY_TENANT_STATEMENT_TIMEOUT_MS_ENV: &str =
    "HFS_PG_COUNT_BY_TENANT_STATEMENT_TIMEOUT_MS";

/// Default [`PostgresConfig::count_by_tenant_statement_timeout_ms`]: 25 s, by
/// policy (under the default 30 s HTTP request timeout, so REST callers get
/// `504` rather than `408`).
const DEFAULT_COUNT_BY_TENANT_STATEMENT_TIMEOUT_MS: u64 = 25_000;

fn default_count_by_tenant_statement_timeout_ms() -> u64 {
    DEFAULT_COUNT_BY_TENANT_STATEMENT_TIMEOUT_MS
}

/// Checks a `count_by_tenant` budget. Zero would mean "no limit" to
/// PostgreSQL, and values above `i32::MAX` are refused by it, so both are
/// errors naming the variable.
fn check_count_by_tenant_statement_timeout_ms(ms: u64) -> Result<(), String> {
    if ms == 0 || ms > i32::MAX as u64 {
        return Err(format!(
            "{COUNT_BY_TENANT_STATEMENT_TIMEOUT_MS_ENV} must be between 1 and {}; got {ms}",
            i32::MAX
        ));
    }
    Ok(())
}

/// How long a caller waits for a pooled connection before giving up.
///
/// deadpool's default is to wait forever, which turns database saturation into an
/// unbounded latency tail instead of an honest rejection.
fn default_pool_wait_timeout_secs() -> u64 {
    10
}

fn default_sof_multitable_prefilter() -> bool {
    crate::sof::DEFAULT_SOF_MULTITABLE_PREFILTER
}

fn default_sof_decorrelate() -> bool {
    crate::sof::DEFAULT_SOF_PG_DECORRELATE
}

fn default_sof_scalar_foreach_fusion() -> bool {
    crate::sof::DEFAULT_SOF_PG_SCALAR_FOREACH_FUSION
}

impl Debug for PostgresConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Destructured without `..` so a new field fails to compile until it
        // is classified as secret or not.
        let Self {
            host,
            port,
            dbname,
            user,
            password,
            ssl_mode,
            ssl_root_cert,
            ssl_cert,
            ssl_key,
            channel_binding,
            ssl_crl,
            ssl_negotiation,
            ssl_min_protocol_version,
            ssl_max_protocol_version,
            max_connections,
            limit_pool_to_server,
            connect_timeout_secs,
            statement_timeout_ms,
            count_by_tenant_statement_timeout_ms,
            plan_cache_mode,
            patient_export_index,
            pool_wait_timeout_secs,
            fhir_version,
            data_dir,
            search_offloaded,
            sof_multitable_prefilter,
            sof_decorrelate,
            sof_scalar_foreach_fusion,
        } = self;
        f.debug_struct("PostgresConfig")
            .field("host", host)
            .field("port", port)
            .field("dbname", dbname)
            .field("user", user)
            .field("password", &password.as_ref().map(|_| "[redacted]"))
            .field("ssl_mode", ssl_mode)
            .field("ssl_root_cert", ssl_root_cert)
            .field("ssl_cert", ssl_cert)
            .field("ssl_key", ssl_key)
            .field("channel_binding", channel_binding)
            .field("ssl_crl", ssl_crl)
            .field("ssl_negotiation", ssl_negotiation)
            .field("ssl_min_protocol_version", ssl_min_protocol_version)
            .field("ssl_max_protocol_version", ssl_max_protocol_version)
            .field("max_connections", max_connections)
            .field("limit_pool_to_server", limit_pool_to_server)
            .field("connect_timeout_secs", connect_timeout_secs)
            .field("statement_timeout_ms", statement_timeout_ms)
            .field(
                "count_by_tenant_statement_timeout_ms",
                count_by_tenant_statement_timeout_ms,
            )
            .field("plan_cache_mode", plan_cache_mode)
            .field("patient_export_index", patient_export_index)
            .field("pool_wait_timeout_secs", pool_wait_timeout_secs)
            .field("fhir_version", fhir_version)
            .field("data_dir", data_dir)
            .field("search_offloaded", search_offloaded)
            .field("sof_multitable_prefilter", sof_multitable_prefilter)
            .field("sof_decorrelate", sof_decorrelate)
            .field("sof_scalar_foreach_fusion", sof_scalar_foreach_fusion)
            .finish()
    }
}

impl Default for PostgresConfig {
    fn default() -> Self {
        Self {
            host: default_host(),
            port: default_port(),
            dbname: default_dbname(),
            user: default_user(),
            password: None,
            ssl_mode: PostgresSslMode::default(),
            ssl_root_cert: None,
            ssl_cert: None,
            ssl_key: None,
            channel_binding: PostgresChannelBinding::default(),
            ssl_crl: None,
            ssl_negotiation: PostgresSslNegotiation::default(),
            ssl_min_protocol_version: None,
            ssl_max_protocol_version: None,
            max_connections: default_max_connections(),
            limit_pool_to_server: false,
            connect_timeout_secs: default_connect_timeout_secs(),
            statement_timeout_ms: default_statement_timeout_ms(),
            count_by_tenant_statement_timeout_ms: default_count_by_tenant_statement_timeout_ms(),
            plan_cache_mode: PostgresPlanCacheMode::default(),
            patient_export_index: PostgresPatientExportIndexMode::default(),
            pool_wait_timeout_secs: default_pool_wait_timeout_secs(),
            fhir_version: FhirVersion::default_enabled(),
            data_dir: None,
            search_offloaded: false,
            sof_multitable_prefilter: default_sof_multitable_prefilter(),
            sof_decorrelate: default_sof_decorrelate(),
            sof_scalar_foreach_fusion: default_sof_scalar_foreach_fusion(),
        }
    }
}

impl PostgresConfig {
    /// Applies `HFS_PG_*` tuning overrides.
    ///
    /// Called from every construction path, not just `from_env`. The connection-URL
    /// path (`HFS_DATABASE_URL`, which is how Docker and Kubernetes deployments and
    /// the benchmark all configure the server) previously started from `Default` and
    /// only overwrote host/port/user/password/dbname — so the pool size was pinned
    /// at its default and *no* environment variable could change it (issue #224).
    fn apply_env_overrides(&mut self) {
        // A size that does not parse is ignored like the other knobs, and leaves
        // the default, so it is limited to the server like an unset variable.
        match std::env::var("HFS_PG_MAX_CONNECTIONS")
            .ok()
            .and_then(|v| v.parse().ok())
        {
            Some(v) => {
                self.max_connections = v;
                self.limit_pool_to_server = false;
            }
            None => self.limit_pool_to_server = true,
        }
        if let Some(v) = std::env::var("HFS_PG_STATEMENT_TIMEOUT_MS")
            .ok()
            .and_then(|v| v.parse().ok())
        {
            self.statement_timeout_ms = v;
        }
        // Like its siblings, a value that does not parse is ignored; one that
        // parses but is out of range fails `PostgresBackend::new`.
        if let Some(v) = std::env::var(COUNT_BY_TENANT_STATEMENT_TIMEOUT_MS_ENV)
            .ok()
            .and_then(|v| v.parse().ok())
        {
            self.count_by_tenant_statement_timeout_ms = v;
        }
        if let Some(v) = std::env::var("HFS_PG_POOL_WAIT_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
        {
            self.pool_wait_timeout_secs = v;
        }
        if let Some(v) = std::env::var("HFS_PG_PLAN_CACHE_MODE")
            .ok()
            .and_then(|v| PostgresPlanCacheMode::from_env_value(&v))
        {
            self.plan_cache_mode = v;
        }
        if let Some(v) = std::env::var("HFS_PG_PATIENT_EXPORT_INDEX")
            .ok()
            .and_then(|v| PostgresPatientExportIndexMode::from_env_value(&v))
        {
            self.patient_export_index = v;
        }
    }

    /// Sets the TLS fields from a URL's parameters (`url`, with the URL's
    /// source name) and the `HFS_PG_SSL_*` variables: `HFS_PG_SSL_MODE` is a
    /// minimum (see [`resolve_ssl_mode`]), as is `HFS_PG_CHANNEL_BINDING` (see
    /// [`resolve_channel_binding`]); the certificate and revocation list paths
    /// on the URL win over the variables. `sslnegotiation` and the protocol
    /// versions come from the URL alone.
    fn apply_tls(&mut self, url: Option<(&tls::UrlTlsParams, &str)>) -> StorageResult<()> {
        let env_mode = std::env::var(SSL_MODE_ENV).ok();
        self.ssl_mode = resolve_ssl_mode(
            url.and_then(|(params, source)| params.mode.map(|mode| (mode, source))),
            env_mode.as_deref(),
        )?;
        let params = url.map(|(params, _)| params);
        self.ssl_root_cert = params
            .and_then(|p| p.root_cert.clone())
            .or_else(|| env_path(SSL_ROOT_CERT_ENV));
        self.ssl_cert = params
            .and_then(|p| p.cert.clone())
            .or_else(|| env_path(SSL_CERT_ENV).map(PathBuf::from));
        self.ssl_key = params
            .and_then(|p| p.key.clone())
            .or_else(|| env_path(SSL_KEY_ENV).map(PathBuf::from));
        self.ssl_crl = params
            .and_then(|p| p.crl.clone())
            .or_else(|| env_path(SSL_CRL_ENV).map(PathBuf::from));
        self.ssl_negotiation = params.and_then(|p| p.negotiation).unwrap_or_default();
        self.ssl_min_protocol_version = params.and_then(|p| p.min_protocol_version);
        self.ssl_max_protocol_version = params.and_then(|p| p.max_protocol_version);
        let env_channel_binding = std::env::var(CHANNEL_BINDING_ENV).ok();
        self.channel_binding = resolve_channel_binding(
            url.and_then(|(params, source)| params.channel_binding.map(|mode| (mode, source))),
            env_channel_binding.as_deref(),
        )?;
        Ok(())
    }

    /// The TLS parameters of this configuration.
    pub fn tls_settings(&self) -> PostgresTlsSettings {
        PostgresTlsSettings {
            mode: self.ssl_mode,
            root_cert: self.ssl_root_cert.clone(),
            cert: self.ssl_cert.clone(),
            key: self.ssl_key.clone(),
            channel_binding: self.channel_binding,
            crl: self.ssl_crl.clone(),
            negotiation: self.ssl_negotiation,
            min_protocol_version: self.ssl_min_protocol_version,
            max_protocol_version: self.ssl_max_protocol_version,
        }
    }

    /// The `statement_timeout` the cross-tenant `count_by_tenant` aggregate
    /// runs under (#1911): [`Self::count_by_tenant_statement_timeout_ms`],
    /// capped by [`Self::statement_timeout_ms`] unless that is `0` (no
    /// limit). The count-specific budget can only tighten the general one.
    pub fn effective_count_by_tenant_statement_timeout_ms(&self) -> u64 {
        match self.statement_timeout_ms {
            0 => self.count_by_tenant_statement_timeout_ms,
            general => self.count_by_tenant_statement_timeout_ms.min(general),
        }
    }
}

/// The `options` startup parameter every pooled connection is opened with.
///
/// Both settings must arrive in the startup packet rather than as a post-connect
/// `SET`: a `SET` binds one borrowed session, which says nothing about the
/// connections the pool adds as it grows or replaces after a recycle. For
/// `plan_cache_mode` there is a second reason — the prepared-statement cache is
/// per-connection and a statement first planned under one policy keeps it, so a
/// policy that arrives after the first `prepare_cached` would apply to some
/// statements and not others.
fn startup_options(config: &PostgresConfig) -> String {
    format!(
        "-c statement_timeout={} -c plan_cache_mode={}",
        config.statement_timeout_ms,
        config.plan_cache_mode.as_guc()
    )
}

impl PostgresBackend {
    /// The capabilities this backend declares.
    ///
    /// Invariant across every valid configuration of the backend, so it is
    /// exposed as a constructor-free associated function: [`PostgresBackend::new`]
    /// eagerly verifies connectivity, and without this the declaration would be
    /// unreachable — and therefore untestable — without a live PostgreSQL.
    ///
    /// Both [`Backend::supports`] and [`Backend::capabilities`] delegate here so
    /// the two answers cannot drift apart. They were previously two separately
    /// hand-maintained lists; that duplication is how issue #369's false claim
    /// came to be written twice.
    ///
    /// # Tenancy
    ///
    /// `SharedSchema` **only**, and deliberately so. Every tenant's records live
    /// in one `resources` table keyed by `(tenant_id, resource_type, id)` with a
    /// `tenant_id` discriminator that every query filters on; no schema or
    /// database switching exists in any code path. This is the strategy chosen in
    /// design discussion #28 — it is a decision, not a gap, so please do not
    /// "restore" `SchemaPerTenant` / `DatabasePerTenant` here as a bug fix.
    /// Advertising either of them is what issue #369 corrected.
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
            BackendCapability::PessimisticLocking,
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

    /// Creates a new PostgreSQL backend with the given configuration.
    pub async fn new(mut config: PostgresConfig) -> StorageResult<Self> {
        // Before connecting, so a refused value stops the start at once.
        let max_composite_rows = max_composite_rows_from_env()?;
        check_count_by_tenant_statement_timeout_ms(config.count_by_tenant_statement_timeout_ms)
            .map_err(|message| {
                crate::error::StorageError::Backend(BackendError::Internal {
                    backend_name: "postgres".to_string(),
                    message,
                    source: None,
                })
            })?;
        let (pool, tls_connector) = Self::create_pool(&config)?;

        // Verify connectivity.
        //
        // `statement_timeout` is deliberately NOT set here. It is a session GUC, so
        // a `SET` on one pooled connection binds only that connection — the others,
        // created lazily as the pool grows, inherited the server default (usually
        // 0 = no limit). Under load that meant a runaway query was capped or not
        // depending on which connection it happened to draw. It is now sent in the
        // startup packet by `create_pool`, so every connection carries it.
        let client = pool.get().await.map_err(|e| {
            crate::error::StorageError::Backend(BackendError::ConnectionFailed {
                backend_name: "postgres".to_string(),
                // The chain, not just `Display`: tokio-postgres prints only the
                // error kind ("db error", "error performing TLS handshake"), and
                // the reason (pg_hba rejection, certificate not trusted, ...)
                // is in `source()`.
                message: config
                    .tls_settings()
                    .explain_connection_error(error_chain(&e)),
            })
        })?;

        // Say once whether the link is encrypted, read from the server (#2746).
        tls::log_connection_security(
            &client,
            "fhir-store",
            &format!("{}:{}", config.host, config.port),
            &config.tls_settings(),
        )
        .await;

        // Keep default-sized pools within what the server accepts, together with
        // the other pools of this process on the same server (see `pool_budget`).
        // An explicit size is used as given, with a warning when the pools add up
        // to more than the server's limit. A failed probe leaves the pool alone.
        let server_max = client
            .query_one("SELECT current_setting('max_connections')::int4", &[])
            .await
            .ok()
            .and_then(|row| row.try_get::<_, i32>(0).ok())
            .and_then(|n| usize::try_from(n).ok());
        drop(client);
        let pool_registration = server_max.map(|server_max| {
            Arc::new(super::pool_budget::register(
                &config.host,
                config.port,
                server_max,
                config.max_connections,
                config.limit_pool_to_server,
                &pool,
            ))
        });
        if pool_registration.is_some() && config.limit_pool_to_server {
            config.max_connections = pool.status().max_size;
        }

        // Initialize the per-tenant search parameter registries. Base params
        // (embedded + spec + custom) go into the shared base; each tenant's
        // stored overlay is read from `stored_by_tenant`, populated by
        // `reload_stored_cache` at startup / refresh / SearchParameter writes.
        let stored_by_tenant: StoredByTenant = Arc::new(RwLock::new(HashMap::new()));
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
                        .map(|overlay| overlay.definitions.clone())
                        .unwrap_or_default(),
                )
            },
        )));
        Self::initialize_search_registry(registries.base(), &config);

        Ok(Self {
            pool,
            _pool_registration: pool_registration,
            config,
            registries,
            stored_by_tenant,
            overlay_fingerprint_ttl: overlay_fingerprint_ttl_from_env(),
            reindex_stored_bytes_cap: reindex_stored_bytes_cap_from_env(),
            max_composite_rows,
            bulk_index_rebuild_fts: bulk_index_rebuild_fts_from_env(),
            covering_reference_index: covering_reference_index_from_env(),
            fast_type_counts: fast_type_counts_from_env(),
            index_layout: Arc::new(std::sync::OnceLock::new()),
            patient_export_index_ready: Arc::new(AtomicBool::new(false)),
            fast_type_counts_ready: Arc::new(AtomicBool::new(false)),
            fast_type_counts_compactor_shutdown: Arc::new(std::sync::OnceLock::new()),
            patient_export_index_enabled: Arc::new(AtomicBool::new(false)),
            patient_export_on_demand_build: Arc::new(tokio::sync::Mutex::new(
                OnDemandIndexBuildState::default(),
            )),
            patient_export_defer: Default::default(),
            patient_export_drop_lock_timeout:
                super::bulk_index_rebuild::DEFAULT_PATIENT_EXPORT_DROP_LOCK_TIMEOUT,
            patient_export_drop_retry_backoff:
                super::bulk_index_rebuild::DEFAULT_PATIENT_EXPORT_DROP_RETRY_BACKOFF,
            on_demand_failure_base_backoff: ON_DEMAND_BUILD_FAILURE_BASE_BACKOFF,
            bulk_submit_receipt_mode: crate::core::BulkSubmitReceiptMode::All,
            clean_errors_only_files: Arc::new(std::sync::Mutex::new(
                std::collections::HashSet::new(),
            )),
            bulk_submit_chunked_purge: false,
            skip_null_purge_updates: false,
            untracked_changes_table_ready: Arc::new(AtomicBool::new(false)),
            untracked_changes_ddl_lock: Arc::new(tokio::sync::Mutex::new(())),
            fts_table_exists: Arc::new(std::sync::OnceLock::new()),
            reindex_admission: Arc::new(Semaphore::new(1)),
            reindex_width: 1,
            cleanup_tracker: super::cleanup::CleanupTracker::new(),
            bulk_index_rebuild: Default::default(),
            legacy_stored_view_cleanup_lock_timeout:
                super::schema::LEGACY_STORED_VIEW_DROP_LOCK_TIMEOUT,
            legacy_stored_view_cleanup_retry_interval:
                super::schema::LEGACY_STORED_VIEW_RETRY_INTERVAL,
            legacy_stored_view_cleanup_retry_running: Arc::new(AtomicBool::new(false)),
            legacy_stored_view_cleanup_alive: Arc::new(()),
            tls_connector,
            #[cfg(test)]
            reindex_test_hook: None,
            #[cfg(test)]
            reindex_test_pause: None,
            #[cfg(test)]
            reindex_test_entered: None,
        })
    }

    /// Sets how long a write trusts a validated SearchParameter overlay
    /// without probing the database (see `HFS_PG_SP_FINGERPRINT_TTL_MS`).
    /// `Duration::ZERO` probes on every write.
    #[doc(hidden)]
    pub fn with_overlay_fingerprint_ttl(mut self, ttl: Duration) -> Self {
        self.overlay_fingerprint_ttl = ttl;
        self
    }

    /// Selects whether byte-capped reindex page fetches measure rows by
    /// `pg_column_size(data)` (stored/compressed bytes) instead of the default
    /// `octet_length(data::text)` (decoded JSON text bytes). See
    /// `HFS_PG_REINDEX_STORED_BYTES_CAP`.
    pub fn with_reindex_stored_bytes_cap(mut self, enabled: bool) -> Self {
        self.reindex_stored_bytes_cap = enabled;
        self
    }

    /// Sets the most composite `search_index` rows one resource becomes on the
    /// denormalized layout, as `HFS_PG_MAX_COMPOSITE_ROWS` does. A group of
    /// composite component values that would take a resource past the limit is
    /// not indexed, so composite searches do not find that resource through
    /// it. Refuses a value under 1,024.
    ///
    /// The limit applies to resources written or reindexed from now on; rows
    /// already in the index are not revisited.
    pub fn with_max_composite_rows(mut self, rows: usize) -> StorageResult<Self> {
        self.max_composite_rows =
            super::search::composite_rows::check_max_composite_rows(rows).map_err(config_error)?;
        Ok(self)
    }

    /// The composite row limit of one resource.
    pub(crate) fn max_composite_rows(&self) -> usize {
        self.max_composite_rows
    }

    /// Opts into deferring `resource_fts` GIN indexes alongside `search_index`
    /// value indexes during PostgreSQL bulk index rebuild. See
    /// `HFS_PG_BULK_INDEX_REBUILD_FTS`.
    pub fn with_bulk_index_rebuild_fts(mut self, enabled: bool) -> Self {
        self.bulk_index_rebuild_fts = enabled;
        self
    }

    /// Opts into upgrading `idx_search_reference_pattern` online with
    /// `INCLUDE (resource_id)` during [`Self::init_schema`] (see
    /// `HFS_PG_COVERING_REFERENCE_INDEX`). Default is `false` so startup never
    /// triggers a background or blocking rebuild of an existing index unless
    /// requested.
    pub fn with_covering_reference_index(mut self, enabled: bool) -> Self {
        self.covering_reference_index = enabled;
        self
    }

    /// Opts into maintaining transactional live counts via append-only
    /// `resource_type_count_deltas` + compacted `resource_type_counts` and
    /// statement-level triggers on `resources` during [`Self::init_schema`]
    /// (see `HFS_PG_FAST_TYPE_COUNTS`). Default is `false` so default writes
    /// pay zero trigger overhead.
    pub fn with_fast_type_counts(mut self, enabled: bool) -> Self {
        self.fast_type_counts = enabled;
        self
    }

    /// Manually runs a bounded compaction pass folding committed rows from
    /// `resource_type_count_deltas` into `resource_type_counts`. No-op returning
    /// `0` when fast type counts are not enabled. `#[doc(hidden)] pub` for
    /// integration tests.
    #[doc(hidden)]
    pub async fn compact_fast_type_counts(&self) -> StorageResult<u64> {
        if !self.has_fast_type_counts() {
            return Ok(0);
        }
        let mut client = self.get_client().await?;
        super::schema::compact_fast_type_counts_once(&mut client).await
    }

    /// Runs one tick of the background compactor, exactly as its loop does,
    /// connection checkout included. `#[doc(hidden)] pub` for integration
    /// tests.
    #[doc(hidden)]
    pub async fn run_fast_type_counts_compactor_tick(&self) -> StorageResult<u64> {
        super::schema::run_fast_type_counts_compactor_tick(&self.pool)
            .await
            .unwrap_or(Ok(0))
    }

    /// Overrides the lock timeout and background retry interval of the legacy
    /// 0.2.12 stored ViewDefinition cleanup. `#[doc(hidden)] pub` only for the
    /// PostgreSQL integration tests (`tests/postgres_tests.rs`).
    #[doc(hidden)]
    pub fn with_legacy_stored_view_cleanup_timing(
        mut self,
        lock_timeout: Duration,
        retry_interval: Duration,
    ) -> Self {
        self.legacy_stored_view_cleanup_lock_timeout = lock_timeout;
        self.legacy_stored_view_cleanup_retry_interval = retry_interval;
        self
    }

    /// Shortens the `DROP INDEX` lock timeout and retry backoff of a deferred
    /// bulk ingest, so a test of the timeout does not wait the real seconds.
    #[cfg(test)]
    pub(super) fn with_patient_export_drop_timing(
        mut self,
        lock_timeout: Duration,
        retry_backoff: Duration,
    ) -> Self {
        self.patient_export_drop_lock_timeout = lock_timeout;
        self.patient_export_drop_retry_backoff = retry_backoff;
        self
    }

    /// Overrides the base exponential backoff after an on-demand patient export
    /// index build failure so tests do not race wall-clock timers.
    #[cfg(test)]
    pub(super) fn with_on_demand_failure_backoff(mut self, base: Duration) -> Self {
        self.on_demand_failure_base_backoff = base;
        self
    }

    /// The on-demand build's consecutive failures, and whether a retry time
    /// is set (after a failure or while another process was busy).
    #[cfg(test)]
    pub(super) async fn on_demand_backoff_state(&self) -> (u32, bool) {
        let state = self.patient_export_on_demand_build.lock().await;
        (state.consecutive_failures, state.next_retry_at.is_some())
    }

    /// Selects the per-entry receipt persistence mode used by PostgreSQL bulk
    /// submit (`HFS_BULK_SUBMIT_RECEIPT_MODE`). Defaults to
    /// [`crate::core::BulkSubmitReceiptMode::All`].
    pub fn with_bulk_submit_receipt_mode(
        mut self,
        mode: crate::core::BulkSubmitReceiptMode,
    ) -> Self {
        self.bulk_submit_receipt_mode = mode;
        self
    }

    /// Builder hook retained for `HFS_BULK_SUBMIT_RECORD_CHANGES` wiring.
    ///
    /// Per-batch change recording is controlled by
    /// [`crate::core::BulkProcessingOptions::record_changes`], and
    /// `list_changes` / `rollback_change` always check persisted untracked
    /// markers regardless of this setting.
    pub fn with_bulk_submit_record_changes(self, _record_changes: bool) -> Self {
        self
    }

    /// Opt into non-atomic chunked submission expiry (`HFS_BULK_SUBMIT_CHUNKED_PURGE`).
    pub fn with_bulk_submit_chunked_purge(mut self, enabled: bool) -> Self {
        self.bulk_submit_chunked_purge = enabled;
        self
    }

    /// Opt into skipping already-blank change rows during resource erasure.
    pub fn with_skip_null_purge_updates(mut self, enabled: bool) -> Self {
        self.skip_null_purge_updates = enabled;
        self
    }

    /// Selects the maximum number of concurrent reindex writers on this instance.
    /// Clones share one semaphore, including manual jobs, automatic jobs, and
    /// per-resource fallback. The effective width is capped by the connection
    /// pool. Ordinary library construction remains serial. HFS calls this only
    /// for standalone PostgreSQL, using the effective bulk-submit file
    /// concurrency; deployments configured above one opt in on upgrade.
    pub fn with_reindex_concurrency(mut self, requested: usize) -> Self {
        let width = requested
            .max(1)
            .min(self.config.max_connections.max(1))
            .min(u32::MAX as usize);
        self.reindex_admission = Arc::new(Semaphore::new(width));
        self.reindex_width = width;
        self
    }

    /// The reindex width [`Self::with_reindex_concurrency`] selected: how
    /// many reindex write groups this instance admits at once.
    pub fn reindex_width(&self) -> usize {
        self.reindex_width
    }

    /// Waits until exceptional rollback tasks have settled or discarded their
    /// managed PostgreSQL sessions. A discarded server session may still be
    /// finishing a request; this is not a server-idle guarantee.
    pub async fn wait_postgres_cleanup(&self) {
        self.cleanup_tracker.wait().await;
    }

    /// Creates a backend from a connection string.
    ///
    /// The URL carries the connection's identity (host, port, database,
    /// credentials); `HFS_PG_CONNECT_TIMEOUT_SECS` still applies on top of it, so
    /// a URL-configured deployment can tune connection establishment exactly as an
    /// `HFS_PG_*`-configured one can.
    pub async fn from_connection_string(url: &str) -> StorageResult<Self> {
        Self::new(Self::config_from_connection_string(url)?).await
    }

    /// [`Self::from_connection_string`] for a URL read from `source`
    /// (`HTS_DATABASE_URL`, ...), which configuration errors name.
    pub async fn from_named_connection_string(url: &str, source: &str) -> StorageResult<Self> {
        Self::new(Self::config_from_named_connection_string(url, source)?).await
    }

    /// Builds the configuration `from_connection_string` would connect with,
    /// without connecting. Callers that need to override config fields the URL
    /// cannot express (e.g. the server's default FHIR version) adjust the
    /// returned config and pass it to [`PostgresBackend::new`].
    pub fn config_from_connection_string(url: &str) -> StorageResult<PostgresConfig> {
        Self::config_from_named_connection_string(url, DATABASE_URL_ENV)
    }

    /// [`Self::config_from_connection_string`] for a URL read from `source`
    /// (`HFS_AUDIT_DATABASE_URL`, ...), which configuration errors name.
    pub fn config_from_named_connection_string(
        url: &str,
        source: &str,
    ) -> StorageResult<PostgresConfig> {
        let mut config = Self::parse_connection_string_from(url, source)?;
        config.connect_timeout_secs = connect_timeout_secs_from_env();
        Ok(config)
    }

    /// Creates a backend from environment variables.
    ///
    /// Reads the following environment variables:
    /// - `HFS_PG_HOST` (default: "localhost")
    /// - `HFS_PG_PORT` (default: 5432)
    /// - `HFS_PG_DBNAME` (default: "helios")
    /// - `HFS_PG_USER` (default: "helios")
    /// - `HFS_PG_PASSWORD`
    /// - `HFS_PG_SSL_MODE` (default: "prefer"; an unknown value is an error)
    /// - `HFS_PG_MAX_CONNECTIONS` (default: `cores * 4`, clamped to 16..=64 and, at
    ///   startup, to this pool's share of half of the server's `max_connections`)
    /// - `HFS_PG_CONNECT_TIMEOUT_SECS` (default: 5)
    /// - `HFS_PG_STATEMENT_TIMEOUT_MS` (default: 30000)
    /// - `HFS_PG_POOL_WAIT_TIMEOUT_SECS` (default: 10)
    /// - `HFS_PG_COUNT_BY_TENANT_STATEMENT_TIMEOUT_MS` (default: 25000)
    pub async fn from_env() -> StorageResult<Self> {
        Self::new(Self::config_from_env()?).await
    }

    /// Builds the configuration `from_env` would connect with, without
    /// connecting. Same override contract as
    /// [`PostgresBackend::config_from_connection_string`].
    pub fn config_from_env() -> StorageResult<PostgresConfig> {
        let mut config = PostgresConfig {
            host: std::env::var("HFS_PG_HOST").unwrap_or_else(|_| default_host()),
            port: std::env::var("HFS_PG_PORT")
                .ok()
                .and_then(|p| p.parse().ok())
                .unwrap_or_else(default_port),
            dbname: std::env::var("HFS_PG_DBNAME").unwrap_or_else(|_| default_dbname()),
            user: std::env::var("HFS_PG_USER").unwrap_or_else(|_| default_user()),
            password: std::env::var("HFS_PG_PASSWORD").ok(),
            // The other tuning knobs are applied by `apply_env_overrides` below;
            // `connect_timeout_secs` reads its env var through a dedicated helper so
            // the connection-URL path can pick it up the same way.
            connect_timeout_secs: connect_timeout_secs_from_env(),
            ..Default::default()
        };
        // Pool/timeout knobs are applied through the shared helper so this path and
        // the connection-URL path cannot drift apart again.
        config.apply_env_overrides();
        config.apply_tls(None)?;
        Ok(config)
    }

    fn create_pool(config: &PostgresConfig) -> StorageResult<(Pool, tls::PostgresTlsConnector)> {
        let mut cfg = Config::new();
        cfg.host = Some(config.host.clone());
        cfg.port = Some(config.port);
        cfg.dbname = Some(config.dbname.clone());
        cfg.user = Some(config.user.clone());
        cfg.password = config.password.clone();
        // The driver knows disable / prefer / require; the certificate checks of
        // the verify modes live in the connector (#2746).
        cfg.ssl_mode = Some(config.ssl_mode.driver_mode());
        let tls_settings = config.tls_settings();
        let tls = tls_settings.connector().map_err(|message| {
            config_error(format!(
                "TLS for {}:{} (sslmode={}): {message}",
                config.host,
                config.port,
                config.ssl_mode.as_str()
            ))
        })?;

        let connect_timeout = Duration::from_secs(config.connect_timeout_secs);

        // Bound the TCP handshake. NOTE: tokio-postgres applies `connect_timeout`
        // to `TcpStream::connect` and nothing else — DNS resolution, the TLS
        // handshake and the Postgres startup/auth exchange are all awaited
        // unbounded. So this alone does NOT bound connection establishment; the
        // deadpool `create` timeout below covers the rest.
        cfg.connect_timeout = Some(connect_timeout);

        // Ship `statement_timeout` in the startup packet so it applies to every
        // connection the pool ever creates — including ones added as the pool grows
        // and ones replaced after a recycle. A post-connect `SET` on a single
        // borrowed client cannot make that guarantee (it binds only that session),
        // and a per-connection hook would cost an extra round-trip.
        //
        // `plan_cache_mode` rides along for the same reason, and because it must
        // hold for the connection's whole life: the statement cache is
        // per-connection and a statement prepared before a `SET` would keep
        // whichever policy was in force when it was first planned. See
        // [`PostgresPlanCacheMode`] for what the default protects.
        cfg.options = Some(startup_options(config));
        // Makes HFS connections identifiable in pg_stat_activity.
        cfg.application_name = Some("hfs".to_string());

        let pool = config
            .tls_settings()
            .pool_builder(&cfg, tls.clone())
            .map_err(|e| {
                crate::error::StorageError::Backend(BackendError::Internal {
                    backend_name: "postgres".to_string(),
                    message: format!("Failed to create pool builder: {}", e),
                    source: None,
                })
            })?
            .max_size(config.max_connections)
            // deadpool waits forever by default, so a saturated pool — or a database
            // that accepts TCP but stalls the startup handshake — becomes an
            // unbounded latency tail. Bound the wait and surface exhaustion as a
            // fast `Unavailable` (503) instead of a request that hangs for a minute.
            //
            // `create` also bounds the whole of `Manager::create` (DNS + TCP + TLS +
            // auth). Without it, a peer that completes the TCP handshake and then
            // never answers — a hung server, or a load balancer accepting into a
            // blackhole — hangs the caller forever, since the kernel's SYN-retry only
            // covers failures that never complete the handshake.
            .timeouts(deadpool_postgres::Timeouts {
                wait: Some(std::time::Duration::from_secs(
                    config.pool_wait_timeout_secs,
                )),
                create: Some(connect_timeout),
                recycle: Some(connect_timeout),
            })
            .runtime(Runtime::Tokio1)
            .build()
            .map_err(|e| {
                crate::error::StorageError::Backend(crate::error::connection_failed("postgres", &e))
            })?;

        Ok((pool, tls))
    }

    #[cfg(test)]
    fn parse_connection_string(url: &str) -> StorageResult<PostgresConfig> {
        Self::parse_connection_string_from(url, DATABASE_URL_ENV)
    }

    fn parse_connection_string_from(url: &str, source: &str) -> StorageResult<PostgresConfig> {
        // Parse postgres:// URL format
        // postgres://user:password@host:port/dbname[?params]
        let url = url
            .strip_prefix("postgres://")
            .or_else(|| url.strip_prefix("postgresql://"))
            .unwrap_or(url);

        // Split the query string off before splitting on '/', otherwise it lands
        // in `dbname` verbatim (`.../postgres?sslmode=require` → dbname
        // "postgres?sslmode=require", which no server will resolve). The TLS
        // parameters are the ones read from it.
        let (url, query) = match url.split_once('?') {
            Some((url, query)) => (url, Some(query)),
            None => (url, None),
        };

        let mut config = PostgresConfig::default();
        let tls_params = match query {
            Some(query) => tls::take_tls_params(query, source).map_err(config_error)?.0,
            None => tls::UrlTlsParams::default(),
        };

        // Split user:password@host:port/dbname
        if let Some((userinfo, rest)) = url.split_once('@') {
            if let Some((user, password)) = userinfo.split_once(':') {
                config.user = user.to_string();
                config.password = Some(password.to_string());
            } else {
                config.user = userinfo.to_string();
            }

            if let Some((hostport, dbname)) = rest.split_once('/') {
                if let Some((host, port)) = hostport.split_once(':') {
                    config.host = host.to_string();
                    config.port = port.parse().unwrap_or(5432);
                } else {
                    config.host = hostport.to_string();
                }
                config.dbname = dbname.to_string();
            } else if let Some((host, port)) = rest.split_once(':') {
                config.host = host.to_string();
                config.port = port.parse().unwrap_or(5432);
            } else {
                config.host = rest.to_string();
            }
        }

        config.apply_env_overrides();
        config.apply_tls(Some((&tls_params, source)))?;
        Ok(config)
    }

    fn initialize_search_registry(
        registry: &Arc<RwLock<SearchParameterRegistry>>,
        config: &PostgresConfig,
    ) {
        let loader = SearchParameterLoader::new(config.fhir_version);
        let mut reg = registry.write();

        let mut fallback_count = 0;
        let mut spec_count = 0;
        let mut spec_file: Option<PathBuf> = None;
        let mut custom_count = 0;
        let mut custom_files: Vec<String> = Vec::new();

        // 1. Load minimal embedded fallback params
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

        // 2. Load spec file params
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

        // 3. Load custom SearchParameters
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
            "PostgreSQL SearchParameter registry initialized: {} total ({} spec{}, {} fallback, {} custom{}) covering {} resource types",
            reg.len(),
            spec_count,
            spec_info,
            fallback_count,
            custom_count,
            custom_info,
            resource_type_count
        );
    }

    /// Initialize the database schema.
    ///
    /// Builds the patient export candidate index even when search is
    /// offloaded: `$export` still reads compartments from PostgreSQL (#1663).
    pub async fn init_schema(&self) -> StorageResult<()> {
        self.init_schema_with_patient_export_index(super::schema::SchemaInitOptions {
            build_patient_export_index: true,
            patient_export_index_mode: self.config.patient_export_index,
            build_covering_reference_index: !self.is_search_offloaded()
                && self.covering_reference_index,
            enable_fast_type_counts: self.fast_type_counts,
            cleanup_legacy_stored_views: true,
            legacy_cleanup_lock_timeout: self.legacy_stored_view_cleanup_lock_timeout,
        })
        .await
    }

    /// Initialize the schema for an audit-only backend without the large
    /// patient export acceleration index, covering reference index, fast type
    /// counts, or legacy stored-view cleanup.
    pub async fn init_schema_without_patient_export_index(&self) -> StorageResult<()> {
        self.init_schema_with_patient_export_index(super::schema::SchemaInitOptions {
            build_patient_export_index: false,
            patient_export_index_mode: self.config.patient_export_index,
            build_covering_reference_index: false,
            enable_fast_type_counts: false,
            cleanup_legacy_stored_views: false,
            legacy_cleanup_lock_timeout: self.legacy_stored_view_cleanup_lock_timeout,
        })
        .await
    }

    async fn init_schema_with_patient_export_index(
        &self,
        mut options: super::schema::SchemaInitOptions,
    ) -> StorageResult<()> {
        self.patient_export_index_ready
            .store(false, Ordering::Release);
        self.fast_type_counts_ready.store(false, Ordering::Release);
        self.patient_export_index_enabled
            .store(options.build_patient_export_index, Ordering::Release);
        // A bulk index rebuild or bulk ingest that died inside its window left
        // indexes dropped and recorded; rebuild them before the migrations look
        // at the schema (a no-op unless such a record exists and no other
        // process's run is inside its window).
        //
        // When the opt-in covering reference index upgrade is enabled, hold
        // the exclusive `search_index` bulk-rebuild lock across both
        // deferred-index recovery and schema initialization so a concurrent
        // bulk rebuild cannot drop `search_index` indexes during the upgrade,
        // and any pending `search_index` deferred rows are healed atomically
        // under that same lock while `patient_export_index` healing continues
        // independently on its own lock.
        let covering_rebuild_guard = if options.build_covering_reference_index {
            match self
                .prepare_covering_reference_index_upgrade(
                    options.build_patient_export_index,
                    options.patient_export_index_mode,
                )
                .await
            {
                Ok(Some(session)) => Some(session),
                Ok(None) => {
                    options.build_covering_reference_index = false;
                    None
                }
                Err(error) => {
                    tracing::warn!(
                        "could not prepare covering reference index upgrade or rebuild deferred \
                         search_index indexes; skipping covering reference index for this startup: \
                         {error}"
                    );
                    options.build_covering_reference_index = false;
                    None
                }
            }
        } else {
            if let Err(error) = self
                .heal_deferred_indexes(
                    options.build_patient_export_index,
                    options.patient_export_index_mode,
                )
                .await
            {
                tracing::warn!(
                    "could not rebuild search_index indexes left by an interrupted bulk index rebuild: {error}"
                );
            }
            None
        };
        let client = self.get_client().await?;
        let outcome =
            super::schema::initialize_schema_with_patient_export_index(client, options).await?;
        // Structurally closes the out-of-pool session and releases the
        // exclusive bulk-rebuild advisory lock; on early `?`, panic, or
        // cancellation the guard's Drop does the same.
        drop(covering_rebuild_guard);
        self.patient_export_index_ready
            .store(outcome.patient_export_index_ready, Ordering::Release);
        self.fast_type_counts_ready
            .store(outcome.fast_type_counts_ready, Ordering::Release);
        if outcome.fast_type_counts_ready {
            let mut shutdown_rx = None;
            self.fast_type_counts_compactor_shutdown.get_or_init(|| {
                let (tx, rx) = tokio::sync::watch::channel(());
                shutdown_rx = Some(rx);
                tx
            });
            if let Some(rx) = shutdown_rx {
                super::schema::spawn_fast_type_counts_compactor(self.pool.clone(), rx);
            }
        }
        let layout_client = self.get_client().await?;
        let _ = self
            .index_layout
            .set(super::schema::read_index_layout(&layout_client).await);
        // Populate the per-tenant stored-param cache so the registries can build
        // each tenant's overlay lazily.
        self.reload_stored_cache().await?;
        if outcome.legacy_stored_views_retry_needed
            && self
                .legacy_stored_view_cleanup_retry_running
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            super::schema::spawn_legacy_stored_view_cleanup_retry(
                self.pool.clone(),
                self.legacy_stored_view_cleanup_retry_interval,
                self.legacy_stored_view_cleanup_lock_timeout,
                Arc::clone(&self.legacy_stored_view_cleanup_retry_running),
                Arc::downgrade(&self.legacy_stored_view_cleanup_alive),
            );
        }
        Ok(())
    }

    /// Reads the `search_index` layout of a database that another backend
    /// instance has already initialized, without running the migrations.
    ///
    /// [`init_schema`](Self::init_schema) records the layout on the instance it
    /// is called on. A second instance over the same database that never calls
    /// it reads as [`IndexLayout::Legacy`](super::schema::IndexLayout::Legacy):
    /// correct against either layout, but not the composite rows and query
    /// form a fresh database runs in production. Call this on such an instance
    /// to make it follow the database's marker. It does nothing when the
    /// layout is already known.
    pub async fn load_index_layout(&self) -> StorageResult<()> {
        if self.index_layout.get().is_some() {
            return Ok(());
        }
        let client = self.get_client().await?;
        let _ = self
            .index_layout
            .set(super::schema::read_index_layout(&client).await);
        Ok(())
    }

    /// Whether patient-scoped export may use the indexed candidate predicate.
    pub(crate) fn has_patient_export_index(&self) -> bool {
        self.patient_export_index_ready.load(Ordering::Acquire)
    }

    /// Whether unfiltered live counts may be served from
    /// `resource_type_counts` plus `resource_type_count_deltas`
    /// (`HFS_PG_FAST_TYPE_COUNTS=true`).
    pub(crate) fn has_fast_type_counts(&self) -> bool {
        self.fast_type_counts_ready.load(Ordering::Acquire)
    }

    /// Records whether the patient export index is usable right now. The flag
    /// is this process's cache of the catalog, shared by backend clones.
    pub(crate) fn set_patient_export_index_ready(&self, ready: bool) {
        self.patient_export_index_ready
            .store(ready, Ordering::Release);
    }

    /// Whether a Patient/Group `$export` batch may use the indexed candidate
    /// predicate, building the index first when the mode asks for that.
    ///
    /// `false` always means "use the tenant-scoped JSON predicate", never an
    /// error: the index only accelerates the export.
    ///
    /// - An instance initialized without the index (audit-only): `false`.
    /// - [`PostgresPatientExportIndexMode::Eager`] (default): returns the
    ///   startup-verified cached flag directly with zero database round trips.
    ///   A startup build that failed therefore stays failed until the next
    ///   restart, as it always has: no export batch re-checks the catalog.
    /// - [`PostgresPatientExportIndexMode::Deferred`]: another process may drop
    ///   the index during a bulk ingest window, so the live catalog state is
    ///   checked before choosing the indexed candidate CTE (avoiding a full
    ///   cross-tenant table scan on a stale `ready` flag).
    /// - [`PostgresPatientExportIndexMode::OnDemand`]: checks the live catalog
    ///   state first; if absent/unusable, serializes per-process builds with
    ///   bounded exponential backoff on repeated failures and coordinates
    ///   across processes via the patient export index advisory lock so an
    ///   active bulk ingest or another process's concurrent build is never
    ///   interrupted or dropped.
    pub(crate) async fn ensure_patient_export_index_for_export(&self) -> bool {
        if !self.patient_export_index_enabled.load(Ordering::Acquire) {
            return false;
        }
        match self.config.patient_export_index {
            PostgresPatientExportIndexMode::Eager => self.has_patient_export_index(),
            PostgresPatientExportIndexMode::Deferred => {
                let Ok(client) = self.get_client().await else {
                    self.set_patient_export_index_ready(false);
                    return false;
                };
                match super::schema::patient_export_index_state(&client).await {
                    Ok(Some(true)) => {
                        self.set_patient_export_index_ready(true);
                        true
                    }
                    _ => {
                        self.set_patient_export_index_ready(false);
                        false
                    }
                }
            }
            PostgresPatientExportIndexMode::OnDemand => {
                self.ensure_patient_export_index_on_demand().await
            }
        }
    }

    /// The [`PostgresPatientExportIndexMode::OnDemand`] arm of
    /// [`Self::ensure_patient_export_index_for_export`]: `true` when the index
    /// is usable, building it first if it is missing or unusable.
    async fn ensure_patient_export_index_on_demand(&self) -> bool {
        // The cached flag may be stale: another process's bulk ingest drops
        // the index. Trust it only as far as the catalog agrees.
        if self.has_patient_export_index() {
            let Ok(client) = self.get_client().await else {
                self.set_patient_export_index_ready(false);
                return false;
            };
            if matches!(
                super::schema::patient_export_index_state(&client).await,
                Ok(Some(true))
            ) {
                return true;
            }
            self.set_patient_export_index_ready(false);
        }

        let mut build = self.patient_export_on_demand_build.lock().await;
        if build
            .next_retry_at
            .is_some_and(|retry_at| std::time::Instant::now() < retry_at)
        {
            return false;
        }
        let Ok(pooled) = self.get_client().await else {
            return false;
        };
        // Take the connection out of the pool so session-level build
        // settings and the cross-process advisory lock are guaranteed
        // to vanish on drop even if a reset or unlock fails.
        let build_conn = deadpool_postgres::Object::take(pooled);
        // `ensure_patient_export_index_opt_in` reads the catalog before it builds, so
        // a build that another batch or process finished while this one waited
        // for the mutex is found, not repeated.
        match super::schema::ensure_patient_export_index_opt_in(&build_conn).await {
            Ok(super::schema::EnsurePatientExportIndexOutcome::Ready) => {
                build.consecutive_failures = 0;
                build.next_retry_at = None;
                self.set_patient_export_index_ready(true);
                true
            }
            Ok(super::schema::EnsurePatientExportIndexOutcome::Busy) => {
                build.next_retry_at =
                    Some(std::time::Instant::now() + ON_DEMAND_BUILD_BUSY_COOLDOWN);
                self.set_patient_export_index_ready(false);
                false
            }
            Ok(super::schema::EnsurePatientExportIndexOutcome::Failed) => {
                let backoff = build.record_failure(self.on_demand_failure_base_backoff);
                self.set_patient_export_index_ready(false);
                tracing::warn!(
                    consecutive_failures = build.consecutive_failures,
                    retry_after_secs = backoff.as_secs(),
                    "On-demand patient export index build failed; backing off and using JSON fallback"
                );
                false
            }
            Err(error) => {
                let backoff = build.record_failure(self.on_demand_failure_base_backoff);
                self.set_patient_export_index_ready(false);
                tracing::warn!(
                    %error,
                    consecutive_failures = build.consecutive_failures,
                    retry_after_secs = backoff.as_secs(),
                    "On-demand patient export index build errored; backing off and using JSON fallback"
                );
                false
            }
        }
    }

    /// The `search_index` layout this database is in.
    pub(crate) fn index_layout(&self) -> super::schema::IndexLayout {
        self.index_layout
            .get()
            .copied()
            .unwrap_or(super::schema::IndexLayout::Legacy)
    }

    /// Declares that `search_index` rows of `(tenant, resource_type, param)`
    /// carry a NULL `last_updated`, exactly as a writer in this process does
    /// through `note_null_rows` before it commits such rows.
    ///
    /// HFS only ever writes NULL `last_updated` for contained-resource
    /// memberships (`is_contained`), which the eligibility cache learns from the
    /// database. A test that fabricates NULLs by raw `UPDATE` on ordinary rows
    /// plays an out-of-band writer the cache cannot see, so it declares them
    /// here. `#[doc(hidden)] pub` only for the integration tests.
    #[doc(hidden)]
    pub fn declare_null_last_updated_rows(&self, tenant: &str, resource_type: &str, param: &str) {
        super::null_timestamp_facts::note_null_rows(tenant, resource_type, param);
    }

    /// The statement [`Self::reload_stored_cache`] runs to read every tenant's
    /// stored SearchParameters, at startup and on every refresh.
    ///
    /// `#[doc(hidden)] pub` only so the integration tests can `EXPLAIN` the
    /// exact statement and pin that it seeks by `tenant_id` (#1664).
    #[doc(hidden)]
    pub const STORED_SEARCH_PARAMETERS_SQL: &'static str = "WITH RECURSIVE tenant_ids (tenant_id) AS ( \
             (SELECT tenant_id FROM resources ORDER BY tenant_id LIMIT 1) \
             UNION ALL \
             SELECT (SELECT r.tenant_id FROM resources r \
                     WHERE r.tenant_id > t.tenant_id \
                     ORDER BY r.tenant_id LIMIT 1) \
             FROM tenant_ids t WHERE t.tenant_id IS NOT NULL \
         ) \
         SELECT t.tenant_id, r.data \
         FROM tenant_ids t \
         CROSS JOIN LATERAL ( \
             SELECT r.data FROM resources r \
             WHERE r.tenant_id = t.tenant_id \
               AND r.resource_type = 'SearchParameter' AND r.is_deleted = FALSE \
             OFFSET 0 \
         ) r \
         WHERE t.tenant_id IS NOT NULL";

    /// The cross-tenant live-resource count behind
    /// [`count_by_tenant`](crate::core::ResourceStorage::count_by_tenant).
    /// Its `is_deleted = FALSE` filter implies the predicate of the partial
    /// index `idx_resources_live_tenant (tenant_id, fhir_version,
    /// resource_type)` (schema v49, #1911; widened in schema v60), so it can
    /// be answered by an index-only scan of that narrow index.
    ///
    /// `#[doc(hidden)] pub` only so tests can `EXPLAIN` the exact statement
    /// and find it in `pg_stat_activity`.
    #[doc(hidden)]
    pub const COUNT_BY_TENANT_SQL: &'static str = "SELECT tenant_id, COUNT(*)::bigint FROM resources \
         WHERE is_deleted = FALSE GROUP BY tenant_id";

    /// Reloads every tenant's stored active SearchParameters into the sync
    /// `stored_by_tenant` cache (grouped by tenant), then drops the cached
    /// per-tenant registries so they rebuild against the fresh overlay.
    pub(crate) async fn reload_stored_cache(&self) -> StorageResult<usize> {
        use crate::search::registry::{SearchParameterSource, SearchParameterStatus};

        fn internal(what: &str, e: tokio_postgres::Error) -> crate::error::StorageError {
            crate::error::StorageError::Backend(BackendError::Internal {
                backend_name: "postgres".to_string(),
                message: format!("{what}: {e}"),
                source: None,
            })
        }

        // One index probe per tenant instead of a walk over the whole table
        // (#939 C9). The previous `WHERE resource_type = 'SearchParameter'` had
        // no `tenant_id`, which every index on `resources` leads with, so on the
        // 18.9 M-row #939 corpus the hourly refresh scanned the table and died
        // at the 30 s `statement_timeout` every hour of the rebuild ("registry
        // refresh failed; serving the stale cache"). The recursive CTE steps
        // through the distinct tenants along the primary key (a loose index
        // scan), and the lateral join reads each tenant's SearchParameters
        // through the same key. `OFFSET 0` keeps the planner from flattening
        // that join into a hash join over a tenant-less `resource_type` index
        // walk, which it picks whenever its statistics make that walk look
        // cheap (#1664). The timeout is lifted for this one statement, as
        // `count_resources` does for the reindex count (C8): a slow refresh
        // serves stale definitions a little longer, a failed one for ever.
        let mut client = self.get_client().await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| internal("Failed to begin SearchParameter refresh", e))?;
        tx.batch_execute("SET LOCAL statement_timeout = 0")
            .await
            .map_err(|e| {
                internal(
                    "Failed to lift statement timeout for SearchParameter refresh",
                    e,
                )
            })?;
        let rows = tx
            .query(Self::STORED_SEARCH_PARAMETERS_SQL, &[])
            .await
            .map_err(|e| internal("Failed to query SearchParameters", e))?;
        tx.commit()
            .await
            .map_err(|e| internal("Failed to finish SearchParameter refresh", e))?;

        let loader = SearchParameterLoader::new(self.config.fhir_version);
        let mut by_tenant: HashMap<String, StoredOverlay> = HashMap::new();
        let mut count = 0;
        for row in rows {
            let tenant_id: String = row.get(0);
            let data: serde_json::Value = row.get(1);
            if let Ok(mut def) = loader.parse_resource(&data)
                && def.status == SearchParameterStatus::Active
            {
                def.source = SearchParameterSource::Stored;
                by_tenant
                    .entry(tenant_id)
                    .or_insert_with(|| StoredOverlay {
                        fingerprint: None,
                        definitions: Vec::new(),
                        registry: None,
                        validated_at: None,
                    })
                    .definitions
                    .push(def);
                count += 1;
            }
        }
        *self.stored_by_tenant.write() = by_tenant;
        self.registries.invalidate_all();
        Ok(count)
    }

    /// The statement a write runs to validate its cached overlay (#1897): the
    /// tenant's SearchParameter epoch, one primary-key lookup of
    /// `search_parameter_epoch` (see [`OverlayFingerprint`]).
    ///
    /// It replaced `COUNT(*), MAX(last_updated)` over the tenant's live
    /// `SearchParameter` rows, which on a database autovacuum had not yet
    /// visited read every one of the ~1,400 seeded rows from the heap: 2.1 ms
    /// a call, two thirds of all statement time in the CRUD benchmark.
    ///
    /// `#[doc(hidden)] pub` only so the integration tests can run and
    /// `EXPLAIN` the exact statement.
    #[doc(hidden)]
    pub const OVERLAY_FINGERPRINT_SQL: &'static str =
        "SELECT epoch, xmin::text::bigint FROM search_parameter_epoch WHERE tenant_id = $1";

    async fn overlay_fingerprint<C>(
        &self,
        client: &C,
        tenant_id: &str,
    ) -> StorageResult<OverlayFingerprint>
    where
        C: GenericClient + Sync + ?Sized,
    {
        let failed = |e: tokio_postgres::Error| {
            crate::error::StorageError::Backend(BackendError::Internal {
                backend_name: "postgres".to_string(),
                message: format!("Failed to fingerprint tenant SearchParameters: {e}"),
                source: None,
            })
        };
        // Fixed text and a primary-key lookup: the prepared-statement cache's
        // own rules (see `cached.rs`), and one round trip instead of two.
        let statement = client
            .prepare_cached(Self::OVERLAY_FINGERPRINT_SQL)
            .await
            .map_err(failed)?;
        let row = client
            .query_opt(&statement, &[&tenant_id])
            .await
            .map_err(failed)?;
        Ok(row.map_or(
            OverlayFingerprint {
                epoch: 0,
                row_version: None,
            },
            |row| OverlayFingerprint {
                epoch: row.get(0),
                row_version: row.get(1),
            },
        ))
    }

    /// Reads the tenant's stored overlay on the caller's connection: every
    /// live `SearchParameter` row that is active and whose canonical URL is
    /// not already in the shared base. Seeded core definitions cannot
    /// override their canonical URL in the base, so they are skipped before
    /// parsing.
    async fn read_stored_overlay<C>(
        &self,
        client: &C,
        tenant_id: &str,
    ) -> StorageResult<Vec<SearchParameterDefinition>>
    where
        C: GenericClient + Sync + ?Sized,
    {
        let rows = client
            .query(
                "SELECT data FROM resources
                 WHERE tenant_id = $1 AND resource_type = 'SearchParameter'
                   AND is_deleted = FALSE
                 ORDER BY id",
                &[&tenant_id],
            )
            .await
            .map_err(|e| {
                crate::error::StorageError::Backend(BackendError::Internal {
                    backend_name: "postgres".to_string(),
                    message: format!("Failed to query tenant SearchParameters: {e}"),
                    source: None,
                })
            })?;

        let overlays: Vec<serde_json::Value> = {
            let registry = self.registries.base().read();
            rows.into_iter()
                .filter_map(|row| {
                    let data: serde_json::Value = row.get(0);
                    let duplicate = data
                        .get("url")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|url| registry.get_by_url(url).is_some());
                    (!duplicate).then_some(data)
                })
                .collect()
        };
        let loader = SearchParameterLoader::new(self.config.fhir_version);
        Ok(overlays
            .iter()
            .filter_map(|data| loader.parse_resource(data).ok())
            .filter(|definition| definition.status == SearchParameterStatus::Active)
            .map(|mut definition| {
                definition.source = SearchParameterSource::Stored;
                definition
            })
            .collect())
    }

    /// The registry for a stored overlay: the shared base itself when the
    /// overlay is empty — the common case, loaded at construction and shared,
    /// so a write need not clone its 1,389 definitions before extracting one
    /// resource — otherwise a clone of the base with the overlay registered.
    fn overlay_registry(
        &self,
        definitions: &[SearchParameterDefinition],
    ) -> Arc<RwLock<SearchParameterRegistry>> {
        let base = self.registries.base();
        if definitions.is_empty() {
            return base.clone();
        }
        let mut registry = base.read().clone();
        for definition in definitions {
            // Match TenantSearchRegistries::build_and_cache: a stored
            // duplicate canonical URL cannot override the base entry.
            let _ = registry.register(definition.clone());
        }
        Arc::new(RwLock::new(registry))
    }

    /// Fingerprint of a tenant's live stored `SearchParameter` rows: their
    /// count and an `md5` over `id@version_id@last_updated` in id order.
    ///
    /// Every path that changes a resource's body also assigns a new
    /// `version_id` and `last_updated` (create, update, delete, restore, the
    /// bulk-submit writers), and a purge removes the row, so two reads that
    /// return the same fingerprint saw the same set of definitions — which is
    /// what lets [`Self::authoritative_extractor`] reuse a registry it built
    /// earlier instead of decoding every stored definition again. Unlike
    /// [`Self::OVERLAY_FINGERPRINT_SQL`] it is derived from the rows
    /// themselves, so it does not depend on the epoch triggers having fired;
    /// in turn it misses a raw `UPDATE` of a body that leaves `version_id`
    /// and `last_updated` alone, which the epoch probe sees. Reading
    /// `last_updated` as `extract(epoch ...)` keeps the text independent of
    /// the session's `DateStyle`/`TimeZone`. One index-range read of the
    /// tenant's SearchParameter rows (a few hundred microseconds for the
    /// ~1,400 `hfs` seeds) in place of transferring and decoding ~1.5 MB of
    /// JSONB.
    const STORED_SEARCH_PARAMETER_FINGERPRINT_SQL: &'static str = "\
        SELECT count(*)::bigint, \
               md5(string_agg(id || '@' || version_id || '@' \
                              || extract(epoch FROM last_updated)::text, \
                              ',' ORDER BY id)) \
        FROM resources \
        WHERE tenant_id = $1 AND resource_type = 'SearchParameter' AND is_deleted = FALSE";

    /// An extractor over `registry` for this backend's FHIR version, whose
    /// element types decide which date values are `instant`s (#2962).
    fn extractor_over(
        &self,
        registry: Arc<RwLock<SearchParameterRegistry>>,
    ) -> SearchParameterExtractor {
        SearchParameterExtractor::new(registry, self.config.fhir_version)
    }

    /// Builds a fresh tenant registry using the caller's guarded transaction.
    ///
    /// The process-local overlay cache can lag writes from another HFS process.
    /// Reindex groups therefore read the persisted overlay after taking the
    /// tenant gate, never through that TTL-governed cache. The caller keeps
    /// this extractor for one immutable extraction phase; this method never
    /// checks out another connection.
    ///
    /// Reading the overlay means decoding every stored `SearchParameter` of
    /// the tenant — 1,377 rows, ~1.5 MB of JSONB, on every tenant `hfs`
    /// seeds — and it was done once per 128-resource reindex group (574 times
    /// over a 72k-resource rebuild: 21% of its wall clock at width 1, 29% at
    /// width 8). The registry that read produces is now kept per tenant in
    /// [`TenantSearchRegistries`], tagged with the
    /// [`Self::STORED_SEARCH_PARAMETER_FINGERPRINT_SQL`] fingerprint of the
    /// rows it was built from; a call first reads the fingerprint under the
    /// caller's locks and only reads the definitions when it changed. A write
    /// from another process changes the fingerprint, so the cache is exactly
    /// as fresh as the full read was; a local `SearchParameter` write also
    /// drops it through `TenantSearchRegistries::invalidate`.
    pub(crate) async fn authoritative_extractor<C>(
        &self,
        client: &C,
        tenant_id: &str,
    ) -> StorageResult<SearchParameterExtractor>
    where
        C: GenericClient + Sync + ?Sized,
    {
        let fingerprint = {
            let statement = client
                .prepare_cached(Self::STORED_SEARCH_PARAMETER_FINGERPRINT_SQL)
                .await
                .map_err(|e| {
                    crate::error::StorageError::Backend(BackendError::Internal {
                        backend_name: "postgres".to_string(),
                        message: format!("Failed to prepare the SearchParameter fingerprint: {e}"),
                        source: None,
                    })
                })?;
            let row = client
                .query_one(&statement, &[&tenant_id])
                .await
                .map_err(|e| {
                    crate::error::StorageError::Backend(BackendError::Internal {
                        backend_name: "postgres".to_string(),
                        message: format!("Failed to fingerprint tenant SearchParameters: {e}"),
                        source: None,
                    })
                })?;
            let count: i64 = row.get(0);
            let digest: Option<String> = row.get(1);
            format!("{count}:{}", digest.unwrap_or_default())
        };
        if let Some(registry) = self
            .registries
            .authoritative_cached(tenant_id, &fingerprint)
        {
            return Ok(self.extractor_over(registry));
        }
        let definitions = self.read_stored_overlay(client, tenant_id).await?;
        let registry = self.overlay_registry(&definitions);
        self.registries
            .cache_authoritative(tenant_id, fingerprint, registry.clone());
        Ok(self.extractor_over(registry))
    }

    /// The extractor a write hands to its index step.
    ///
    /// When `extracts` is false the write indexes nothing in PostgreSQL —
    /// search is offloaded (#939) or deferred to a later rebuild (#903) — so
    /// reading the persisted overlay would be pure cost. The shared base
    /// stands in; nothing extracts with it.
    ///
    /// Otherwise the write validates the cached overlay instead of re-reading
    /// it (#1897). Before this, every indexed write ran the authoritative
    /// read: one query and one JSONB decode per stored SearchParameter (1,372
    /// seeded, ~1.5 MB) per call, 93% of the database's time in the benchmark
    /// crud suite at 24.8 ms a call. Now it fingerprints the tenant's
    /// `SearchParameter` rows with one primary-key read of their epoch
    /// ([`Self::OVERLAY_FINGERPRINT_SQL`]) on the same guarded connection, so
    /// a SearchParameter committed by another HFS process is still seen by the
    /// next write here, and only a changed fingerprint pays the full read,
    /// which then re-fingerprints the cache for the tenant.
    ///
    /// `pending_search_parameter` says the caller's transaction has itself
    /// written a `SearchParameter` it has not committed. The fingerprint and
    /// the read both see that row, so the extractor is right either way, but
    /// the cache must not: the transaction may still roll back, and the
    /// search path reads the same cache. The caller reloads the cache after
    /// its commit, as every SearchParameter write path does.
    pub(crate) async fn write_extractor<C>(
        &self,
        client: &C,
        tenant_id: &str,
        extracts: bool,
        pending_search_parameter: bool,
    ) -> StorageResult<SearchParameterExtractor>
    where
        C: GenericClient + Sync + ?Sized,
    {
        self.write_extractor_with(
            client,
            tenant_id,
            extracts,
            pending_search_parameter,
            OverlayFreshness::WithinTtl,
        )
        .await
    }

    /// [`Self::write_extractor`] with the freshness the caller needs. Callers
    /// that must see every SearchParameter committed before their snapshot
    /// pass [`OverlayFreshness::Authoritative`], which always runs the
    /// fingerprint probe (and so fails if the database cannot answer it);
    /// the full overlay read still happens only when the fingerprint moved.
    pub(crate) async fn write_extractor_with<C>(
        &self,
        client: &C,
        tenant_id: &str,
        extracts: bool,
        pending_search_parameter: bool,
        freshness: OverlayFreshness,
    ) -> StorageResult<SearchParameterExtractor>
    where
        C: GenericClient + Sync + ?Sized,
    {
        if !extracts {
            return Ok(self.extractor_over(self.registries.base().clone()));
        }
        // Fast path: this overlay was validated moments ago and this
        // transaction has no uncommitted SearchParameter of its own, so skip
        // the probe. Local SearchParameter writes drop the entry on commit;
        // other processes' are seen within the TTL.
        if freshness.may_skip_probe(self.overlay_fingerprint_ttl, pending_search_parameter)
            && let Some(registry) = fresh_overlay_registry(
                &self.stored_by_tenant,
                tenant_id,
                self.overlay_fingerprint_ttl,
            )
        {
            return Ok(self.extractor_over(registry));
        }
        let fingerprint = self.overlay_fingerprint(client, tenant_id).await?;
        let cached = self
            .stored_by_tenant
            .read()
            .get(tenant_id)
            .and_then(|overlay| {
                (overlay.fingerprint == Some(fingerprint))
                    .then(|| overlay.registry.clone())
                    .flatten()
            });
        if let Some(registry) = cached {
            if !pending_search_parameter
                && let Some(overlay) = self.stored_by_tenant.write().get_mut(tenant_id)
                && overlay.fingerprint == Some(fingerprint)
            {
                overlay.validated_at = Some(std::time::Instant::now());
            }
            return Ok(self.extractor_over(registry));
        }
        let definitions = self.read_stored_overlay(client, tenant_id).await?;
        let registry = self.overlay_registry(&definitions);
        if !pending_search_parameter {
            self.stored_by_tenant.write().insert(
                tenant_id.to_string(),
                StoredOverlay {
                    fingerprint: Some(fingerprint),
                    definitions,
                    registry: Some(registry.clone()),
                    validated_at: Some(std::time::Instant::now()),
                },
            );
            // The search path's registry for this tenant was built from the
            // previous overlay; drop it so it rebuilds from the fresh one.
            self.registries.invalidate(tenant_id);
        }
        Ok(self.extractor_over(registry))
    }

    /// TTL-cache refresh (#235): reload the stored-param cache from storage and
    /// drop the cached per-tenant registries. Returns the stored-param count.
    /// PostgreSQL reindex reads authoritative definitions within its guarded
    /// transaction, even if this cache has not yet refreshed.
    pub async fn refresh_stored_search_parameters(&self) -> StorageResult<usize> {
        self.reload_stored_cache().await
    }

    /// Get a client from the pool.
    ///
    /// `#[doc(hidden)] pub` rather than `pub(crate)` only so the out-of-crate
    /// pool-timeout regression test (`tests/postgres_tests.rs`) can hold several
    /// pooled connections at once. It hands out a raw connection that bypasses
    /// tenant scoping and the write lock protocol, so it is not stable API —
    /// workspace callers should use the `ResourceStorage`/`SearchProvider`
    /// methods instead. Maintenance SQL must provide its own transaction,
    /// advisory locks, and current-row checks.
    #[doc(hidden)]
    pub async fn get_client(&self) -> StorageResult<deadpool_postgres::Client> {
        use deadpool_postgres::{PoolError, TimeoutType};

        let _checkout = crate::perf::span(crate::perf::Phase::PostgresPoolCheckout);
        let mut attempt = 1;
        let checked_out = loop {
            match self.pool.get().await {
                Err(e) if attempt < CONNECT_ATTEMPTS && is_transient_connect_failure(&e) => {
                    tracing::warn!(attempt, error = %e, "retrying a failed PostgreSQL connect");
                    tokio::time::sleep(connect_retry_delay(attempt)).await;
                    attempt += 1;
                }
                other => break other,
            }
        };
        checked_out.map_err(|e| match e {
            // Every connection is busy and the wait timeout elapsed. The database
            // is healthy — we are simply over capacity — so this is a retryable
            // 503, not an internal error. Reporting it as a 500 (the previous
            // behavior) both misleads clients and hides saturation in error logs.
            PoolError::Timeout(TimeoutType::Wait) => {
                crate::error::StorageError::Backend(BackendError::Unavailable {
                    backend_name: "postgres".to_string(),
                    message: "connection pool exhausted".to_string(),
                })
            }
            other => crate::error::StorageError::Backend(crate::error::connection_failed(
                "postgres", &other,
            )),
        })
    }

    pub(super) async fn guarded_client(&self) -> StorageResult<super::cleanup::GuardedClient> {
        Ok(super::cleanup::GuardedClient::new(
            self.get_client().await?,
            self.cleanup_tracker.clone(),
            None,
        ))
    }

    /// The per-tenant registry container (shared with a co-located ES backend).
    /// Direct cache changes are outside guarded PostgreSQL indexing: those
    /// writes read persisted SearchParameters under the tenant write gate.
    pub fn tenant_registries(&self) -> &Arc<TenantSearchRegistries> {
        &self.registries
    }

    /// The shared base registry (embedded + spec + custom), tenant-independent.
    /// Treat it as immutable after construction while guarded writes run.
    pub(crate) fn base_registry(&self) -> &Arc<RwLock<SearchParameterRegistry>> {
        self.registries.base()
    }

    /// The cached registry for a tenant (base + that tenant's stored overlay).
    /// Guarded PostgreSQL indexing reads the persisted overlay instead.
    pub(crate) fn tenant_registry(&self, tenant_id: &str) -> Arc<RwLock<SearchParameterRegistry>> {
        self.registries.for_tenant(tenant_id)
    }

    /// Returns the backend configuration.
    pub fn config(&self) -> &PostgresConfig {
        &self.config
    }

    /// Returns a clone of the underlying connection pool.
    ///
    /// `deadpool_postgres::Pool` is `Clone` (Arc-backed), so this is cheap.
    pub(crate) fn pool(&self) -> Pool {
        self.pool.clone()
    }

    /// Runs `EXPLAIN (FORMAT JSON)` on the composed and peek-wrapped native
    /// SQL query statement with its bound parameters.
    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub async fn explain_sql_query(
        &self,
        fhir_version: FhirVersion,
        tenant: &crate::tenant::TenantContext,
        query: crate::core::sof_runner::NativeSqlQuery,
    ) -> Result<serde_json::Value, helios_sof::sqlquery::SqlQueryError> {
        let prefilter = crate::sof::prefilter::PrefilterContext {
            runner_fhir_version: fhir_version,
            search_offloaded: self.is_search_offloaded(),
            export_mode: false,
            registries: Some(Arc::clone(self.tenant_registries())),
            multitable_prefilter: self.config.sof_multitable_prefilter,
        };
        crate::sof::postgres_native::explain_sql_query(
            &self.pool,
            fhir_version,
            tenant,
            query,
            prefilter,
            self.config.sof_decorrelate,
            self.config.sof_scalar_foreach_fusion,
        )
        .await
    }

    /// Runs `EXPLAIN (FORMAT JSON)` on the production cohort compartment ID
    /// query with its bound parameters.
    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub async fn explain_cohort_resource_ids(
        &self,
        fhir_version: FhirVersion,
        tenant: &crate::tenant::TenantContext,
        resource_type: &str,
        patient_ids: &[String],
        cap: usize,
    ) -> Result<serde_json::Value, crate::core::sof_runner::SofError> {
        crate::sof::postgres::explain_cohort_resource_ids(
            &self.pool,
            fhir_version,
            tenant,
            resource_type,
            patient_ids,
            cap,
            false,
        )
        .await
    }

    /// Runs `EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON)` on the production cohort
    /// compartment ID query with its bound parameters.
    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub async fn explain_cohort_resource_ids_analyze(
        &self,
        fhir_version: FhirVersion,
        tenant: &crate::tenant::TenantContext,
        resource_type: &str,
        patient_ids: &[String],
        cap: usize,
    ) -> Result<serde_json::Value, crate::core::sof_runner::SofError> {
        crate::sof::postgres::explain_cohort_resource_ids(
            &self.pool,
            fhir_version,
            tenant,
            resource_type,
            patient_ids,
            cap,
            true,
        )
        .await
    }

    /// A point-in-time snapshot of the connection pool: the configured ceiling
    /// (`max_size`), the connections currently open (`size`), the open ones
    /// that are idle (`available`) and the callers parked waiting for one
    /// (`waiting`). Read by the server's `/metrics` scrape (#1907).
    ///
    /// `size` grows lazily up to `max_size`. A caller still opening a new
    /// connection below `max_size` counts as `waiting` until it is open; a
    /// [`get_client`](Self::get_client) caller sleeping between connect
    /// retries is not counted.
    pub fn pool_status(&self) -> super::PoolStatus {
        self.pool.status()
    }

    /// Returns whether search indexing is offloaded to a secondary backend.
    pub fn is_search_offloaded(&self) -> bool {
        self.config.search_offloaded
    }

    /// Sets the search offloaded flag.
    pub fn set_search_offloaded(&mut self, offloaded: bool) {
        self.config.search_offloaded = offloaded;
    }
}

/// Connection wrapper for PostgreSQL.
#[allow(dead_code)]
pub struct PostgresConnection(pub(crate) deadpool_postgres::Client);

impl Debug for PostgresConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PostgresConnection").finish()
    }
}

#[async_trait]
impl Backend for PostgresBackend {
    type Connection = PostgresConnection;

    fn kind(&self) -> BackendKind {
        BackendKind::Postgres
    }

    fn name(&self) -> &'static str {
        "postgres"
    }

    fn supports(&self, capability: BackendCapability) -> bool {
        Self::declared_capabilities().contains(&capability)
    }

    fn capabilities(&self) -> Vec<BackendCapability> {
        Self::declared_capabilities()
    }

    async fn acquire(&self) -> Result<Self::Connection, BackendError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|e| crate::error::connection_failed("postgres", &e))?;
        Ok(PostgresConnection(client))
    }

    async fn release(&self, _conn: Self::Connection) {
        // Connection is automatically returned to pool when dropped
    }

    async fn health_check(&self) -> Result<(), BackendError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|_| BackendError::Unavailable {
                backend_name: "postgres".to_string(),
                message: "Failed to get connection".to_string(),
            })?;
        // A failing constant `SELECT 1` means the backend is unreachable/broken,
        // not a bad query — surface it as a retryable `Unavailable` (503) rather
        // than an `Internal` (500) so a down backend reads as "try again", and
        // so the readiness probe classifies it correctly.
        client
            .query_one("SELECT 1", &[])
            .await
            .map_err(|e| crate::error::health_check_unavailable("postgres", &e))?;
        Ok(())
    }

    async fn initialize(&self) -> Result<(), BackendError> {
        self.init_schema()
            .await
            .map_err(|e| BackendError::Internal {
                backend_name: "postgres".to_string(),
                message: format!("Failed to initialize schema: {}", e),
                source: None,
            })
    }

    async fn migrate(&self) -> Result<(), BackendError> {
        self.init_schema()
            .await
            .map_err(|e| BackendError::Internal {
                backend_name: "postgres".to_string(),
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

impl SearchCapabilityProvider for PostgresBackend {
    fn resource_search_capabilities(
        &self,
        resource_type: &str,
    ) -> Option<ResourceSearchCapabilities> {
        let params = {
            let registry = self.base_registry().read();
            registry.get_active_params(resource_type)
        };

        if params.is_empty() {
            let common_params = {
                let registry = self.base_registry().read();
                registry.get_active_params("Resource")
            };
            if common_params.is_empty() {
                return None;
            }
        }

        let mut search_params = Vec::new();
        for param in &params {
            let mut cap = SearchParamFullCapability::new(&param.code, param.param_type)
                .with_definition(&param.url);
            let modifiers = Self::modifiers_for_type(param.param_type);
            cap = cap.with_modifiers(modifiers);
            if let Some(ref targets) = param.target {
                cap = cap.with_targets(targets.iter().map(|s| s.as_str()));
            }
            search_params.push(cap);
        }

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

impl PostgresBackend {
    /// Returns supported modifiers for a parameter type.
    pub(super) fn modifiers_for_type(param_type: SearchParamType) -> Vec<&'static str> {
        match param_type {
            SearchParamType::String => vec!["exact", "contains", "text", "missing"],
            // `not-in` is intentionally omitted: it returns 501 (negated
            // value-set filtering is unimplemented), so it must not be
            // advertised as supported.
            SearchParamType::Token => {
                vec!["not", "text", "code-text", "in", "of-type", "missing"]
            }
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

/// How many times [`PostgresBackend::get_client`] tries to open a pooled
/// connection when the attempt fails before reaching the server (#1793).
const CONNECT_ATTEMPTS: u32 = 3;

/// Backoff before the next connect attempt: 100 ms, then 300 ms.
fn connect_retry_delay(attempt: u32) -> Duration {
    Duration::from_millis(100 * 3u64.pow(attempt.saturating_sub(1)))
}

/// Whether a pool error is a failed attempt to *open* a connection that a
/// retry can fix: a network-level failure such as a refused or reset socket,
/// with no database error behind it. A rejected login or any other answer from
/// the server is not retried, and neither is a timeout, which already waited
/// its full budget. Nothing has run on the connection, so a retry cannot
/// repeat work.
fn is_transient_connect_failure(e: &deadpool_postgres::PoolError) -> bool {
    match e {
        deadpool_postgres::PoolError::Backend(e) => e.as_db_error().is_none() && !e.is_closed(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_debug_redacts_password() {
        let config = PostgresConfig {
            host: "db.internal".to_string(),
            password: Some("pg-s3cret-pw".to_string()),
            ..Default::default()
        };
        let out = format!("{config:?}");
        assert!(!out.contains("pg-s3cret-pw"), "password leaked: {out}");
        assert!(out.contains("[redacted]"), "{out}");
        assert!(out.contains("db.internal"), "{out}");
    }

    fn overlay(validated_at: Option<std::time::Instant>) -> StoredOverlay {
        StoredOverlay {
            fingerprint: Some(OverlayFingerprint {
                epoch: 1,
                row_version: None,
            }),
            definitions: Vec::new(),
            registry: Some(Arc::new(RwLock::new(SearchParameterRegistry::new()))),
            validated_at,
        }
    }

    /// Only `WithinTtl` may skip the probe, and never with a pending
    /// SearchParameter or a zero TTL; `Authoritative` always probes.
    #[test]
    fn authoritative_freshness_never_skips_the_probe() {
        let ttl = Duration::from_secs(60);
        assert!(OverlayFreshness::WithinTtl.may_skip_probe(ttl, false));
        assert!(!OverlayFreshness::WithinTtl.may_skip_probe(ttl, true));
        assert!(!OverlayFreshness::WithinTtl.may_skip_probe(Duration::ZERO, false));
        assert!(!OverlayFreshness::Authoritative.may_skip_probe(ttl, false));
        assert!(!OverlayFreshness::Authoritative.may_skip_probe(ttl, true));
        assert!(!OverlayFreshness::Authoritative.may_skip_probe(Duration::ZERO, false));
    }

    /// The write-path fast path skips the fingerprint probe only for an
    /// overlay validated within the TTL; a reload (which replaces the entry
    /// with an unvalidated one), an expired validation, a missing tenant and a
    /// zero TTL all force a probe.
    #[test]
    fn fingerprint_probe_is_skipped_only_within_ttl() {
        let stored: StoredByTenant = Arc::new(RwLock::new(HashMap::new()));
        let ttl = Duration::from_secs(60);
        assert!(fresh_overlay_registry(&stored, "t", ttl).is_none());

        stored
            .write()
            .insert("t".into(), overlay(Some(std::time::Instant::now())));
        assert!(fresh_overlay_registry(&stored, "t", ttl).is_some());
        assert!(fresh_overlay_registry(&stored, "other", ttl).is_none());
        assert!(fresh_overlay_registry(&stored, "t", Duration::ZERO).is_none());

        // A SearchParameter write reloads the cache: entry replaced, unvalidated.
        stored.write().insert("t".into(), overlay(None));
        assert!(fresh_overlay_registry(&stored, "t", ttl).is_none());

        // Expired validation.
        let old = std::time::Instant::now() - Duration::from_secs(120);
        stored.write().insert("t".into(), overlay(Some(old)));
        assert!(fresh_overlay_registry(&stored, "t", ttl).is_none());
    }

    /// #1793: only a connect that failed before reaching the server is
    /// retried; pool exhaustion, a closed pool and timeouts are not.
    #[test]
    fn only_network_connect_failures_are_retried() {
        use deadpool_postgres::{PoolError, TimeoutType};
        assert!(!is_transient_connect_failure(&PoolError::Timeout(
            TimeoutType::Wait
        )));
        assert!(!is_transient_connect_failure(&PoolError::Timeout(
            TimeoutType::Create
        )));
        assert!(!is_transient_connect_failure(&PoolError::Closed));
        assert!(!is_transient_connect_failure(
            &PoolError::NoRuntimeSpecified
        ));
        assert_eq!(connect_retry_delay(1), Duration::from_millis(100));
        assert_eq!(connect_retry_delay(2), Duration::from_millis(300));
    }

    #[test]
    fn missing_is_not_advertised_for_composite_or_special_parameters() {
        assert!(PostgresBackend::modifiers_for_type(SearchParamType::Composite).is_empty());
        assert!(PostgresBackend::modifiers_for_type(SearchParamType::Special).is_empty());
        assert!(PostgresBackend::modifiers_for_type(SearchParamType::String).contains(&"missing"));
    }

    // ── config builders (#355) ────────────────────────────────

    #[test]
    fn config_from_connection_string_builds_without_connecting() {
        let cfg = PostgresBackend::config_from_connection_string(
            "postgres://alice:s3cret@db.example.com:5433/clinical",
        )
        .unwrap();
        assert_eq!(cfg.host, "db.example.com");
        assert_eq!(cfg.port, 5433);
        assert_eq!(cfg.dbname, "clinical");
        // The URL cannot express a FHIR version, so the config carries the
        // compile-time default until the caller overrides it — which is the
        // whole point of exposing the builder separately from connecting.
        assert_eq!(cfg.fhir_version, FhirVersion::default_enabled());
    }

    #[test]
    fn config_from_env_builds_without_connecting() {
        let cfg = PostgresBackend::config_from_env().unwrap();
        assert!(!cfg.host.is_empty());
        assert!(cfg.port > 0);
        assert_eq!(cfg.fhir_version, FhirVersion::default_enabled());
    }

    // ── parse_connection_string ───────────────────────────────────

    #[test]
    fn parses_full_url() {
        let cfg = PostgresBackend::parse_connection_string(
            "postgres://alice:s3cret@db.example.com:5433/clinical",
        )
        .unwrap();
        assert_eq!(cfg.user, "alice");
        assert_eq!(cfg.password.as_deref(), Some("s3cret"));
        assert_eq!(cfg.host, "db.example.com");
        assert_eq!(cfg.port, 5433);
        assert_eq!(cfg.dbname, "clinical");
    }

    #[test]
    fn strips_query_string_so_it_does_not_leak_into_dbname() {
        // Regression for #224: a `?sslmode=...` suffix was previously parsed as
        // part of the database name (`clinical?sslmode=require`), which no server
        // could resolve.
        let cfg = PostgresBackend::parse_connection_string(
            "postgres://alice:s3cret@db.example.com:5433/clinical?sslmode=require&connect_timeout=10",
        )
        .unwrap();
        assert_eq!(cfg.dbname, "clinical");
        assert_eq!(cfg.host, "db.example.com");
        assert_eq!(cfg.port, 5433);
    }

    #[test]
    fn reads_sslmode_from_the_query_string() {
        for (url, expected) in [
            (
                "postgres://u:p@h/db?sslmode=require",
                PostgresSslMode::Require,
            ),
            (
                "postgres://u:p@h/db?connect_timeout=10&sslmode=verify-full",
                PostgresSslMode::VerifyFull,
            ),
            (
                "postgres://u:p@h/db?sslmode=Disable",
                PostgresSslMode::Disable,
            ),
            (
                "postgres://u:p@h/db?application_name=x",
                PostgresSslMode::Prefer,
            ),
        ] {
            let cfg = PostgresBackend::parse_connection_string(url).unwrap();
            assert_eq!(cfg.ssl_mode, expected, "{url}");
        }
    }

    #[test]
    fn refuses_an_unknown_sslmode_naming_the_variable() {
        let Err(err) =
            PostgresBackend::parse_connection_string("postgres://u:p@h/db?sslmode=requier")
        else {
            panic!("an unknown sslmode is refused, not ignored");
        };
        let text = err.to_string();
        assert!(
            text.starts_with("invalid postgres configuration: HFS_DATABASE_URL: "),
            "{text}"
        );
        assert!(text.contains("requier"), "{text}");

        let Err(err) = PostgresBackend::parse_connection_string_from(
            "postgres://u:p@h/db?sslmode=requier",
            "HFS_AUDIT_DATABASE_URL",
        ) else {
            panic!("an unknown sslmode is refused, not ignored");
        };
        assert!(
            err.to_string()
                .contains("HFS_AUDIT_DATABASE_URL: sslmode \"requier\""),
            "{err}"
        );
    }

    #[test]
    fn the_last_sslmode_wins_and_allow_is_accepted() {
        let cfg = PostgresBackend::parse_connection_string(
            "postgres://u:p@h/db?sslmode=disable&sslmode=require",
        )
        .unwrap();
        assert_eq!(cfg.ssl_mode, PostgresSslMode::Require);
        let cfg =
            PostgresBackend::parse_connection_string("postgres://u:p@h/db?sslmode=allow").unwrap();
        assert_eq!(cfg.ssl_mode, PostgresSslMode::Allow);
    }

    #[test]
    fn reads_the_certificate_parameters_from_the_query_string() {
        let cfg = PostgresBackend::parse_connection_string(
            "postgres://u:p@h/db?sslmode=verify-full&sslrootcert=%2Fetc%2Fpg%2Fca.pem&sslcert=/c.pem&sslkey=/k.pem",
        )
        .unwrap();
        assert_eq!(cfg.dbname, "db");
        assert_eq!(cfg.ssl_root_cert.as_deref(), Some("/etc/pg/ca.pem"));
        assert_eq!(cfg.ssl_cert, Some(PathBuf::from("/c.pem")));
        assert_eq!(cfg.ssl_key, Some(PathBuf::from("/k.pem")));
        let tls = cfg.tls_settings();
        assert_eq!(tls.mode, PostgresSslMode::VerifyFull);
        assert_eq!(tls.root_cert.as_deref(), Some("/etc/pg/ca.pem"));
    }

    #[test]
    fn reads_the_other_tls_parameters_from_the_query_string() {
        let cfg = PostgresBackend::parse_connection_string(
            "postgres://u:p@h/db?sslmode=verify-ca&sslcrl=/crl.pem&sslnegotiation=direct\
             &ssl_min_protocol_version=TLSv1.2&ssl_max_protocol_version=TLSv1.3",
        )
        .unwrap();
        assert_eq!(cfg.dbname, "db");
        let tls = cfg.tls_settings();
        assert_eq!(tls.crl, Some(PathBuf::from("/crl.pem")));
        assert_eq!(tls.negotiation, PostgresSslNegotiation::Direct);
        assert_eq!(tls.min_protocol_version, Some(PostgresTlsVersion::Tls12));
        assert_eq!(tls.max_protocol_version, Some(PostgresTlsVersion::Tls13));
    }

    #[test]
    fn refuses_an_unsupported_ssl_parameter_naming_the_variable() {
        let Err(err) = PostgresBackend::parse_connection_string_from(
            "postgres://u:p@h/db?sslmode=require&sslpassword=s3cret",
            "HFS_AUDIT_DATABASE_URL",
        ) else {
            panic!("an unsupported ssl parameter is refused, not ignored");
        };
        let text = err.to_string();
        assert!(
            text.starts_with(
                "invalid postgres configuration: HFS_AUDIT_DATABASE_URL: sslpassword is not"
            ),
            "{text}"
        );
        assert!(!text.contains("s3cret"), "{text}");
    }

    #[test]
    fn reads_channel_binding_from_the_query_string() {
        let cfg = PostgresBackend::parse_connection_string(
            "postgres://u:p@h/db?sslmode=require&channel_binding=require",
        )
        .unwrap();
        assert_eq!(cfg.dbname, "db");
        assert_eq!(cfg.ssl_mode, PostgresSslMode::Require);
        assert_eq!(cfg.channel_binding, PostgresChannelBinding::Require);
        assert_eq!(
            cfg.tls_settings().channel_binding,
            PostgresChannelBinding::Require
        );
        assert!(format!("{cfg:?}").contains("channel_binding: Require"));
    }

    #[test]
    fn refuses_an_unknown_channel_binding_naming_the_variable() {
        let Err(err) = PostgresBackend::parse_connection_string_from(
            "postgres://u:p@h/db?channel_binding=required",
            "HFS_AUDIT_DATABASE_URL",
        ) else {
            panic!("an unknown channel_binding is refused, not ignored");
        };
        let text = err.to_string();
        assert!(
            text.starts_with("invalid postgres configuration: HFS_AUDIT_DATABASE_URL: "),
            "{text}"
        );
        assert!(text.contains("channel_binding \"required\""), "{text}");
        assert!(text.contains("disable, prefer, require"), "{text}");
    }

    #[test]
    fn the_variable_is_a_minimum_for_the_url_channel_binding() {
        let url = |mode| Some((mode, "HFS_AUDIT_DATABASE_URL"));
        assert_eq!(
            resolve_channel_binding(url(PostgresChannelBinding::Prefer), Some("require")).unwrap(),
            PostgresChannelBinding::Require
        );
        assert_eq!(
            resolve_channel_binding(url(PostgresChannelBinding::Require), Some("disable")).unwrap(),
            PostgresChannelBinding::Require
        );
        assert_eq!(
            resolve_channel_binding(url(PostgresChannelBinding::Disable), None).unwrap(),
            PostgresChannelBinding::Disable
        );
        assert_eq!(
            resolve_channel_binding(None, Some("Require")).unwrap(),
            PostgresChannelBinding::Require
        );
        assert_eq!(
            resolve_channel_binding(None, None).unwrap(),
            PostgresChannelBinding::Prefer
        );
        for bad in ["required", ""] {
            let err = resolve_channel_binding(url(PostgresChannelBinding::Require), Some(bad))
                .unwrap_err();
            assert!(
                err.to_string()
                    .contains("HFS_PG_CHANNEL_BINDING: channel_binding"),
                "{err}"
            );
        }
    }

    #[test]
    fn channel_binding_require_with_sslmode_disable_is_a_configuration_error() {
        let cfg = PostgresConfig {
            ssl_mode: PostgresSslMode::Disable,
            channel_binding: PostgresChannelBinding::Require,
            ..Default::default()
        };
        let Err(err) = PostgresBackend::create_pool(&cfg) else {
            panic!("channel_binding=require without TLS is refused at startup");
        };
        let text = err.to_string();
        assert!(
            text.starts_with("invalid postgres configuration: TLS for "),
            "{text}"
        );
        assert!(text.contains("channel_binding=require needs TLS"), "{text}");

        for channel_binding in PostgresChannelBinding::ALL {
            let cfg = PostgresConfig {
                ssl_mode: PostgresSslMode::Require,
                channel_binding,
                ..Default::default()
            };
            assert!(
                PostgresBackend::create_pool(&cfg).is_ok(),
                "{}",
                channel_binding.as_str()
            );
        }
    }

    #[test]
    fn the_variable_is_a_minimum_for_the_url_mode() {
        let url = |mode| Some((mode, "HFS_AUDIT_DATABASE_URL"));
        // Raises a weaker URL mode.
        assert_eq!(
            resolve_ssl_mode(url(PostgresSslMode::Prefer), Some("verify-full")).unwrap(),
            PostgresSslMode::VerifyFull
        );
        // Never lowers a stronger one.
        assert_eq!(
            resolve_ssl_mode(url(PostgresSslMode::VerifyFull), Some("disable")).unwrap(),
            PostgresSslMode::VerifyFull
        );
        // Alone, each side is taken as given; neither means `prefer`.
        assert_eq!(
            resolve_ssl_mode(url(PostgresSslMode::Disable), None).unwrap(),
            PostgresSslMode::Disable
        );
        assert_eq!(
            resolve_ssl_mode(None, Some("disable")).unwrap(),
            PostgresSslMode::Disable
        );
        assert_eq!(
            resolve_ssl_mode(None, None).unwrap(),
            PostgresSslMode::Prefer
        );
        // A misspelt or empty variable is an error, never a silent fallback.
        for bad in ["requier", ""] {
            let err = resolve_ssl_mode(url(PostgresSslMode::Require), Some(bad)).unwrap_err();
            assert!(
                err.to_string().contains("HFS_PG_SSL_MODE: sslmode"),
                "{err}"
            );
        }
    }

    #[test]
    fn every_mode_builds_a_pool_with_the_tls_connector() {
        for mode in PostgresSslMode::ALL {
            let cfg = PostgresConfig {
                ssl_mode: mode,
                ..Default::default()
            };
            assert!(
                PostgresBackend::create_pool(&cfg).is_ok(),
                "{}",
                mode.as_str()
            );
        }
    }

    #[test]
    fn an_unreadable_root_certificate_is_a_configuration_error() {
        let cfg = PostgresConfig {
            ssl_mode: PostgresSslMode::VerifyCa,
            ssl_root_cert: Some("/nonexistent/root.crt".to_string()),
            ..Default::default()
        };
        let Err(err) = PostgresBackend::create_pool(&cfg) else {
            panic!("a missing sslrootcert is refused at startup");
        };
        let text = err.to_string();
        assert!(
            text.starts_with("invalid postgres configuration: TLS for "),
            "{text}"
        );
        assert!(text.contains("sslmode=verify-ca"), "{text}");
        assert!(text.contains("/nonexistent/root.crt"), "{text}");
    }

    #[test]
    fn accepts_postgresql_scheme_and_defaults_port() {
        let cfg = PostgresBackend::parse_connection_string("postgresql://bob:pw@localhost/helios")
            .unwrap();
        assert_eq!(cfg.user, "bob");
        assert_eq!(cfg.host, "localhost");
        assert_eq!(cfg.port, 5432); // no explicit port → default
        assert_eq!(cfg.dbname, "helios");
    }

    #[test]
    fn parses_url_without_password() {
        let cfg =
            PostgresBackend::parse_connection_string("postgres://svc@10.0.0.5:5432/db").unwrap();
        assert_eq!(cfg.user, "svc");
        assert_eq!(cfg.password, None);
        assert_eq!(cfg.host, "10.0.0.5");
        assert_eq!(cfg.dbname, "db");
    }

    #[test]
    fn invalid_port_falls_back_to_default() {
        let cfg =
            PostgresBackend::parse_connection_string("postgres://u:p@host:not-a-port/db").unwrap();
        assert_eq!(cfg.host, "host");
        assert_eq!(cfg.port, 5432);
        assert_eq!(cfg.dbname, "db");
    }

    #[test]
    fn parses_host_and_port_without_dbname() {
        // `rest` has no '/', so the host:port branch is taken and dbname keeps
        // its default.
        let cfg = PostgresBackend::parse_connection_string("postgres://u:p@myhost:6000").unwrap();
        assert_eq!(cfg.host, "myhost");
        assert_eq!(cfg.port, 6000);
        assert_eq!(cfg.dbname, default_dbname());
    }

    #[test]
    fn parses_bare_host_only() {
        // No port and no dbname after the host.
        let cfg = PostgresBackend::parse_connection_string("postgres://u:p@onlyhost").unwrap();
        assert_eq!(cfg.host, "onlyhost");
        assert_eq!(cfg.port, default_port());
    }

    // ── default tuning knobs ──────────────────────────────────────

    #[test]
    fn default_pool_size_is_bounded() {
        // Whatever the host's core count, the pool default stays within the band
        // #224 established as useful — and never the old fixed 10.
        let n = default_max_connections();
        assert!((16..=64).contains(&n), "pool default {n} out of band");
    }

    #[test]
    fn pool_default_is_cores_times_four_within_the_band() {
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        assert_eq!(default_max_connections(), (cores * 4).clamp(16, 64));
    }

    #[test]
    fn default_timeouts_match_documented_values() {
        assert_eq!(default_statement_timeout_ms(), 30_000);
        assert_eq!(default_pool_wait_timeout_secs(), 10);
        assert_eq!(default_connect_timeout_secs(), 5);
    }

    #[test]
    fn config_default_populates_new_knobs() {
        let cfg = PostgresConfig::default();
        assert_eq!(cfg.pool_wait_timeout_secs, default_pool_wait_timeout_secs());
        assert_eq!(cfg.statement_timeout_ms, default_statement_timeout_ms());
        assert!((16..=64).contains(&cfg.max_connections));
    }

    // ── apply_env_overrides ───────────────────────────────────────

    // Serializes the two env-mutating tests below against each other. Other
    // tests in this module never assert on the env-overridable fields
    // (max_connections / statement_timeout_ms / pool_wait_timeout_secs), so they
    // are unaffected by these vars being set transiently.
    static ENV_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn env_overrides_apply_when_set() {
        let _g = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());

        // SAFETY: serialized by ENV_GUARD, and every var is removed before the
        // lock is released, so no other thread observes a partial state.
        unsafe {
            std::env::set_var("HFS_PG_MAX_CONNECTIONS", "99");
            std::env::set_var("HFS_PG_STATEMENT_TIMEOUT_MS", "1234");
            std::env::set_var("HFS_PG_POOL_WAIT_TIMEOUT_SECS", "7");
        }

        let mut cfg = PostgresConfig::default();
        cfg.apply_env_overrides();
        assert_eq!(cfg.max_connections, 99);
        assert_eq!(cfg.statement_timeout_ms, 1234);
        assert_eq!(cfg.pool_wait_timeout_secs, 7);

        // SAFETY: see above.
        unsafe {
            std::env::remove_var("HFS_PG_MAX_CONNECTIONS");
            std::env::remove_var("HFS_PG_STATEMENT_TIMEOUT_MS");
            std::env::remove_var("HFS_PG_POOL_WAIT_TIMEOUT_SECS");
        }
    }

    #[test]
    fn count_by_tenant_budget_defaults_below_the_request_timeout_and_survives_serde() {
        let cfg = PostgresConfig::default();
        assert_eq!(cfg.count_by_tenant_statement_timeout_ms, 25_000);
        assert_eq!(cfg.effective_count_by_tenant_statement_timeout_ms(), 25_000);

        // An older serialized config without the field still loads.
        let from_empty: PostgresConfig =
            serde_json::from_str("{}").expect("every field has a serde default");
        assert_eq!(from_empty.count_by_tenant_statement_timeout_ms, 25_000);

        let cfg = PostgresConfig {
            count_by_tenant_statement_timeout_ms: 1_500,
            ..Default::default()
        };
        let back: PostgresConfig =
            serde_json::from_str(&serde_json::to_string(&cfg).expect("serializes"))
                .expect("deserializes");
        assert_eq!(back.count_by_tenant_statement_timeout_ms, 1_500);
    }

    #[test]
    fn count_by_tenant_budget_only_tightens_the_general_statement_timeout() {
        let effective = |count, general| {
            PostgresConfig {
                count_by_tenant_statement_timeout_ms: count,
                statement_timeout_ms: general,
                ..Default::default()
            }
            .effective_count_by_tenant_statement_timeout_ms()
        };
        assert_eq!(effective(25_000, 30_000), 25_000);
        // A lower general timeout still caps the count.
        assert_eq!(effective(25_000, 1_500), 1_500);
        // Raising the count budget past the general one does not lift it.
        assert_eq!(effective(60_000, 30_000), 30_000);
        // A general timeout of 0 means "no limit", so the count budget rules.
        assert_eq!(effective(25_000, 0), 25_000);
    }

    #[test]
    fn count_by_tenant_budget_env_override() {
        let _g = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let mut cfg = PostgresConfig::default();
        for (raw, expected) in [
            ("4000", 4_000),
            // Unparseable values are ignored, like the sibling knobs; that
            // includes surrounding whitespace, which none of them trims.
            (" 5000 ", 4_000),
            ("soon", 4_000),
            ("-1", 4_000),
            // Out of range parses; `PostgresBackend::new` rejects it.
            ("0", 0),
        ] {
            // SAFETY: serialized by ENV_GUARD, removed before releasing the lock.
            unsafe {
                std::env::set_var(COUNT_BY_TENANT_STATEMENT_TIMEOUT_MS_ENV, raw);
            }
            cfg.apply_env_overrides();
            assert_eq!(
                cfg.count_by_tenant_statement_timeout_ms, expected,
                "{raw:?}"
            );
        }
        // SAFETY: see above.
        unsafe {
            std::env::remove_var(COUNT_BY_TENANT_STATEMENT_TIMEOUT_MS_ENV);
        }
        assert_eq!(
            COUNT_BY_TENANT_STATEMENT_TIMEOUT_MS_ENV,
            "HFS_PG_COUNT_BY_TENANT_STATEMENT_TIMEOUT_MS"
        );
    }

    #[tokio::test]
    async fn new_rejects_an_out_of_range_count_by_tenant_budget() {
        for invalid in [0, i32::MAX as u64 + 1] {
            let err = PostgresBackend::new(PostgresConfig {
                count_by_tenant_statement_timeout_ms: invalid,
                ..Default::default()
            })
            .await
            .expect_err("out-of-range budget must be refused before connecting");
            assert!(
                err.to_string()
                    .contains("HFS_PG_COUNT_BY_TENANT_STATEMENT_TIMEOUT_MS"),
                "{invalid}: {err}"
            );
        }
        assert!(check_count_by_tenant_statement_timeout_ms(1).is_ok());
        assert!(check_count_by_tenant_statement_timeout_ms(i32::MAX as u64).is_ok());
    }

    #[test]
    fn env_overrides_ignore_unparseable_values() {
        let _g = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());

        // SAFETY: serialized by ENV_GUARD, removed before releasing the lock.
        unsafe {
            std::env::set_var("HFS_PG_MAX_CONNECTIONS", "not-a-number");
        }

        let mut cfg = PostgresConfig::default();
        let before = cfg.max_connections;
        cfg.apply_env_overrides();
        // A value that fails to parse is ignored (parse → None), leaving the
        // default untouched rather than zeroing the pool.
        assert_eq!(cfg.max_connections, before);

        // SAFETY: see above.
        unsafe {
            std::env::remove_var("HFS_PG_MAX_CONNECTIONS");
        }
    }

    #[test]
    fn only_a_size_from_the_environment_escapes_the_server_limit() {
        let _g = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());

        // A config built by hand keeps its size.
        assert!(!PostgresConfig::default().limit_pool_to_server);

        // Unset, empty or unparseable: the default, limited to the server (#2216).
        for raw in [None, Some(""), Some("lots")] {
            // SAFETY: serialized by ENV_GUARD, removed before releasing the lock.
            unsafe {
                match raw {
                    Some(raw) => std::env::set_var("HFS_PG_MAX_CONNECTIONS", raw),
                    None => std::env::remove_var("HFS_PG_MAX_CONNECTIONS"),
                }
            }
            let mut cfg = PostgresConfig::default();
            cfg.apply_env_overrides();
            assert!(cfg.limit_pool_to_server, "{raw:?}");
            assert_eq!(cfg.max_connections, default_max_connections(), "{raw:?}");
        }

        // A size that parses is used as given, even when it equals the default.
        for size in [40, default_max_connections()] {
            // SAFETY: see above.
            unsafe {
                std::env::set_var("HFS_PG_MAX_CONNECTIONS", size.to_string());
            }
            let mut cfg = PostgresConfig::default();
            cfg.apply_env_overrides();
            assert!(!cfg.limit_pool_to_server, "{size}");
            assert_eq!(cfg.max_connections, size);
        }

        // SAFETY: see above.
        unsafe {
            std::env::remove_var("HFS_PG_MAX_CONNECTIONS");
        }
    }

    #[test]
    fn the_default_plan_cache_mode_is_the_conservative_one() {
        // Not PostgreSQL's default. `auto` promotes a cached statement to a
        // generic plan after five executions, and the reference predicate
        // (`= $3 OR LIKE $4 ESCAPE`) loses its index bounds when it does:
        // 1,499 buffers becomes 6,005,788 on a 21.8M-row search_index.
        assert_eq!(
            PostgresConfig::default().plan_cache_mode,
            PostgresPlanCacheMode::ForceCustomPlan
        );
    }

    #[test]
    fn both_settings_ride_in_the_startup_packet() {
        let cfg = PostgresConfig::default();
        let opts = startup_options(&cfg);
        assert!(opts.contains("-c statement_timeout=30000"), "{opts}");
        assert!(
            opts.contains("-c plan_cache_mode=force_custom_plan"),
            "{opts}"
        );
    }

    #[test]
    fn plan_cache_mode_parses_only_the_three_guc_values() {
        assert_eq!(
            PostgresPlanCacheMode::from_env_value("AUTO"),
            Some(PostgresPlanCacheMode::Auto)
        );
        assert_eq!(
            PostgresPlanCacheMode::from_env_value(" force_generic_plan "),
            Some(PostgresPlanCacheMode::ForceGenericPlan)
        );
        // Anything else is ignored rather than substituted: a typo must not
        // silently change the plan policy, and nothing operator-supplied may
        // reach the startup packet verbatim.
        assert_eq!(PostgresPlanCacheMode::from_env_value("generic"), None);
        assert_eq!(
            PostgresPlanCacheMode::from_env_value("auto -c work_mem=1GB"),
            None
        );
    }

    #[test]
    fn an_unparseable_plan_cache_mode_leaves_the_default_alone() {
        let _g = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: serialized by ENV_GUARD, removed before releasing the lock.
        unsafe {
            std::env::set_var("HFS_PG_PLAN_CACHE_MODE", "force_fast_plan");
        }
        let mut cfg = PostgresConfig::default();
        cfg.apply_env_overrides();
        assert_eq!(cfg.plan_cache_mode, PostgresPlanCacheMode::ForceCustomPlan);

        // SAFETY: see above.
        unsafe {
            std::env::set_var("HFS_PG_PLAN_CACHE_MODE", "auto");
        }
        cfg.apply_env_overrides();
        assert_eq!(cfg.plan_cache_mode, PostgresPlanCacheMode::Auto);

        // SAFETY: see above.
        unsafe {
            std::env::remove_var("HFS_PG_PLAN_CACHE_MODE");
        }
    }

    #[test]
    fn patient_export_index_mode_parses_only_the_three_modes() {
        assert_eq!(
            PostgresPatientExportIndexMode::from_env_value("eager"),
            Some(PostgresPatientExportIndexMode::Eager)
        );
        assert_eq!(
            PostgresPatientExportIndexMode::from_env_value(" DEFERRED "),
            Some(PostgresPatientExportIndexMode::Deferred)
        );
        // `on-demand` is accepted next to the documented `on_demand`.
        assert_eq!(
            PostgresPatientExportIndexMode::from_env_value("on_demand"),
            Some(PostgresPatientExportIndexMode::OnDemand)
        );
        assert_eq!(
            PostgresPatientExportIndexMode::from_env_value("on-demand"),
            Some(PostgresPatientExportIndexMode::OnDemand)
        );
        assert_eq!(PostgresPatientExportIndexMode::from_env_value("off"), None);
        assert_eq!(PostgresPatientExportIndexMode::from_env_value(""), None);
    }

    #[test]
    fn an_unparseable_patient_export_index_mode_leaves_the_default_alone() {
        let _g = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            PostgresPatientExportIndexMode::default(),
            PostgresPatientExportIndexMode::Eager
        );
        // SAFETY: serialized by ENV_GUARD, removed before releasing the lock.
        unsafe {
            std::env::set_var("HFS_PG_PATIENT_EXPORT_INDEX", "invalid_mode");
        }
        let mut cfg = PostgresConfig::default();
        cfg.apply_env_overrides();
        assert_eq!(
            cfg.patient_export_index,
            PostgresPatientExportIndexMode::Eager
        );

        // SAFETY: see above.
        unsafe {
            std::env::set_var("HFS_PG_PATIENT_EXPORT_INDEX", "on_demand");
        }
        cfg.apply_env_overrides();
        assert_eq!(
            cfg.patient_export_index,
            PostgresPatientExportIndexMode::OnDemand
        );

        // SAFETY: see above.
        unsafe {
            std::env::remove_var("HFS_PG_PATIENT_EXPORT_INDEX");
        }
    }

    #[test]
    fn on_demand_build_backoff_doubles_and_caps() {
        assert_eq!(on_demand_build_backoff(1), Duration::from_secs(5));
        assert_eq!(on_demand_build_backoff(2), Duration::from_secs(10));
        assert_eq!(on_demand_build_backoff(3), Duration::from_secs(20));
        assert_eq!(on_demand_build_backoff(4), Duration::from_secs(40));
        assert_eq!(on_demand_build_backoff(6), Duration::from_secs(160));
        assert_eq!(on_demand_build_backoff(7), Duration::from_secs(300));
        assert_eq!(on_demand_build_backoff(20), Duration::from_secs(300));
    }
}
